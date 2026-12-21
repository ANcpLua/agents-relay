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

use crate::broker::{Broker, LOGIN_ATTEMPTS_PER_MINUTE};

const SCOPE: &str = "agents";
// claude.ai's connector callback, matched exactly.
// Antigravity's callback (https://antigravity.google/oauth-callback) was removed on 2026-12-05,
// rollout step 5 of agent mail v2: the relay sees the program, not the model, so agy reaches
// the Mac only through local-agents, where the Neon check runs (spec Q6, A18).
const CALLBACKS: [&str; 1] = ["https://claude.ai/api/mcp/auth_callback"];

/// Google's redirect hosts for Gemini Web custom apps, each with `/r/<id>` and `/a/<id>`
/// (developers.google.com/connected-apps/mcp/oauth, read 2026-12-08). Gemini registers all six
/// addresses in one request (relay log, 2026-12-08 00:08 CET), so registration and a client's
/// validity accept every host. Codes go to `GEMINI_CODE_HOST` only.
const GEMINI_REDIRECT_HOSTS: [&str; 3] = [
    GEMINI_CODE_HOST,
    "oauth-redirect-sandbox.googleusercontent.com",
    "oauth-redirect-test.googleusercontent.com",
];
/// The one Gemini host /authorize sends a code or an error to. The sandbox and test hosts are
/// Google's non-production services, and nothing documents how they handle a code; Gemini's
/// sign-in pages on 2026-12-04 and 2026-12-08 named this host (review of 26b7b2a, finding 4).
const GEMINI_CODE_HOST: &str = "oauth-redirect.googleusercontent.com";
/// Gemini Web custom apps this relay accepts: the `<id>` after `/r/` or `/a/`, compared exactly.
/// The ID follows the MCP server URL: Alexander's connect dialogs for this relay showed this one
/// on 2026-12-04 and again on 2026-12-08, while GitHub's server got another. Any other app, from
/// any Google account, is refused at registration and at /authorize, so it never reaches the
/// passphrase page (review of 26b7b2a, finding 1). Removing an ID and deploying ends every client
/// that registered it, with its tokens and pending codes, without rotating `SIGNING_KEY`.
const GEMINI_APP_IDS: &[&str] = &["user_bound_custom-mcp-e09b03435093e9b77f05e4cb"];
const MAX_REGISTER_REDIRECTS: usize = 8;
const MAX_LOGGED_REDIRECT_CHARS: usize = 200;
/// Every OAuth log line is ASCII and at most this long (review of 26b7b2a, finding 6).
const MAX_LOG_LINE_BYTES: usize = 4096;

const ACCESS_SECONDS: i64 = 3600;
const REFRESH_SECONDS: i64 = 90 * 86400;

/// A Gemini Web address: one of Google's three hosts, path `/r/<id>` or `/a/<id>` with an
/// allow-listed `<id>`, in canonical form. Returns the host and the app ID.
fn gemini_redirect(redirect: &str) -> Option<(&'static str, &'static str)> {
    let url = canonical_https_redirect(redirect)?;
    let Some(Host::Domain(host)) = url.host() else {
        return None;
    };
    let host = GEMINI_REDIRECT_HOSTS
        .into_iter()
        .find(|known| *known == host)?;
    let path = url.path();
    let id = path
        .strip_prefix("/r/")
        .or_else(|| path.strip_prefix("/a/"))?;
    let app = GEMINI_APP_IDS.iter().copied().find(|known| *known == id)?;
    Some((host, app))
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
    gemini_redirect(uri).is_some()
}

/// Every address a client may register and keep: claude.ai's callback or a Gemini Web address.
fn accepted_redirect(redirect: &str) -> bool {
    CALLBACKS.contains(&redirect) || is_gemini_web_redirect(redirect)
}

/// The addresses /authorize sends a code or an error to: claude.ai's callback, or a Gemini Web
/// address on Google's production host.
fn code_redirect(redirect: &str) -> bool {
    CALLBACKS.contains(&redirect)
        || gemini_redirect(redirect).is_some_and(|(host, _)| host == GEMINI_CODE_HOST)
}

/// A registered client counts while it has addresses and every one is still accepted: removing
/// claude.ai's callback from `CALLBACKS` or an app ID from `GEMINI_APP_IDS` ends its tokens, a
/// 90-day refresh token included, its pending codes and its sign-ins, without rotating the
/// signing key (which would sign every connector out). Every address, not any: a client
/// registered with agy's callback next to claude.ai's kept a token without `via` alive as
/// `unknown` (review of bf5fd53, 2026-12-05).
fn client_allowed(client: &Client) -> bool {
    !client.redirects.is_empty() && client.redirects.iter().all(|r| accepted_redirect(r))
}

/// The platform of a token from before `via` was stamped (e11fa86): its client's addresses,
/// when they all name one platform; otherwise `unknown`.
fn infer_client_via(client: &Client) -> Platform {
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedAccess {
    pub via: Platform,
    pub client: ClientTag,
}

/// The signed-in client behind a token: its UUID and its apps (`claude.ai` or Gemini app IDs,
/// comma-separated), stored with the mail it queues and on the inboxes it uses. Calls without
/// a token (tests, the relay's own) have none.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientTag {
    pub id: Option<Uuid>,
    pub apps: String,
}

impl ClientTag {
    fn of(client: &Client) -> Self {
        Self {
            id: Some(client.id),
            apps: client_apps(client),
        }
    }

    /// The UUID as stored, or empty.
    pub fn label(&self) -> String {
        self.id.map(|id| id.to_string()).unwrap_or_default()
    }
}

/// Whether one app label of a stored record is still accepted: `claude.ai` while `CALLBACKS`
/// holds its callback, a Gemini app ID while `GEMINI_APP_IDS` lists it. At start the relay
/// drops the sign-in records and queued mail of apps no longer listed (`Store::end_unlisted`).
pub fn app_listed(app: &str) -> bool {
    if app == "claude.ai" {
        !CALLBACKS.is_empty()
    } else {
        GEMINI_APP_IDS.contains(&app)
    }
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

    /// The token check of the MCP layer (`authorize_mcp` in lib.rs): a valid access token of a
    /// client that still counts, with its platform and the client for the stored records.
    pub fn verify_access(&self, headers: &HeaderMap) -> Option<VerifiedAccess> {
        let token = bearer(headers).and_then(|token| self.verify::<Token>("access", token))?;
        let client = self.token_client(&token)?;
        let via = token.via.unwrap_or_else(|| infer_client_via(&client));
        Some(VerifiedAccess {
            via,
            client: ClientTag::of(&client),
        })
    }

    /// The one rule for whether a token counts: issuer, audience and expiry, and its client
    /// still allowed (`client_allowed`, the rule registration, /authorize and /token apply to
    /// the client they see). Access tokens in the MCP layer and refresh tokens at /token both
    /// come through here.
    fn token_client(&self, token: &Token) -> Option<Client> {
        if token.iss != self.0.issuer
            || token.aud != self.0.resource
            || token.exp <= Utc::now().timestamp()
        {
            return None;
        }
        self.verify::<Client>("client", &token.client_id)
            .filter(client_allowed)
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
        self.token_client(token).is_some()
    }

    /// The client's UUID for a log line, or `-` when the ID doesn't verify.
    fn client_label(&self, client_id: &str) -> String {
        self.verify::<Client>("client", client_id)
            .map_or_else(|| "-".to_owned(), |client| client.id.to_string())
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
        log(&format!(
            "oauth register refused: reason=not_json content_type={content_type:?}"
        ));
        return oauth_error(StatusCode::BAD_REQUEST, "invalid_client_metadata");
    };
    let input = match Registration::deserialize(&body) {
        Ok(input) => input,
        Err(error) => {
            let error: String = error.to_string().chars().take(200).collect();
            log(&format!(
                "oauth register refused: reason=invalid_fields error={error:?} {}",
                format_unparsed_register_log(&body)
            ));
            return oauth_error(StatusCode::BAD_REQUEST, "invalid_client_metadata");
        }
    };
    if input.redirect_uris.is_empty()
        || input.redirect_uris.len() > MAX_REGISTER_REDIRECTS
        || input
            .redirect_uris
            .iter()
            .any(|uri| !accepted_redirect(uri))
    {
        let reason = if input.redirect_uris.is_empty() {
            "empty_redirect_uris"
        } else if input.redirect_uris.len() > MAX_REGISTER_REDIRECTS {
            "too_many_redirect_uris"
        } else {
            "disallowed_redirect_uri"
        };
        log(&format!(
            "oauth register refused: reason={reason} {}",
            format_register_log(&input)
        ));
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
        log(&format!(
            "oauth register refused: reason=invalid_client_metadata {}",
            format_register_log(&input)
        ));
        return oauth_error(StatusCode::BAD_REQUEST, "invalid_client_metadata");
    }
    let fields = format_register_log(&input);
    let client = Client {
        id: Uuid::new_v4(),
        redirects: input.redirect_uris,
        auth: input.token_endpoint_auth_method,
    };
    log(&format!(
        "oauth register accepted: reason=ok client={} {fields}",
        client.id
    ));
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
    fn reason(&self) -> &'static str {
        match self {
            Self::InvalidClient => "invalid_client",
            Self::InvalidRedirect => "invalid_redirect_uri",
            Self::Redirect(error) => error,
        }
    }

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
    // The address must be one the client registered and one a code may go to: claude.ai's
    // callback or Gemini's production host. Checked before anything is sent to it.
    if !client.redirects.contains(&request.redirect_uri) || !code_redirect(&request.redirect_uri) {
        return Err(AuthorizationError::InvalidRedirect);
    }
    // The list at registration time isn't enough: a client that registered an address removed
    // since then gets no code, the same rule that ends its tokens. Before, such a client still
    // got a code for its other address, spent a passphrase attempt, and failed at /token.
    if !client_allowed(&client) {
        return Err(AuthorizationError::InvalidClient);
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

/// `platform=… host=… path=… app=…` for a log line. An accepted address comes from the
/// allow-lists; any other is described by its parsed host and path, escaped and cut. Never the
/// query, a code, a secret or a token.
fn redirect_fields(redirect: &str) -> String {
    let cut = |text: &str| -> String { text.chars().take(MAX_LOGGED_REDIRECT_CHARS).collect() };
    let (host, path) = Url::parse(redirect).map_or_else(
        |_| (String::new(), String::new()),
        |url| {
            (
                url.host_str().unwrap_or_default().to_owned(),
                url.path().to_owned(),
            )
        },
    );
    let (platform, app) = if CALLBACKS.contains(&redirect) {
        ("claude.ai", "claude.ai")
    } else if let Some((_, app)) = gemini_redirect(redirect) {
        ("gemini-web", app)
    } else {
        ("unknown", "-")
    };
    format!(
        "platform={platform} host={:?} path={:?} app={app}",
        cut(&host),
        cut(&path)
    )
}

/// The app labels of a client's addresses, for a refresh line: `claude.ai` or Gemini app IDs.
fn client_apps(client: &Client) -> String {
    let mut apps: Vec<&str> = Vec::new();
    for redirect in &client.redirects {
        let app = if CALLBACKS.contains(&redirect.as_str()) {
            "claude.ai"
        } else {
            gemini_redirect(redirect).map_or("-", |(_, app)| app)
        };
        if !apps.contains(&app) {
            apps.push(app);
        }
    }
    apps.join(",")
}

fn escape_html(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

/// The passphrase page for a validated code address. It names the app (claude.ai's connector,
/// or the Gemini custom app with its ID) and the full address it returns to, and asks for the
/// passphrase only from someone who started the connection themselves (review of 26b7b2a,
/// finding 1). Nothing else from the request appears on it.
fn passphrase_page(redirect: &str, status: StatusCode, notice: Option<&str>) -> Response {
    let (app, product) = match gemini_redirect(redirect) {
        Some((_, id)) => (
            format!("Gemini custom app <code>{}</code>", escape_html(id)),
            "Gemini",
        ),
        None => ("claude.ai's connector".to_owned(), "claude.ai"),
    };
    let notice = notice
        .map(|text| format!("<p role=\"alert\"><strong>{text}</strong></p>"))
        .unwrap_or_default();
    let address = escape_html(redirect);
    let mut response = no_store((
        status,
        Html(format!(
            "<!doctype html><html lang=\"en\"><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width\">\
             <title>Agents Relay</title><h1>Connect to Agents Relay</h1>{notice}\
             <p>{app} asks to read Vitals checklists, add, edit and remove their items and use agent mail. \
             What it writes counts on your Mac as your own word. \
             After you authorize, the browser returns to <code>{address}</code>.</p>\
             <p><strong>Type the passphrase only if you started this connection yourself, just now, in {product}.</strong> \
             If a link someone sent you opened this page, close it.</p>\
             <form method=\"post\"><label>Owner passphrase <input name=\"passphrase\" type=\"password\" autocomplete=\"current-password\" required></label>\
             <button type=\"submit\">Authorize</button></form></html>"
        )),
    ));
    let origin = Url::parse(redirect)
        .expect("validated redirect URI")
        .origin()
        .ascii_serialization();
    // Browsers apply form-action to every redirect that answers the form, so the
    // registered callback's origin must be allowed or the browser stays on this page.
    // Google's callback answers with a further redirect into its own app (seen 2026-12-04).
    let onward = if is_gemini_web_redirect(redirect) {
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

async fn authorize_page(
    State(state): State<OAuth>,
    Query(input): Query<Authorization>,
) -> Response {
    let fields = format!(
        "{} client={}",
        redirect_fields(&input.redirect_uri),
        state.auth.client_label(&input.client_id)
    );
    if let Err(error) = validate_authorization(&state.auth, &input) {
        log(&format!(
            "oauth authorize page refused: reason={} {fields}",
            error.reason()
        ));
        return error.respond(&state.auth, &input);
    }
    log(&format!("oauth authorize page: {fields}"));
    passphrase_page(&input.redirect_uri, StatusCode::OK, None)
}

async fn authorize(
    State(state): State<OAuth>,
    Query(input): Query<Authorization>,
    Form(approval): Form<Approval>,
) -> Response {
    let fields = format!(
        "{} client={}",
        redirect_fields(&input.redirect_uri),
        state.auth.client_label(&input.client_id)
    );
    let challenge = match validate_authorization(&state.auth, &input) {
        Ok(challenge) => challenge,
        Err(error) => {
            log(&format!(
                "oauth authorize refused: reason={} {fields}",
                error.reason()
            ));
            return error.respond(&state.auth, &input);
        }
    };
    // A spent budget gets its own page, so the owner doesn't take it for a wrong passphrase;
    // the passphrase isn't checked then (review of 26b7b2a, finding 3).
    if !state.broker.allow_login_attempt().await {
        log(&format!(
            "oauth authorize refused: reason=attempt_budget_spent {fields}"
        ));
        let mut response = passphrase_page(
            &input.redirect_uri,
            StatusCode::TOO_MANY_REQUESTS,
            Some(&format!(
                "Too many passphrase attempts: the relay takes {LOGIN_ATTEMPTS_PER_MINUTE} a minute from \
                 everyone together, and this one was not checked. Wait a minute, then try again."
            )),
        );
        response
            .headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from_static("60"));
        return response;
    }
    if !matches_secret(&state.auth.0.owner_passphrase, &approval.passphrase) {
        log(&format!(
            "oauth authorize refused: reason=wrong_passphrase {fields}"
        ));
        return redirect(&state.auth, &input, "error", "access_denied");
    }
    let ticket = Code {
        id: Uuid::new_v4(),
        client_id: input.client_id.clone(),
        redirect_uri: input.redirect_uri.clone(),
        challenge,
    };
    if !state.broker.issue_code(ticket.id).await {
        log(&format!(
            "oauth authorize refused: reason=code_capacity {fields}"
        ));
        return redirect(&state.auth, &input, "error", "temporarily_unavailable");
    }
    log(&format!("oauth authorize approved: {fields}"));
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

/// One line per token request: what was issued to which client, or why nothing was. Never the
/// code, the verifier, a secret or a token.
fn token_refused(
    status: StatusCode,
    error: &'static str,
    grant: &str,
    client: Option<&Client>,
) -> Response {
    log(&format!(
        "oauth token refused: reason={error} grant={grant} client={}",
        client.map_or_else(|| "-".to_owned(), |client| client.id.to_string())
    ));
    oauth_error(status, error)
}

async fn token(
    State(state): State<OAuth>,
    headers: HeaderMap,
    Form(input): Form<Exchange>,
) -> Response {
    let auth = state.auth;
    let grant = format!(
        "{:?}",
        input.grant_type.chars().take(32).collect::<String>()
    );
    let Some((id, client)) = authenticate_client(&auth, &headers, &input) else {
        return token_refused(StatusCode::UNAUTHORIZED, "invalid_client", &grant, None);
    };
    let refused = |error| token_refused(StatusCode::BAD_REQUEST, error, &grant, Some(&client));
    if !auth.valid_resource(input.resource.as_deref()) {
        return refused("invalid_target");
    }
    if !valid_scope(input.scope.as_deref()) {
        return refused("invalid_scope");
    }
    let (via, fields) = match input.grant_type.as_str() {
        "authorization_code" => {
            let Some(code) = input
                .code
                .as_deref()
                .and_then(|raw| auth.verify::<Code>("code", raw))
            else {
                return refused("invalid_grant");
            };
            if code.client_id != id
                || input.redirect_uri.as_deref() != Some(&code.redirect_uri)
                || !input
                    .code_verifier
                    .as_deref()
                    .is_some_and(|verifier| check_pkce(&code.challenge, verifier))
                || !state.broker.consume_code(code.id).await
            {
                return refused("invalid_grant");
            }
            (
                Platform::from_redirect_uri(&code.redirect_uri),
                redirect_fields(&code.redirect_uri),
            )
        }
        "refresh_token" => {
            let Some(refresh) = input
                .refresh_token
                .as_deref()
                .and_then(|raw| auth.verify::<Token>("refresh", raw))
            else {
                return refused("invalid_grant");
            };
            if !auth.valid_token(&refresh) || refresh.client_id != id {
                return refused("invalid_grant");
            }
            let via = refresh.via.unwrap_or_else(|| infer_client_via(&client));
            (
                via,
                format!("platform={} app={}", via.as_str(), client_apps(&client)),
            )
        }
        _ => return refused("unsupported_grant_type"),
    };
    // The stored sign-in record: which app signed in, when, as which client and platform.
    if !state
        .broker
        .record_sign_in(client.id, client_apps(&client), via)
        .await
    {
        log(&format!(
            "oauth sign-in record not stored: client={}",
            client.id
        ));
    }
    log(&format!(
        "oauth token issued: grant={grant} {fields} client={}",
        client.id
    ));
    auth.mint_tokens(&id, via)
}

/// The client a token request comes from, checked: its signed ID, its addresses (all still
/// accepted) and its secret or the lack of one.
fn authenticate_client(
    auth: &Auth,
    headers: &HeaderMap,
    input: &Exchange,
) -> Option<(String, Client)> {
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
    if !client_allowed(&client) {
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
    Some((id, client))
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

/// Writes one OAuth log line. Values from a client are Debug-escaped where they are formatted;
/// here anything that is not printable ASCII becomes `?` and the line is cut to
/// `MAX_LOG_LINE_BYTES`, so a request can neither start a new line, hide text from a terminal,
/// nor make a line larger than 4 KiB (a 24 KB body made a 59 KB line before, 2026-12-08).
pub(crate) fn log(line: &str) {
    eprintln!("{}", log_line(line));
}

fn log_line(line: &str) -> String {
    const CUT: &str = " [cut]";
    let mut line: String = line
        .chars()
        .map(|c| {
            if c == ' ' || c.is_ascii_graphic() {
                c
            } else {
                '?'
            }
        })
        .collect();
    if line.len() > MAX_LOG_LINE_BYTES {
        line.truncate(MAX_LOG_LINE_BYTES - CUT.len());
        line.push_str(CUT);
    }
    line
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
        // Its other address gets no code either: the client no longer counts, so a code would
        // only spend a passphrase attempt and fail at /token (review of 26b7b2a, finding 2).
        assert!(matches!(
            validate_authorization(&auth, &request(kept.clone())),
            Err(AuthorizationError::InvalidClient)
        ));
        let claude_only = auth.sign(
            "client",
            &Client {
                id: Uuid::new_v4(),
                redirects: vec![kept.clone()],
                auth: ClientAuth::None,
            },
        );
        let request = Authorization {
            client_id: claude_only,
            ..request(kept)
        };
        assert!(validate_authorization(&auth, &request).is_ok());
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
        assert!(!accepted_redirect(&agy));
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
        let claude_uuid = Uuid::new_v4();
        let claude_client = auth.sign(
            "client",
            &Client {
                id: claude_uuid,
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
        let expected_claude = VerifiedAccess {
            via: Platform::ClaudeAi,
            client: ClientTag {
                id: Some(claude_uuid),
                apps: "claude.ai".into(),
            },
        };
        assert_eq!(
            auth.verify_access(&bearer(token("access", &claude_client, Some("claude.ai")))),
            Some(expected_claude.clone())
        );
        assert_eq!(
            auth.verify_access(&bearer(token("access", &claude_client, None))),
            Some(expected_claude)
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
        let single_uuid = Uuid::new_v4();
        let single_id = auth.sign(
            "client",
            &Client {
                id: single_uuid,
                redirects: vec![GEMINI_2026_12_04.to_owned()],
                auth: ClientAuth::None,
            },
        );
        let multi_uuid = Uuid::new_v4();
        let multi_id = auth.sign(
            "client",
            &Client {
                id: multi_uuid,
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
                via: Platform::GeminiWeb,
                client: ClientTag {
                    id: Some(single_uuid),
                    apps: GEMINI_APP_IDS[0].into(),
                },
            })
        );
        let multi_tag = ClientTag {
            id: Some(multi_uuid),
            apps: format!("claude.ai,{}", GEMINI_APP_IDS[0]),
        };
        assert_eq!(
            auth.verify_access(&make_headers(multi_id.clone(), None)),
            Some(VerifiedAccess {
                via: Platform::Unknown,
                client: multi_tag.clone(),
            })
        );
        assert_eq!(
            auth.verify_access(&make_headers(multi_id, Some(Platform::ClaudeAi))),
            Some(VerifiedAccess {
                via: Platform::ClaudeAi,
                client: multi_tag,
            })
        );
    }

    const STRANGER: &str = "user_bound_custom-mcp-0123456789abcdef01234567";

    fn six_addresses(app: &str) -> Vec<String> {
        GEMINI_REDIRECT_HOSTS
            .iter()
            .flat_map(|host| ["r", "a"].map(|path| format!("https://{host}/{path}/{app}")))
            .collect()
    }

    fn test_auth() -> Auth {
        Auth::new(
            "https://agents.example",
            "owner-passphrase",
            "link-token-value",
            "0123456789abcdef0123456789abcdef",
        )
        .unwrap()
    }

    #[test]
    fn only_the_allow_listed_gemini_app_is_accepted_and_codes_go_to_production() {
        // The six addresses Gemini registered on 2026-12-08 count as gemini-web; codes go only to
        // the two on the production host.
        for uri in six_addresses(GEMINI_APP_IDS[0]) {
            assert!(accepted_redirect(&uri), "expected accepted: {uri}");
            assert_eq!(
                Platform::from_redirect_uri(&uri),
                Platform::GeminiWeb,
                "{uri}"
            );
            let production = uri.starts_with(&format!("https://{GEMINI_CODE_HOST}/"));
            assert_eq!(code_redirect(&uri), production, "{uri}");
        }
        assert!(code_redirect(CALLBACKS[0]));
        // Any other app, from any account, in any spelling, is refused and unknown.
        let foreign = [
            six_addresses(STRANGER),
            six_addresses("user_bound_custom-mcp-a"),
            six_addresses("user_bound_custom-mcp-E09B03435093E9B77F05E4CB"),
            six_addresses("USER_BOUND_CUSTOM-MCP-e09b03435093e9b77f05e4cb"),
            six_addresses("user_bound_custom-mcp-e09b03435093e9b77f05e4cb0"),
            six_addresses("user_bound_custom-mcp-e09b03435093e9b77f05e4c"),
        ]
        .concat();
        for bad in foreign.iter().map(String::as_str).chain([
            "https://oauth-redirect.googleusercontent.com.example/r/user_bound_custom-mcp-e09b03435093e9b77f05e4cb",
            "https://sub.oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-e09b03435093e9b77f05e4cb",
            "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-e09b03435093e9b77f05e4cb/extra",
            "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-e09b03435093e9b77f05e4cb?x=1",
            "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-e09b03435093e9b77f05e4cb#frag",
            "https://oauth-redirect.googleusercontent.com/x/user_bound_custom-mcp-e09b03435093e9b77f05e4cb",
            "http://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-e09b03435093e9b77f05e4cb",
            "https://oauth-redirect.googleusercontent.com:8443/r/user_bound_custom-mcp-e09b03435093e9b77f05e4cb",
            "https://oauth-redirect.googleusercontent.com/r/",
        ]) {
            assert!(!accepted_redirect(bad), "expected refused: {bad}");
            assert!(!code_redirect(bad), "expected no code: {bad}");
            assert_eq!(Platform::from_redirect_uri(bad), Platform::Unknown, "{bad}");
        }
    }

    /// A client registered while its app ID was on the list (signed here directly) is ended by
    /// the removal: access and refresh tokens, a pending code at /token, and /authorize.
    #[test]
    fn removing_an_app_id_ends_its_tokens_codes_and_sign_ins() {
        let auth = test_auth();
        let removed = format!("https://{GEMINI_CODE_HOST}/r/{STRANGER}");
        let client_id = auth.sign(
            "client",
            &Client {
                id: Uuid::new_v4(),
                redirects: vec![removed.clone()],
                auth: ClientAuth::ClientSecretPost,
            },
        );
        let token = |purpose: &str| {
            auth.sign(
                purpose,
                &Token {
                    iss: "https://agents.example".into(),
                    aud: "https://agents.example/mcp".into(),
                    exp: Utc::now().timestamp() + 600,
                    client_id: client_id.clone(),
                    nonce: Uuid::new_v4(),
                    via: Some(Platform::GeminiWeb),
                },
            )
        };
        let mut headers = HeaderMap::new();
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {}", token("access"))).unwrap(),
        );
        assert_eq!(auth.verify_access(&headers), None);
        let refresh = auth.verify::<Token>("refresh", &token("refresh")).unwrap();
        assert!(!auth.valid_token(&refresh));
        let exchange = Exchange {
            grant_type: "authorization_code".into(),
            client_id: Some(client_id.clone()),
            client_secret: Some(auth.client_secret(&client_id)),
            code: None,
            code_verifier: None,
            redirect_uri: Some(removed.clone()),
            refresh_token: None,
            resource: None,
            scope: None,
        };
        assert!(authenticate_client(&auth, &HeaderMap::new(), &exchange).is_none());
        let request = Authorization {
            client_id: client_id.clone(),
            redirect_uri: removed,
            response_type: Some("code".into()),
            state: None,
            scope: None,
            resource: None,
            code_challenge: Some(URL_SAFE_NO_PAD.encode(Sha256::digest("v".repeat(43)))),
            code_challenge_method: Some("S256".into()),
        };
        assert!(matches!(
            validate_authorization(&auth, &request),
            Err(AuthorizationError::InvalidRedirect)
        ));
    }

    /// No spelling of an address normalizes into an accepted one: the relay compares the canonical
    /// string, so every variant below is refused (review of 26b7b2a, question 1).
    #[test]
    fn address_variants_never_normalize_into_an_accepted_address() {
        let id = GEMINI_APP_IDS[0];
        let good = format!("https://{GEMINI_CODE_HOST}/r/{id}");
        let variants = [
            format!("HTTPS://oauth-redirect.googleusercontent.com/r/{id}"),
            format!("https://OAUTH-REDIRECT.googleusercontent.com/r/{id}"),
            format!("https://oauth-redirect.googleusercontent.com./r/{id}"),
            format!("https://oauth-redirect.googleusercontent.com:443/r/{id}"),
            format!("https://oauth-redirect.googleusercontent.com//r/{id}"),
            format!("https://oauth-redirect.googleusercontent.com/./r/{id}"),
            format!("https://oauth-redirect.googleusercontent.com/x/../r/{id}"),
            format!("https://oauth-redirect.googleusercontent.com/%72/{id}"),
            format!("https://oauth-redirect.googleusercontent.com/r%2F{id}"),
            format!("https://oauth-redirect.googleusercontent.com\\r\\{id}"),
            format!("https:oauth-redirect.googleusercontent.com/r/{id}"),
            format!("https://oauth-redi\trect.googleusercontent.com/r/{id}"),
            format!("https://oauth-redirect.googleusercontent.com/r/{id}\n"),
            format!(" https://oauth-redirect.googleusercontent.com/r/{id}"),
            format!("https://oauth-redirect.googleusercontent.com/r/{id}?"),
            format!("https://oauth-redirect.googleusercontent.com/r/{id}#"),
            format!("https://claude.ai@oauth-redirect.googleusercontent.com/r/{id}"),
            format!("https://oauth%2Dredirect.googleusercontent.com/r/{id}"),
            format!("https://\u{ff4f}auth-redirect.googleusercontent.com/r/{id}"),
            format!("https://oauth-redi\u{ad}rect.googleusercontent.com/r/{id}"),
            format!("https://\u{43e}auth-redirect.googleusercontent.com/r/{id}"),
            format!("https://oauth-redirect.googleusercontent.com/r/{id}/"),
            format!("https://oauth-redirect.googleusercontent.com/r/{id}%2F.."),
            format!("https://oauth-redirect.googleusercontent.com/R/{id}"),
            "https://CLAUDE.ai/api/mcp/auth_callback".to_owned(),
            "https://claude.ai:443/api/mcp/auth_callback".to_owned(),
            "https://claude.ai./api/mcp/auth_callback".to_owned(),
            "https://claude.ai/api/mcp/./auth_callback".to_owned(),
            "https://claude.ai/api/mcp/auth%5Fcallback".to_owned(),
        ];
        assert!(accepted_redirect(&good));
        for variant in &variants {
            assert!(!accepted_redirect(variant), "expected refused: {variant:?}");
            assert_eq!(Platform::from_redirect_uri(variant), Platform::Unknown);
        }
    }

    /// Random edits of accepted addresses, compared with the exact rule (no normalization).
    #[test]
    fn mutated_addresses_match_the_exact_rule() {
        let exact: Vec<String> = six_addresses(GEMINI_APP_IDS[0])
            .into_iter()
            .chain([CALLBACKS[0].to_owned()])
            .collect();
        let tokens = [
            "/", "\\", ".", "%2e", "%2F", "%", "?", "#", "@", ":", ":443", "//", "\t", "\n", " ",
            "\u{ad}", "\u{200b}", "\u{3002}", "\u{ff0f}", "A", "a", "E", "e", "_", "-", ";", "[",
            "\u{130}", "\u{212a}", "xn--", "R",
        ];
        let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
        let mut next = |bound: usize| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            usize::try_from(state % bound as u64).expect("bound fits usize")
        };
        for _ in 0..50_000 {
            let seed = &exact[next(exact.len())];
            let mut chars: Vec<String> = seed.chars().map(String::from).collect();
            for _ in 0..=next(3) {
                let at = next(chars.len() + 1);
                match next(3) {
                    0 => chars.insert(at, tokens[next(tokens.len())].to_owned()),
                    1 if at < chars.len() => {
                        chars.remove(at);
                    }
                    _ if at < chars.len() => chars[at] = tokens[next(tokens.len())].to_owned(),
                    _ => {}
                }
            }
            let mutant = chars.concat();
            assert_eq!(
                accepted_redirect(&mutant),
                exact.contains(&mutant),
                "{mutant:?}"
            );
        }
    }

    #[test]
    fn register_log_lines_omit_client_name_and_stay_ascii_within_4_kib() {
        // Registration log line omits client_name, caps to 8 URIs and truncates each URI to 200 chars.
        let long_uri = format!("https://{GEMINI_CODE_HOST}/r/{}", "x".repeat(250));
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

        // The largest line a body under the 32 KiB limit could make: 59,486 bytes before the cap
        // (characters that are 4 bytes in JSON and 10 once Debug-escaped). Now ASCII and 4 KiB.
        let wide = "\u{10fffd}".repeat(200);
        let mut body = serde_json::Map::new();
        for i in 0..24 {
            body.insert(format!("{i:02}{}", "\u{10fffd}".repeat(46)), json!(1));
        }
        for key in ["redirect_uris", "grant_types", "response_types"] {
            body.insert(key.into(), json!(vec![wide.clone(); 8]));
        }
        body.insert("token_endpoint_auth_method".into(), json!(7));
        let body = Value::Object(body);
        assert!(serde_json::to_vec(&body).unwrap().len() <= 32 * 1024);
        let raw = format!(
            "oauth register refused: reason=invalid_fields {}",
            format_unparsed_register_log(&body)
        );
        assert!(raw.len() > 50_000, "{}", raw.len());
        let line = log_line(&raw);
        assert_eq!(line.len(), MAX_LOG_LINE_BYTES);
        assert!(line.ends_with(" [cut]"));
        // A raw line feed, escape or bidi override never reaches the log.
        let line = log_line("a\nb\u{1b}[31m\u{202e}c\u{e9}");
        assert_eq!(line, "a?b?[31m?c?");
    }

    #[test]
    fn passphrase_page_names_the_app_and_its_full_address() {
        let gemini = format!("https://{GEMINI_CODE_HOST}/r/{}", GEMINI_APP_IDS[0]);
        let response = passphrase_page(&gemini, StatusCode::OK, None);
        let csp = response.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap()
            .to_owned();
        assert!(csp.contains(&format!(
            "form-action 'self' https://{GEMINI_CODE_HOST} https://gemini.google.com https://accounts.google.com;"
        )));
        let claude = passphrase_page(CALLBACKS[0], StatusCode::OK, None);
        let csp = claude.headers()[header::CONTENT_SECURITY_POLICY]
            .to_str()
            .unwrap();
        assert!(
            csp.contains("form-action 'self' https://claude.ai;"),
            "{csp}"
        );
        assert_eq!(
            escape_html("<a href=\"x\">'&'</a>"),
            "&lt;a href=&quot;x&quot;&gt;&#39;&amp;&#39;&lt;/a&gt;"
        );
    }
}
