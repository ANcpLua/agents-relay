use std::sync::Arc;

use axum::{
    Form, Json, Router,
    extract::{FromRequest, Query, Request, State},
    http::{HeaderMap, HeaderValue, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use chrono::Utc;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use url::{Host, Url};
use uuid::Uuid;

use crate::broker::Broker;

const SCOPE: &str = "agents";
// Exact callback allow-list for non-pattern platforms (claude.ai).
// Antigravity's callback (https://antigravity.google/oauth-callback) was removed on 2026-12-05,
// rollout step 5 of agent mail v2: the relay sees the program, not the model, so agy reaches
// the Mac only through local-agents, where the Neon check runs (spec Q6, A18).
// Gemini Web moved from one pinned URI to Google's documented redirect hosts +
// `user_bound_custom-mcp-` prefix on 2026-12-08 so Dynamic Client Registration works without
// handling client secrets by hand.
const CALLBACKS: [&str; 1] = ["https://claude.ai/api/mcp/auth_callback"];

const GEMINI_REDIRECT_HOSTS: [&str; 3] = [
    "oauth-redirect.googleusercontent.com",
    "oauth-redirect-sandbox.googleusercontent.com",
    "oauth-redirect-test.googleusercontent.com",
];
const GEMINI_APP_ID_PREFIX: &str = "user_bound_custom-mcp-";
const MAX_REGISTER_REDIRECTS: usize = 8;
const MAX_LOGGED_REDIRECT_CHARS: usize = 200;

/// Gemini Web custom app IDs (the `<id>` segment after `/r/` or `/a/`) refused by this relay.
/// Adding an ID here and deploying ends every token whose client registered that ID
/// (`client_still_allowed`), without rotating `SIGNING_KEY` or signing out `claude.ai`.
const REFUSED_GEMINI_APP_IDS: &[&str] = &[];

const ACCESS_SECONDS: i64 = 3600;
const REFRESH_SECONDS: i64 = 90 * 86400;

/// Extracts the validated Gemini Web custom app ID from a redirect URI when it matches Google's
/// documented hosts (`oauth-redirect{,-sandbox,-test}.googleusercontent.com`), path `/r/<id>` or
/// `/a/<id>`, and `user_bound_custom-mcp-<1..=64 of [A-Za-z0-9_-]>`, and is not on `refused_ids`.
fn gemini_app_id<'a>(redirect: &'a str, refused_ids: &[&str]) -> Option<&'a str> {
    let url = canonical_https_redirect(redirect)?;
    let Some(Host::Domain(host)) = url.host() else {
        return None;
    };
    if !GEMINI_REDIRECT_HOSTS.contains(&host) {
        return None;
    }
    let path = url.path();
    let id = path
        .strip_prefix("/r/")
        .or_else(|| path.strip_prefix("/a/"))?;
    let suffix = id.strip_prefix(GEMINI_APP_ID_PREFIX)?;
    if !(1..=64).contains(&suffix.len())
        || !suffix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return None;
    }
    if refused_ids.contains(&id) {
        return None;
    }
    // Return a slice tied to `redirect` so callers do not allocate.
    redirect.rsplit('/').next().filter(|seg| *seg == id)
}

fn canonical_https_redirect(redirect: &str) -> Option<Url> {
    if redirect.len() > 512 {
        return None;
    }
    let url = Url::parse(redirect).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.query().is_some()
        || url.as_str() != redirect
    {
        return None;
    }
    Some(url)
}

fn is_gemini_web_redirect(uri: &str) -> bool {
    gemini_app_id(uri, REFUSED_GEMINI_APP_IDS).is_some()
}

/// Platform provenance bound to an OAuth token via its validated authorization redirect URI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Platform {
    #[serde(rename = "claude.ai")]
    ClaudeAi,
    // No `antigravity` since 2026-12-05: a token that names it no longer parses and is refused.
    #[serde(rename = "gemini-web")]
    GeminiWeb,
    #[serde(rename = "unknown")]
    Unknown,
}

impl Platform {
    pub fn from_redirect_uri(uri: &str) -> Self {
        if CALLBACKS.contains(&uri) {
            Self::ClaudeAi
        } else if is_gemini_web_redirect(uri) {
            Self::GeminiWeb
        } else {
            Self::Unknown
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::ClaudeAi => "claude.ai",
            Self::GeminiWeb => "gemini-web",
            Self::Unknown => "unknown",
        }
    }

    pub fn is_known(self) -> bool {
        !matches!(self, Self::Unknown)
    }
}

/// Verified caller provenance injected by `authorize_mcp` into HTTP request extensions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VerifiedAccess {
    pub via: Platform,
}

#[derive(Clone)]
pub struct Auth(Arc<Config>);

struct Config {
    issuer: String,
    resource: String,
    owner_passphrase: [u8; 32],
    link_token: [u8; 32],
    signing_key: Vec<u8>,
}

impl Auth {
    pub fn new(
        issuer: &str,
        passphrase: &str,
        link_token: &str,
        key: &str,
    ) -> Result<Self, &'static str> {
        let url = Url::parse(issuer)
            .map_err(|_| "PUBLIC_URL must be an HTTPS origin or HTTP loopback origin")?;
        if (!loopback(&url) || url.scheme() != "http") && url.scheme() != "https"
            || url.origin().ascii_serialization() != issuer
        {
            return Err("PUBLIC_URL must be a canonical origin without a trailing slash");
        }
        if key.len() < 32 || passphrase.is_empty() || link_token.is_empty() {
            return Err("set OWNER_PASSPHRASE, LINK_TOKEN and a SIGNING_KEY of at least 32 bytes");
        }
        if !link_token.bytes().all(|byte| byte.is_ascii_graphic()) {
            return Err("LINK_TOKEN must contain visible ASCII characters");
        }
        Ok(Self(Arc::new(Config {
            issuer: issuer.into(),
            resource: format!("{issuer}/mcp"),
            owner_passphrase: Sha256::digest(passphrase).into(),
            link_token: Sha256::digest(link_token).into(),
            signing_key: key.as_bytes().to_vec(),
        })))
    }

    pub fn issuer(&self) -> &str {
        &self.0.issuer
    }

    pub fn authority(&self) -> &str {
        self.0.issuer.split_once("://").unwrap().1
    }

    pub fn verify_access(&self, headers: &HeaderMap) -> Option<VerifiedAccess> {
        let token = bearer(headers).and_then(|token| self.verify::<Token>("access", token))?;
        if !self.valid_token(&token) {
            return None;
        }
        let via = token
            .via
            .unwrap_or_else(|| self.infer_client_via(&token.client_id));
        Some(VerifiedAccess { via })
    }

    fn infer_client_via(&self, client_id: &str) -> Platform {
        let Some(client) = self.verify::<Client>("client", client_id) else {
            return Platform::Unknown;
        };
        let mut inferred: Option<Platform> = None;
        for redirect in &client.redirects {
            let platform = Platform::from_redirect_uri(redirect);
            if !platform.is_known() {
                return Platform::Unknown;
            }
            match inferred {
                None => inferred = Some(platform),
                Some(prev) if prev != platform => return Platform::Unknown,
                Some(_) => {}
            }
        }
        inferred.unwrap_or(Platform::Unknown)
    }

    pub fn verify_link(&self, headers: &HeaderMap) -> bool {
        bearer(headers).is_some_and(|token| matches_secret(&self.0.link_token, token))
    }

    pub fn challenge(&self) -> HeaderValue {
        HeaderValue::from_str(&format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource/mcp\", scope=\"{SCOPE}\"",
            self.0.issuer
        )).expect("validated URL")
    }

    fn sign<T: Serialize>(&self, purpose: &str, value: &T) -> String {
        let data = URL_SAFE_NO_PAD.encode(serde_json::to_vec(value).expect("serializable claims"));
        let signature =
            URL_SAFE_NO_PAD.encode(self.mac(purpose, data.as_bytes()).finalize().into_bytes());
        format!("{data}.{signature}")
    }

    fn verify<T: DeserializeOwned>(&self, purpose: &str, signed: &str) -> Option<T> {
        if signed.len() > 12_000 {
            return None;
        }
        let (data, signature) = signed.split_once('.')?;
        let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
        self.mac(purpose, data.as_bytes())
            .verify_slice(&signature)
            .ok()?;
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(data).ok()?).ok()
    }

    fn mac(&self, purpose: &str, bytes: &[u8]) -> Hmac<Sha256> {
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.0.signing_key).expect("HMAC accepts any key size");
        for part in [
            self.0.issuer.as_bytes(),
            b"\0",
            purpose.as_bytes(),
            b"\0",
            bytes,
        ] {
            mac.update(part);
        }
        mac
    }

    fn client_secret(&self, client_id: &str) -> String {
        URL_SAFE_NO_PAD.encode(
            self.mac("client secret", client_id.as_bytes())
                .finalize()
                .into_bytes(),
        )
    }

    fn valid_resource(&self, resource: Option<&str>) -> bool {
        resource.is_none_or(|value| value == self.0.resource)
    }

    fn valid_token(&self, token: &Token) -> bool {
        token.iss == self.0.issuer
            && token.aud == self.0.resource
            && token.exp > Utc::now().timestamp()
            && self.client_still_allowed(&token.client_id)
    }

    /// A token counts only while every callback its client registered is still accepted.
    /// Removing a callback from `CALLBACKS` or adding a Gemini app ID to `REFUSED_GEMINI_APP_IDS`
    /// then ends the tokens of every client that registered it, a 90-day refresh token included,
    /// without rotating the signing key (which would sign every connector out). Every callback,
    /// not any: a client registered with agy's callback next to claude.ai's kept a token without
    /// `via` alive as `unknown` (review of bf5fd53, 2026-12-05).
    fn client_still_allowed(&self, client_id: &str) -> bool {
        self.client_still_allowed_with_refused(client_id, REFUSED_GEMINI_APP_IDS)
    }

    fn client_still_allowed_with_refused(&self, client_id: &str, refused_ids: &[&str]) -> bool {
        self.verify::<Client>("client", client_id)
            .is_some_and(|client| {
                !client.redirects.is_empty()
                    && client
                        .redirects
                        .iter()
                        .all(|r| Self::valid_redirect_with_refused(r, refused_ids))
            })
    }

    fn valid_redirect(&self, redirect: &str) -> bool {
        Self::valid_redirect_with_refused(redirect, REFUSED_GEMINI_APP_IDS)
    }

    fn valid_redirect_with_refused(redirect: &str, refused_ids: &[&str]) -> bool {
        if canonical_https_redirect(redirect).is_none() {
            return false;
        }
        CALLBACKS.contains(&redirect) || gemini_app_id(redirect, refused_ids).is_some()
    }

    fn mint_tokens(&self, client_id: &str, via: Platform) -> Response {
        let now = Utc::now().timestamp();
        let claims = |lifetime| Token {
            iss: self.0.issuer.clone(),
            aud: self.0.resource.clone(),
            exp: now + lifetime,
            client_id: client_id.into(),
            nonce: Uuid::new_v4(),
            via: Some(via),
        };
        no_store(Json(json!({
            "access_token": self.sign("access", &claims(ACCESS_SECONDS)),
            "refresh_token": self.sign("refresh", &claims(REFRESH_SECONDS)),
            "token_type": "Bearer",
            "expires_in": ACCESS_SECONDS,
            "scope": SCOPE,
        })))
    }
}

#[derive(Clone)]
pub struct OAuth {
    pub auth: Auth,
    pub broker: Broker,
}

pub fn routes(state: OAuth) -> Router {
    Router::new()
        .route(
            "/.well-known/oauth-protected-resource/mcp",
            get(resource_metadata),
        )
        .route(
            "/.well-known/oauth-protected-resource",
            get(resource_metadata),
        )
        .route(
            "/.well-known/oauth-authorization-server",
            get(server_metadata),
        )
        .route("/register", post(register))
        .route("/authorize", get(authorize_page).post(authorize))
        .route("/token", post(token))
        .with_state(state)
}

async fn resource_metadata(State(state): State<OAuth>) -> Json<Value> {
    Json(json!({
        "resource": state.auth.0.resource,
        "authorization_servers": [state.auth.0.issuer],
        "scopes_supported": [SCOPE],
        "bearer_methods_supported": ["header"]
    }))
}

async fn server_metadata(State(state): State<OAuth>) -> Json<Value> {
    let issuer = &state.auth.0.issuer;
    Json(json!({
        "issuer": issuer,
        "authorization_endpoint": format!("{issuer}/authorize"),
        "token_endpoint": format!("{issuer}/token"),
        "registration_endpoint": format!("{issuer}/register"),
        "response_types_supported": ["code"],
        "grant_types_supported": ["authorization_code", "refresh_token"],
        "token_endpoint_auth_methods_supported": ["none", "client_secret_basic", "client_secret_post"],
        "code_challenge_methods_supported": ["S256"],
        "scopes_supported": [SCOPE],
        "authorization_response_iss_parameter_supported": true,
    }))
}

#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum ClientAuth {
    None,
    #[default]
    ClientSecretBasic,
    ClientSecretPost,
}

#[derive(Deserialize)]
struct Registration {
    redirect_uris: Vec<String>,
    #[serde(default)]
    token_endpoint_auth_method: ClientAuth,
    grant_types: Option<Vec<String>>,
    response_types: Option<Vec<String>>,
    client_name: Option<String>,
    scope: Option<String>,
}

#[derive(Deserialize, Serialize)]
struct Client {
    id: Uuid,
    redirects: Vec<String>,
    auth: ClientAuth,
}

fn format_register_log(input: &Registration) -> String {
    let redirects: Vec<String> = input
        .redirect_uris
        .iter()
        .take(MAX_REGISTER_REDIRECTS)
        .map(|uri| uri.chars().take(MAX_LOGGED_REDIRECT_CHARS).collect())
        .collect();
    let grants: Option<Vec<String>> = input.grant_types.as_ref().map(|items| {
        items
            .iter()
            .take(MAX_REGISTER_REDIRECTS)
            .map(|grant| grant.chars().take(64).collect())
            .collect()
    });
    format!(
        "redirect_uris_count={} redirect_uris={redirects:?} auth_method={:?} grant_types={grants:?}",
        input.redirect_uris.len(),
        input.token_endpoint_auth_method,
    )
}

/// What a registration body that does not fit `Registration` looked like: its keys and the fields
/// the refusal turns on, never a value of any other field. Without this a client that sends an
/// unknown `token_endpoint_auth_method` or a field of another type is refused with nothing to go on.
fn format_unparsed_register_log(body: &Value) -> String {
    let cut = |text: &str, limit: usize| text.chars().take(limit).collect::<String>();
    let strings = |value: Option<&Value>| -> Option<Vec<String>> {
        value.and_then(Value::as_array).map(|items| {
            items
                .iter()
                .take(MAX_REGISTER_REDIRECTS)
                .map(|item| match item.as_str() {
                    Some(text) => cut(text, MAX_LOGGED_REDIRECT_CHARS),
                    None => "<not a string>".to_owned(),
                })
                .collect()
        })
    };
    let keys: Vec<String> = body
        .as_object()
        .map(|object| object.keys().take(24).map(|key| cut(key, 48)).collect())
        .unwrap_or_default();
    let auth_method = body
        .get("token_endpoint_auth_method")
        .map(|value| match value.as_str() {
            Some(text) => cut(text, 64),
            None => "<not a string>".to_owned(),
        });
    format!(
        "keys={keys:?} redirect_uris={:?} auth_method={auth_method:?} grant_types={:?} response_types={:?}",
        strings(body.get("redirect_uris")),
        strings(body.get("grant_types")),
        strings(body.get("response_types")),
    )
}

async fn register(State(state): State<OAuth>, request: Request) -> Response {
    let content_type: Option<String> = request
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.chars().take(64).collect());
    let Ok(Json(body)) = Json::<Value>::from_request(request, &state).await else {
        eprintln!("oauth register refused: reason=not_json content_type={content_type:?}");
        return oauth_error(StatusCode::BAD_REQUEST, "invalid_client_metadata");
    };
    let input = match Registration::deserialize(&body) {
        Ok(input) => input,
        Err(error) => {
            let error: String = error.to_string().chars().take(200).collect();
            eprintln!(
                "oauth register refused: reason=invalid_fields error={error:?} {}",
                format_unparsed_register_log(&body)
            );
            return oauth_error(StatusCode::BAD_REQUEST, "invalid_client_metadata");
        }
    };
    if input.redirect_uris.is_empty()
        || input.redirect_uris.len() > MAX_REGISTER_REDIRECTS
        || input
            .redirect_uris
            .iter()
            .any(|uri| !state.auth.valid_redirect(uri))
    {
        let reason = if input.redirect_uris.is_empty() {
            "empty_redirect_uris"
        } else if input.redirect_uris.len() > MAX_REGISTER_REDIRECTS {
            "too_many_redirect_uris"
        } else {
            "disallowed_redirect_uri"
        };
        eprintln!(
            "oauth register refused: reason={reason} {}",
            format_register_log(&input)
        );
        return oauth_error(StatusCode::BAD_REQUEST, "invalid_redirect_uri");
    }
    if input.grant_types.as_ref().is_some_and(|grants| {
        !grants.iter().any(|grant| grant == "authorization_code")
            || grants
                .iter()
                .any(|grant| !matches!(grant.as_str(), "authorization_code" | "refresh_token"))
    }) || input
        .response_types
        .as_ref()
        .is_some_and(|types| types != &["code"])
        || !valid_scope(input.scope.as_deref())
    {
        eprintln!(
            "oauth register refused: reason=invalid_client_metadata {}",
            format_register_log(&input)
        );
        return oauth_error(StatusCode::BAD_REQUEST, "invalid_client_metadata");
    }
    eprintln!(
        "oauth register accepted: reason=ok {}",
        format_register_log(&input)
    );
    let client = Client {
        id: Uuid::new_v4(),
        redirects: input.redirect_uris,
        auth: input.token_endpoint_auth_method,
    };
    let id = state.auth.sign("client", &client);
    let mut output = json!({
        "client_id": id,
        "client_id_issued_at": Utc::now().timestamp(),
        "redirect_uris": client.redirects,
        "token_endpoint_auth_method": client.auth,
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "scope": SCOPE,
    });
    if let Some(name) = input.client_name {
        output["client_name"] = json!(name);
    }
    if client.auth != ClientAuth::None {
        output["client_secret"] = json!(state.auth.client_secret(&id));
        output["client_secret_expires_at"] = json!(0);
    }
    no_store((StatusCode::CREATED, Json(output)))
}

#[derive(Deserialize)]
struct Authorization {
    client_id: String,
    redirect_uri: String,
    response_type: Option<String>,
    state: Option<String>,
    scope: Option<String>,
    resource: Option<String>,
    code_challenge: Option<String>,
    code_challenge_method: Option<String>,
}

#[derive(Deserialize)]
struct Approval {
    passphrase: String,
}

#[derive(Serialize, Deserialize)]
struct Code {
    id: Uuid,
    client_id: String,
    redirect_uri: String,
    challenge: String,
}

#[derive(Serialize, Deserialize)]
struct Token {
    iss: String,
    aud: String,
    exp: i64,
    client_id: String,
    nonce: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    via: Option<Platform>,
}

enum AuthorizationError {
    InvalidClient,
    InvalidRedirect,
    Redirect(&'static str),
}

impl AuthorizationError {
    fn respond(self, auth: &Auth, request: &Authorization) -> Response {
        match self {
            Self::InvalidClient => oauth_error(StatusCode::BAD_REQUEST, "invalid_client"),
            Self::InvalidRedirect => oauth_error(StatusCode::BAD_REQUEST, "invalid_redirect_uri"),
            Self::Redirect(error) => redirect(auth, request, "error", error),
        }
    }
}

fn validate_authorization(
    auth: &Auth,
    request: &Authorization,
) -> Result<String, AuthorizationError> {
    let Some(client) = auth.verify::<Client>("client", &request.client_id) else {
        return Err(AuthorizationError::InvalidClient);
    };
    // The list at registration time isn't enough: a callback removed since then stays refused.
    if !client.redirects.contains(&request.redirect_uri)
        || !auth.valid_redirect(&request.redirect_uri)
    {
        return Err(AuthorizationError::InvalidRedirect);
    }
    if request.response_type.as_deref() != Some("code") {
        return Err(AuthorizationError::Redirect("unsupported_response_type"));
    }
    if !valid_scope(request.scope.as_deref()) {
        return Err(AuthorizationError::Redirect("invalid_scope"));
    }
    if !auth.valid_resource(request.resource.as_deref()) {
        return Err(AuthorizationError::Redirect("invalid_target"));
    }
    match (
        request.code_challenge_method.as_deref(),
        request.code_challenge.as_deref(),
    ) {
        (Some("S256"), Some(challenge))
            if challenge.len() == 43 && URL_SAFE_NO_PAD.decode(challenge).is_ok() =>
        {
            Ok(challenge.into())
        }
        _ => Err(AuthorizationError::Redirect("invalid_request")),
    }
}

async fn authorize_page(
    State(state): State<OAuth>,
    Query(input): Query<Authorization>,
) -> Response {
    if let Err(error) = validate_authorization(&state.auth, &input) {
        return error.respond(&state.auth, &input);
    }
    let origin = Url::parse(&input.redirect_uri)
        .expect("validated redirect URI")
        .origin()
        .ascii_serialization();
    let mut response = no_store(Html(format!(
        "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
         <title>Agents Relay</title><h1>Connect to Agents Relay</h1>\
         <p>The connector at <strong>{origin}</strong> will be able to read Vitals checklists, edit items and use agent mail.</p>\
         <form method=\"post\"><label>Owner passphrase <input name=\"passphrase\" type=\"password\" autocomplete=\"current-password\" required></label>\
         <button type=\"submit\">Authorize</button></form></html>"
    )));
    // Browsers apply form-action to every redirect that answers the form, so the
    // registered callback's origin must be allowed or the browser stays on this page.
    // Google's callbacks (production, sandbox, test) answer with a further redirect into its
    // own app (seen 2026-12-04).
    let onward = if is_gemini_web_redirect(&input.redirect_uri) {
        " https://gemini.google.com https://accounts.google.com"
    } else {
        ""
    };
    response.headers_mut().insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_str(&format!(
            "default-src 'none'; frame-ancestors 'none'; form-action 'self' {origin}{onward}; base-uri 'none'"
        ))
        .expect("an ASCII origin is a valid header value"),
    );
    response.headers_mut().insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    response.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    response
}

async fn authorize(
    State(state): State<OAuth>,
    Query(input): Query<Authorization>,
    Form(approval): Form<Approval>,
) -> Response {
    let challenge = match validate_authorization(&state.auth, &input) {
        Ok(challenge) => challenge,
        Err(error) => return error.respond(&state.auth, &input),
    };
    if !state.broker.allow_login_attempt().await
        || !matches_secret(&state.auth.0.owner_passphrase, &approval.passphrase)
    {
        return redirect(&state.auth, &input, "error", "access_denied");
    }
    let ticket = Code {
        id: Uuid::new_v4(),
        client_id: input.client_id.clone(),
        redirect_uri: input.redirect_uri.clone(),
        challenge,
    };
    if !state.broker.issue_code(ticket.id).await {
        return redirect(&state.auth, &input, "error", "temporarily_unavailable");
    }
    redirect(
        &state.auth,
        &input,
        "code",
        &state.auth.sign("code", &ticket),
    )
}

#[derive(Deserialize)]
struct Exchange {
    grant_type: String,
    client_id: Option<String>,
    client_secret: Option<String>,
    code: Option<String>,
    code_verifier: Option<String>,
    redirect_uri: Option<String>,
    refresh_token: Option<String>,
    resource: Option<String>,
    scope: Option<String>,
}

async fn token(
    State(state): State<OAuth>,
    headers: HeaderMap,
    Form(input): Form<Exchange>,
) -> Response {
    let auth = state.auth;
    let Some(id) = authenticate_client(&auth, &headers, &input) else {
        return oauth_error(StatusCode::UNAUTHORIZED, "invalid_client");
    };
    if !auth.valid_resource(input.resource.as_deref()) {
        return oauth_error(StatusCode::BAD_REQUEST, "invalid_target");
    }
    if !valid_scope(input.scope.as_deref()) {
        return oauth_error(StatusCode::BAD_REQUEST, "invalid_scope");
    }
    let via = match input.grant_type.as_str() {
        "authorization_code" => {
            let Some(code) = input
                .code
                .as_deref()
                .and_then(|raw| auth.verify::<Code>("code", raw))
            else {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant");
            };
            if code.client_id != id
                || input.redirect_uri.as_deref() != Some(&code.redirect_uri)
                || !input
                    .code_verifier
                    .as_deref()
                    .is_some_and(|verifier| check_pkce(&code.challenge, verifier))
                || !state.broker.consume_code(code.id).await
            {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant");
            }
            Platform::from_redirect_uri(&code.redirect_uri)
        }
        "refresh_token" => {
            let Some(refresh) = input
                .refresh_token
                .as_deref()
                .and_then(|raw| auth.verify::<Token>("refresh", raw))
            else {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant");
            };
            if !auth.valid_token(&refresh) || refresh.client_id != id {
                return oauth_error(StatusCode::BAD_REQUEST, "invalid_grant");
            }
            refresh.via.unwrap_or_else(|| auth.infer_client_via(&id))
        }
        _ => return oauth_error(StatusCode::BAD_REQUEST, "unsupported_grant_type"),
    };
    auth.mint_tokens(&id, via)
}

fn authenticate_client(auth: &Auth, headers: &HeaderMap, input: &Exchange) -> Option<String> {
    let (id, supplied, method) = if let Some(header) = headers.get(header::AUTHORIZATION) {
        // One secret per request. Some clients repeat their ID in the body (RFC 6749 3.2.1).
        // An empty body field carries no secret.
        if input
            .client_secret
            .as_deref()
            .is_some_and(|body| !body.is_empty())
        {
            return None;
        }
        let (scheme, encoded) = header.to_str().ok()?.split_once(' ')?;
        if !scheme.eq_ignore_ascii_case("basic") {
            return None;
        }
        // Signed IDs and secrets only use URL-safe characters and do not require form escapes.
        let basic = String::from_utf8(STANDARD.decode(encoded).ok()?).ok()?;
        let (id, password) = basic.split_once(':')?;
        (
            id.to_owned(),
            Some(password.to_owned()),
            ClientAuth::ClientSecretBasic,
        )
    } else {
        // An empty body field carries no secret here either (found by Neon, 2026-12-04).
        let secret = input.client_secret.clone().filter(|body| !body.is_empty());
        let method = if secret.is_some() {
            ClientAuth::ClientSecretPost
        } else {
            ClientAuth::None
        };
        (input.client_id.clone()?, secret, method)
    };
    if input.client_id.as_ref().is_some_and(|body| *body != id) {
        return None;
    }
    let client = auth.verify::<Client>("client", &id)?;
    if client.redirects.is_empty() || !client.redirects.iter().all(|r| auth.valid_redirect(r)) {
        return None;
    }
    // A client with a secret may send it either way (the Gemini web app, 2026-12-04);
    // a public client sends none.
    if (method == ClientAuth::None) != (client.auth == ClientAuth::None) {
        return None;
    }
    if let Some(password) = supplied
        && !matches_secret(&Sha256::digest(auth.client_secret(&id)).into(), &password)
    {
        return None;
    }
    Some(id)
}

fn check_pkce(challenge: &str, verifier: &str) -> bool {
    (43..=128).contains(&verifier.len())
        && verifier
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-._~".contains(&byte))
        && bool::from(
            URL_SAFE_NO_PAD
                .encode(Sha256::digest(verifier))
                .as_bytes()
                .ct_eq(challenge.as_bytes()),
        )
}

fn valid_scope(scope: Option<&str>) -> bool {
    scope.is_none_or(|scope| scope.split_ascii_whitespace().all(|part| part == SCOPE))
}

fn loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

fn matches_secret(expected: &[u8; 32], supplied: &str) -> bool {
    let actual: [u8; 32] = Sha256::digest(supplied).into();
    bool::from(expected.ct_eq(&actual))
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let (scheme, token) = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then_some(token)
}

fn redirect(auth: &Auth, authorization: &Authorization, key: &str, value: &str) -> Response {
    let mut destination = Url::parse(&authorization.redirect_uri).expect("validated redirect URI");
    destination
        .query_pairs_mut()
        .append_pair(key, value)
        .append_pair("iss", &auth.0.issuer);
    if let Some(state) = &authorization.state {
        destination.query_pairs_mut().append_pair("state", state);
    }
    no_store((
        StatusCode::SEE_OTHER,
        [(header::LOCATION, destination.as_str())],
    ))
}

fn no_store(response: impl IntoResponse) -> Response {
    let mut response = response.into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
        .headers_mut()
        .insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    response
}

fn oauth_error(status: StatusCode, error: &'static str) -> Response {
    no_store((status, Json(json!({ "error": error }))))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorize_refuses_callback_removed_after_registration() {
        let auth = Auth::new(
            "https://agents.example",
            "owner-passphrase",
            "link-token-value",
            "0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        let removed = "https://chatgpt.com/connector_platform_oauth_redirect".to_owned();
        let kept = CALLBACKS[0].to_owned();
        let client_id = auth.sign(
            "client",
            &Client {
                id: Uuid::new_v4(),
                redirects: vec![removed.clone(), kept.clone()],
                auth: ClientAuth::None,
            },
        );
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest("v".repeat(43)));
        let request = |redirect_uri| Authorization {
            client_id: client_id.clone(),
            redirect_uri,
            response_type: Some("code".into()),
            state: Some("s".into()),
            scope: Some(SCOPE.into()),
            resource: Some("https://agents.example/mcp".into()),
            code_challenge: Some(challenge.clone()),
            code_challenge_method: Some("S256".into()),
        };

        assert!(matches!(
            validate_authorization(&auth, &request(removed)),
            Err(AuthorizationError::InvalidRedirect)
        ));
        assert!(validate_authorization(&auth, &request(kept)).is_ok());
    }

    #[test]
    fn a18_antigravity_callback_and_its_tokens_are_refused() {
        let auth = Auth::new(
            "https://agents.example",
            "owner-passphrase",
            "link-token-value",
            "0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        let agy = "https://antigravity.google/oauth-callback".to_owned();
        assert!(!auth.valid_redirect(&agy));
        // A client that agy registered while its callback was allowed (2026-12-04).
        let agy_client = auth.sign(
            "client",
            &Client {
                id: Uuid::new_v4(),
                redirects: vec![agy.clone()],
                auth: ClientAuth::None,
            },
        );
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest("v".repeat(43)));
        let authorize = Authorization {
            client_id: agy_client.clone(),
            redirect_uri: agy,
            response_type: Some("code".into()),
            state: Some("s".into()),
            scope: Some(SCOPE.into()),
            resource: Some("https://agents.example/mcp".into()),
            code_challenge: Some(challenge),
            code_challenge_method: Some("S256".into()),
        };
        assert!(matches!(
            validate_authorization(&auth, &authorize),
            Err(AuthorizationError::InvalidRedirect)
        ));

        // Tokens it already holds end too: with via "antigravity" (since e11fa86) or without via.
        let claude_client = auth.sign(
            "client",
            &Client {
                id: Uuid::new_v4(),
                redirects: vec![CALLBACKS[0].to_owned()],
                auth: ClientAuth::None,
            },
        );
        let token = |purpose: &str, client_id: &str, via: Option<&str>| {
            let mut claims = json!({
                "iss": "https://agents.example",
                "aud": "https://agents.example/mcp",
                "exp": Utc::now().timestamp() + 300,
                "client_id": client_id,
                "nonce": Uuid::new_v4(),
            });
            if let Some(via) = via {
                claims["via"] = json!(via);
            }
            auth.sign(purpose, &claims)
        };
        let bearer = |token: String| {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {token}")).unwrap(),
            );
            headers
        };
        for via in [Some("antigravity"), None] {
            assert_eq!(
                auth.verify_access(&bearer(token("access", &agy_client, via))),
                None
            );
            let refresh = auth
                .verify::<Token>("refresh", &token("refresh", &agy_client, via))
                .is_some_and(|refresh| auth.valid_token(&refresh));
            assert!(!refresh, "refresh with via {via:?}");
        }
        // A client that registered agy's callback next to claude.ai's ends too.
        let mixed_client = auth.sign(
            "client",
            &Client {
                id: Uuid::new_v4(),
                redirects: vec![
                    "https://antigravity.google/oauth-callback".to_owned(),
                    CALLBACKS[0].to_owned(),
                ],
                auth: ClientAuth::None,
            },
        );
        for via in [Some("claude.ai"), None] {
            assert_eq!(
                auth.verify_access(&bearer(token("access", &mixed_client, via))),
                None
            );
            let refresh = auth
                .verify::<Token>("refresh", &token("refresh", &mixed_client, via))
                .is_some_and(|refresh| auth.valid_token(&refresh));
            assert!(!refresh, "mixed client refresh with via {via:?}");
        }
        assert_eq!(
            auth.verify_access(&bearer(token("access", &claude_client, Some("claude.ai")))),
            Some(VerifiedAccess {
                via: Platform::ClaudeAi
            })
        );
        assert_eq!(
            auth.verify_access(&bearer(token("access", &claude_client, None))),
            Some(VerifiedAccess {
                via: Platform::ClaudeAi
            })
        );
    }

    const GEMINI_2026_12_04: &str = "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-e09b03435093e9b77f05e4cb";

    #[test]
    fn legacy_token_inherits_unambiguous_client_platform_or_unknown() {
        let auth = Auth::new(
            "https://agents.example",
            "owner-passphrase",
            "link-token-value",
            "0123456789abcdef0123456789abcdef",
        )
        .unwrap();
        let single_id = auth.sign(
            "client",
            &Client {
                id: Uuid::new_v4(),
                redirects: vec![GEMINI_2026_12_04.to_owned()],
                auth: ClientAuth::None,
            },
        );
        let multi_id = auth.sign(
            "client",
            &Client {
                id: Uuid::new_v4(),
                redirects: vec![CALLBACKS[0].to_owned(), GEMINI_2026_12_04.to_owned()],
                auth: ClientAuth::None,
            },
        );
        let make_headers = |client_id: String, via: Option<Platform>| {
            let tok = auth.sign(
                "access",
                &Token {
                    iss: "https://agents.example".into(),
                    aud: "https://agents.example/mcp".into(),
                    exp: Utc::now().timestamp() + 300,
                    client_id,
                    nonce: Uuid::new_v4(),
                    via,
                },
            );
            let mut h = HeaderMap::new();
            h.insert(
                header::AUTHORIZATION,
                HeaderValue::from_str(&format!("Bearer {tok}")).unwrap(),
            );
            h
        };

        assert_eq!(
            auth.verify_access(&make_headers(single_id, None)),
            Some(VerifiedAccess {
                via: Platform::GeminiWeb
            })
        );
        assert_eq!(
            auth.verify_access(&make_headers(multi_id.clone(), None)),
            Some(VerifiedAccess {
                via: Platform::Unknown
            })
        );
        assert_eq!(
            auth.verify_access(&make_headers(multi_id, Some(Platform::ClaudeAi))),
            Some(VerifiedAccess {
                via: Platform::ClaudeAi
            })
        );
    }

    #[test]
    fn gemini_web_redirect_pattern_refusal_list_and_register_log() {
        let auth = Auth::new(
            "https://agents.example",
            "owner-passphrase",
            "link-token-value",
            "0123456789abcdef0123456789abcdef",
        )
        .unwrap();

        // 2026-12-04 pinned address and all six Google DCR host/path combinations count as GeminiWeb.
        let six_google = [
            GEMINI_2026_12_04,
            "https://oauth-redirect.googleusercontent.com/a/user_bound_custom-mcp-e09b03435093e9b77f05e4cb",
            "https://oauth-redirect-sandbox.googleusercontent.com/r/user_bound_custom-mcp-e09b03435093e9b77f05e4cb",
            "https://oauth-redirect-sandbox.googleusercontent.com/a/user_bound_custom-mcp-e09b03435093e9b77f05e4cb",
            "https://oauth-redirect-test.googleusercontent.com/r/user_bound_custom-mcp-e09b03435093e9b77f05e4cb",
            "https://oauth-redirect-test.googleusercontent.com/a/user_bound_custom-mcp-e09b03435093e9b77f05e4cb",
        ];
        for uri in six_google {
            assert!(auth.valid_redirect(uri), "expected valid: {uri}");
            assert_eq!(
                Platform::from_redirect_uri(uri),
                Platform::GeminiWeb,
                "{uri}"
            );
        }
        // Boundary: 1-char and 64-char suffixes accepted, 0-char and 65-char rejected.
        let min_id =
            format!("https://oauth-redirect.googleusercontent.com/r/{GEMINI_APP_ID_PREFIX}a");
        let max_id = format!(
            "https://oauth-redirect.googleusercontent.com/a/{GEMINI_APP_ID_PREFIX}{}",
            "A_1-".repeat(16)
        );
        let too_long_id = format!(
            "https://oauth-redirect.googleusercontent.com/r/{GEMINI_APP_ID_PREFIX}{}",
            "a".repeat(65)
        );
        assert!(auth.valid_redirect(&min_id));
        assert!(auth.valid_redirect(&max_id));
        assert!(!auth.valid_redirect(&too_long_id));

        for bad in [
            "https://oauth-redirect.googleusercontent.com.example/r/user_bound_custom-mcp-abc123",
            "https://sub.oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-abc123",
            "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-abc123/extra",
            "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-abc123?x=1",
            "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-abc123#frag",
            "https://oauth-redirect.googleusercontent.com/r/abc123",
            "https://oauth-redirect.googleusercontent.com/a/other-app-123",
            "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-",
            "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-a.b",
            "https://oauth-redirect.googleusercontent.com/x/user_bound_custom-mcp-abc123",
            "http://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-abc123",
            "https://oauth-redirect.googleusercontent.com:8443/r/user_bound_custom-mcp-abc123",
        ] {
            assert!(!auth.valid_redirect(bad), "expected refused: {bad}");
            assert_eq!(Platform::from_redirect_uri(bad), Platform::Unknown, "{bad}");
        }

        // Adding an app ID to the refused list ends clients that registered it without affecting others.
        let refused = ["user_bound_custom-mcp-e09b03435093e9b77f05e4cb"];
        assert!(!Auth::valid_redirect_with_refused(
            GEMINI_2026_12_04,
            &refused
        ));
        let revoked_client = auth.sign(
            "client",
            &Client {
                id: Uuid::new_v4(),
                redirects: six_google.iter().map(|s| (*s).to_owned()).collect(),
                auth: ClientAuth::ClientSecretBasic,
            },
        );
        let other_gemini_client = auth.sign(
            "client",
            &Client {
                id: Uuid::new_v4(),
                redirects: vec![
                    "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-111111111111111111111111"
                        .to_owned(),
                ],
                auth: ClientAuth::ClientSecretBasic,
            },
        );
        let claude_client = auth.sign(
            "client",
            &Client {
                id: Uuid::new_v4(),
                redirects: vec![CALLBACKS[0].to_owned()],
                auth: ClientAuth::None,
            },
        );
        assert!(auth.client_still_allowed(&revoked_client));
        assert!(!auth.client_still_allowed_with_refused(&revoked_client, &refused));
        assert!(auth.client_still_allowed_with_refused(&other_gemini_client, &refused));
        assert!(auth.client_still_allowed_with_refused(&claude_client, &refused));

        // Registration log line omits client_name, caps to 8 URIs and truncates each URI to 200 chars.
        let long_uri = format!(
            "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-{}",
            "x".repeat(250)
        );
        let reg = Registration {
            redirect_uris: (0..10).map(|i| format!("{long_uri}-{i}")).collect(),
            token_endpoint_auth_method: ClientAuth::ClientSecretBasic,
            grant_types: Some(vec!["authorization_code".into(), "refresh_token".into()]),
            response_types: Some(vec!["code".into()]),
            client_name: Some("secret-name-never-logged".into()),
            scope: Some(SCOPE.into()),
        };
        let line = format_register_log(&reg);
        assert!(line.contains("redirect_uris_count=10"), "{line}");
        assert!(!line.contains("secret-name-never-logged"), "{line}");
        assert!(line.contains("ClientSecretBasic"), "{line}");
        assert!(line.contains("authorization_code"), "{line}");
        assert!(!line.contains("-8\""), "must log at most 8 URIs: {line}");
        assert!(
            !line.contains(&"x".repeat(201)),
            "must cut URIs at 200 chars: {line}"
        );

        // A body that does not fit `Registration` is logged by its keys and the deciding fields.
        let unparsed = json!({
            "redirect_uris": ["https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-abc", 7],
            "token_endpoint_auth_method": "private_key_jwt",
            "grant_types": ["authorization_code"],
            "client_name": "secret-name-never-logged",
            "software_statement": "value-never-logged",
        });
        assert!(Registration::deserialize(&unparsed).is_err());
        let line = format_unparsed_register_log(&unparsed);
        assert!(line.contains("private_key_jwt"), "{line}");
        assert!(line.contains("software_statement"), "{line}");
        assert!(line.contains("<not a string>"), "{line}");
        assert!(!line.contains("secret-name-never-logged"), "{line}");
        assert!(!line.contains("value-never-logged"), "{line}");
    }
}
