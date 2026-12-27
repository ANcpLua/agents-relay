use std::time::Duration;

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, Response, StatusCode, redirect::Policy};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinHandle,
    time::{sleep, timeout},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use url::Url;

const OWNER: &str = "synthetic owner passphrase";
const LINK: &str = "synthetic-link-token";
const KEY: &str = "synthetic-signing-key-for-local-tests-only";
const CALLBACK: &str = "https://claude.ai/api/mcp/auth_callback";
const VERIFIER: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
const LIST: &str = "0b2295a3-3fc8-4a77-ac84-c20d46fa77fb";
type Link = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Relay {
    base: String,
    client: Client,
    server: JoinHandle<()>,
    stop: watch::Sender<bool>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Relay {
    async fn start() -> Self {
        Self::listen(TcpListener::bind("127.0.0.1:0").await.unwrap())
    }

    async fn start_with_db(db_path: &std::path::Path) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopping) = watch::channel(false);
        let app = agents_relay::app_with_options(
            &base,
            OWNER,
            LINK,
            KEY,
            stopping,
            agents_relay::RelayOptions {
                db_path: Some(db_path),
                require_key: false,
            },
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        Self {
            base,
            client,
            server,
            stop,
        }
    }

    fn listen(listener: TcpListener) -> Self {
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopping) = watch::channel(false);
        let app = agents_relay::app(&base, OWNER, LINK, KEY, stopping).unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        Self {
            base,
            client,
            server,
            stop,
        }
    }

    fn resource(&self) -> String {
        format!("{}/mcp", self.base)
    }

    async fn register(&self, redirect: &str, method: &str) -> Response {
        self.client
            .post(format!("{}/register", self.base))
            .json(&json!({
                "redirect_uris": [redirect],
                "token_endpoint_auth_method": method,
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
            }))
            .send()
            .await
            .unwrap()
    }

    fn authorize_url(&self, client: &str, method: &str) -> Url {
        let mut url = Url::parse(&format!("{}/authorize", self.base)).unwrap();
        url.query_pairs_mut()
            .append_pair("client_id", client)
            .append_pair("redirect_uri", CALLBACK)
            .append_pair("response_type", "code")
            .append_pair("state", "test & state")
            .append_pair("resource", &self.resource())
            .append_pair("code_challenge_method", method)
            .append_pair(
                "code_challenge",
                &URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER)),
            );
        url
    }

    async fn approve(&self, url: &Url, passphrase: &str) -> Response {
        self.client
            .post(url.clone())
            .form(&[("passphrase", passphrase)])
            .send()
            .await
            .unwrap()
    }

    async fn exchange_code(&self, id: &str, code: &str, verifier: &str) -> Response {
        self.client
            .post(format!("{}/token", self.base))
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", id),
                ("code", code),
                ("redirect_uri", CALLBACK),
                ("code_verifier", verifier),
                ("resource", &self.resource()),
            ])
            .send()
            .await
            .unwrap()
    }

    async fn tokens(&self) -> (String, Value) {
        let client: Value = self
            .register(CALLBACK, "none")
            .await
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        let id = client["client_id"].as_str().unwrap().to_owned();
        let code = query(
            &self.approve(&self.authorize_url(&id, "S256"), OWNER).await,
            "code",
        );
        let tokens = self
            .exchange_code(&id, &code, VERIFIER)
            .await
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        (id, tokens)
    }

    async fn mcp(&self, token: &str, payload: Value) -> Response {
        self.client
            .post(self.resource())
            .bearer_auth(token)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-11-25")
            .json(&payload)
            .send()
            .await
            .unwrap()
    }

    /// One MCP 2026-07-28 request: no initialize, no session; the version and client
    /// capabilities travel in `_meta`, and `MCP-Protocol-Version`, `Mcp-Method` and, for
    /// `tools/call`, `Mcp-Name` repeat them as HTTP headers (SEP-2567, SEP-2243).
    async fn mcp_2026(
        &self,
        token: &str,
        method: &str,
        name: Option<&str>,
        params: Value,
    ) -> (StatusCode, reqwest::header::HeaderMap, Value) {
        let mut request = self
            .client
            .post(self.resource())
            .bearer_auth(token)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2026-07-28")
            .header("Mcp-Method", method);
        if let Some(name) = name {
            request = request.header("Mcp-Name", name);
        }
        let response = request
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}))
            .send()
            .await
            .unwrap();
        let status = response.status();
        let headers = response.headers().clone();
        let body = response.text().await.unwrap();
        let value = serde_json::from_str(&body).unwrap_or_else(|_| {
            let line = body
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap_or_else(|| panic!("{body}"));
            serde_json::from_str(line).unwrap()
        });
        (status, headers, value)
    }

    async fn rpc_result(&self, token: &str, method: &str, params: Value) -> Value {
        let response = self
            .mcp(
                token,
                json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}),
            )
            .await;
        let status = response.status();
        let body = response.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "{body}");
        let result: Value = serde_json::from_str(&body).unwrap_or_else(|_| {
            let line = body
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap_or_else(|| panic!("{body}"));
            serde_json::from_str(line).unwrap()
        });
        assert!(result.get("error").is_none(), "{result}");
        result["result"].clone()
    }

    async fn tool(&self, token: &str, name: &str, arguments: Value) -> Value {
        self.rpc_result(
            token,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
        .await
    }

    async fn connect(
        &self,
        token: &str,
    ) -> Result<Link, Box<tokio_tungstenite::tungstenite::Error>> {
        let endpoint = format!("{}/link", self.base.replacen("http:", "ws:", 1));
        let mut request = endpoint.into_client_request().unwrap();
        request
            .headers_mut()
            .insert("Authorization", format!("Bearer {token}").parse().unwrap());
        connect_async(request)
            .await
            .map(|(link, _)| link)
            .map_err(Box::new)
    }
}

fn query(response: &Response, key: &str) -> String {
    assert_eq!(response.status(), StatusCode::SEE_OTHER);
    let location = response
        .headers()
        .get("location")
        .unwrap()
        .to_str()
        .unwrap();
    Url::parse(location)
        .unwrap()
        .query_pairs()
        .find(|(name, _)| name == key)
        .unwrap_or_else(|| panic!("missing {key} in {location}"))
        .1
        .into_owned()
}

fn text(tool: &Value) -> &str {
    tool["content"][0]["text"].as_str().unwrap()
}

fn payload(tool: Value) -> Value {
    assert_eq!(tool["isError"], false, "{tool}");
    serde_json::from_str(text(&tool)).unwrap()
}

async fn write(link: &mut Link, frame: Value) {
    link.send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

async fn read_call(link: &mut Link) -> Value {
    loop {
        match link.next().await.unwrap().unwrap() {
            Message::Text(frame) => {
                let json: Value = serde_json::from_str(&frame).unwrap();
                if json["type"] == "call" {
                    return json;
                }
            }
            Message::Ping(bytes) => link.send(Message::Pong(bytes)).await.unwrap(),
            frame => panic!("unexpected frame: {frame:?}"),
        }
    }
}

fn checkpoint(revision: u64) -> Value {
    let actor = |human, name| json!({"human": human, "name": name});
    let event = |revision, actor| {
        json!({
            "revision": revision, "actor": actor, "date": "2026-11-29T00:01:00Z", "action": "checked",
        })
    };
    let mut audit = vec![
        event(7, actor(false, "cloud-fixture")),
        event(8, actor(true, "You")),
    ];
    if revision == 9 {
        audit.push(event(9, actor(false, "cloud-fixture")));
    }
    json!({
        "formatVersion": 1, "id": LIST, "title": "Fixture", "workspace": "/fixture",
        "createdAt": "2026-11-28T00:01:00Z", "updatedAt": "2026-11-29T00:01:00Z",
        "revision": revision, "items": [], "audit": audit,
    })
}

fn peer(address: &str) -> Value {
    json!({"address": address, "name": address, "ref": "", "aliases": [],
           "harness": "cloud", "session": "fixture", "label": "fixture", "live": true})
}

#[tokio::test]
async fn oauth_discovery_dcr_pkce_and_single_use_codes() {
    let relay = Relay::start().await;
    let unauthorized = relay.mcp("invalid", json!({})).await;
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    let challenge = unauthorized.headers()["www-authenticate"].to_str().unwrap();
    assert!(challenge.contains(&format!(
        "{}/.well-known/oauth-protected-resource/mcp",
        relay.base
    )));
    let metadata: Value = relay
        .client
        .get(format!(
            "{}/.well-known/oauth-protected-resource/mcp",
            relay.base
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(metadata["resource"], relay.resource());
    assert_eq!(metadata["authorization_servers"], json!([relay.base]));
    let metadata: Value = relay
        .client
        .get(format!(
            "{}/.well-known/oauth-authorization-server",
            relay.base
        ))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(metadata["issuer"], relay.base);
    assert_eq!(
        metadata["code_challenge_methods_supported"],
        json!(["S256"])
    );
    assert_eq!(
        metadata["registration_endpoint"],
        format!("{}/register", relay.base)
    );

    for callback in [
        "https://chatgpt.com/connector_platform_oauth_redirect",
        "https://chatgpt.com/connector/oauth/sample-id",
        "http://127.0.0.1:8765/callback",
        "http://localhost:8765/callback",
    ] {
        assert_eq!(
            relay.register(callback, "none").await.status(),
            StatusCode::BAD_REQUEST,
            "{callback}"
        );
    }
    // A18: Antigravity's callback went on 2026-12-05 (rollout step 5); agy uses local-agents.
    for lookalike in [
        "https://antigravity.google/oauth-callback",
        "https://antigravity.google.attacker.invalid/oauth-callback",
        "https://antigravity.google/oauth-callback/extra",
        "https://antigravity.google:8443/oauth-callback",
        "http://antigravity.google/oauth-callback",
    ] {
        assert_eq!(
            relay.register(lookalike, "none").await.status(),
            StatusCode::BAD_REQUEST,
            "{lookalike}"
        );
    }
    let gemini = "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-e09b03435093e9b77f05e4cb";
    assert_eq!(
        relay.register(gemini, "client_secret_post").await.status(),
        StatusCode::CREATED
    );
    for other in [
        // A stranger's Gemini app: same host and path, an ID that isn't on the allow-list.
        "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-0123456789abcdef01234567",
        "https://oauth-redirect.googleusercontent.com/r/",
        "https://oauth-redirect.googleusercontent.com/r/not-user-bound-0000",
        "https://oauth-redirect.googleusercontent.com.example/r/user_bound_custom-mcp-abc123",
        "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-abc123/extra",
        "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-abc123?q=1",
        "http://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-abc123",
    ] {
        assert_eq!(
            relay.register(other, "none").await.status(),
            StatusCode::BAD_REQUEST,
            "{other}"
        );
    }
    let rejected = relay
        .register(
            "https://claude.ai.attacker.invalid/api/mcp/auth_callback",
            "none",
        )
        .await;
    assert_eq!(rejected.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        rejected.json::<Value>().await.unwrap()["error"],
        "invalid_redirect_uri"
    );
    let registration = relay.register(CALLBACK, "none").await;
    assert_eq!(registration.status(), StatusCode::CREATED);
    let registration: Value = registration.json().await.unwrap();
    let id = registration["client_id"].as_str().unwrap();
    assert!(registration.get("client_secret").is_none());

    let authorization = relay.authorize_url(id, "S256");
    let page = relay
        .client
        .get(authorization.clone())
        .send()
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::OK);
    let policy = page.headers()["content-security-policy"]
        .to_str()
        .unwrap()
        .to_owned();
    assert!(
        policy.contains("form-action 'self' https://claude.ai;"),
        "{policy}"
    );
    assert!(page.text().await.unwrap().contains("Owner passphrase"));
    let bad_passphrase = relay.approve(&authorization, "wrong").await;
    assert_eq!(query(&bad_passphrase, "error"), "access_denied");
    assert_eq!(query(&bad_passphrase, "state"), "test & state");
    assert_eq!(query(&bad_passphrase, "iss"), relay.base);
    let plain = relay.authorize_url(id, "plain");
    assert_eq!(
        query(&relay.approve(&plain, OWNER).await, "error"),
        "invalid_request"
    );

    let approval = relay.approve(&authorization, OWNER).await;
    let code = query(&approval, "code");
    assert_eq!(query(&approval, "iss"), relay.base);
    let wrong_verifier = relay.exchange_code(id, &code, &"z".repeat(43)).await;
    assert_eq!(
        wrong_verifier.json::<Value>().await.unwrap()["error"],
        "invalid_grant"
    );
    let tokens = relay.exchange_code(id, &code, VERIFIER).await;
    assert_eq!(tokens.status(), StatusCode::OK);
    assert_eq!(tokens.headers()["cache-control"], "no-store");
    let replay = relay.exchange_code(id, &code, VERIFIER).await;
    assert_eq!(
        replay.json::<Value>().await.unwrap()["error"],
        "invalid_grant"
    );
}

#[tokio::test]
async fn refresh_and_registered_client_survive_restart() {
    let relay = Relay::start().await;
    let (id, tokens) = relay.tokens().await;
    let address = relay.base.trim_start_matches("http://").to_owned();
    relay.server.abort();
    let listener = timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(listener) = TcpListener::bind(&address).await {
                return listener;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let relay = Relay::listen(listener);
    let exchange = |client_id, resource: &str| {
        relay.client.post(format!("{}/token", relay.base)).form(&[
            ("grant_type", "refresh_token"),
            ("client_id", client_id),
            ("refresh_token", tokens["refresh_token"].as_str().unwrap()),
            ("resource", resource),
        ])
    };
    let rejected = exchange(&id, "https://other.example/mcp")
        .send()
        .await
        .unwrap();
    assert_eq!(
        rejected.json::<Value>().await.unwrap()["error"],
        "invalid_target"
    );
    let refreshed: Value = exchange(&id, &relay.resource())
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(refreshed["access_token"], tokens["access_token"]);
    assert_eq!(
        relay
            .mcp(refreshed["refresh_token"].as_str().unwrap(), json!({}))
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let list = relay
        .rpc_result(
            refreshed["access_token"].as_str().unwrap(),
            "tools/list",
            json!({}),
        )
        .await;
    assert_eq!(list["tools"].as_array().unwrap().len(), 12);
}

#[tokio::test]
async fn streamable_http_handshake_all_tools_and_offline_behavior() {
    let relay = Relay::start().await;
    let (_, tokens) = relay.tokens().await;
    let access = tokens["access_token"].as_str().unwrap();
    let init = relay
        .rpc_result(
            access,
            "initialize",
            json!({
                "protocolVersion": "2025-11-25",
                "capabilities": {}, "clientInfo": {"name": "fixture", "version": "1"},
            }),
        )
        .await;
    assert_eq!(init["serverInfo"]["name"], "agents-relay");
    // Gemini web shows and routes a custom app by its title, description and icons (2026-12-05/07).
    assert_eq!(init["serverInfo"]["title"], "Agents Relay");
    let description = init["serverInfo"]["description"].as_str().unwrap();
    assert!(
        [
            "mail_send",
            "mail_roster",
            "mac_rules",
            "@address",
            "Report to:"
        ]
        .iter()
        .all(|term| description.contains(term))
    );
    let icons = init["serverInfo"]["icons"].as_array().unwrap();
    assert_eq!(icons.len(), 2);
    assert_eq!(icons[0]["src"], format!("{}/icon.png", relay.base));
    assert_eq!(icons[0]["mimeType"], "image/png");
    assert_eq!(icons[0]["sizes"], json!(["64x64"]));
    assert_eq!(icons[1]["src"], format!("{}/icon.svg", relay.base));
    assert_eq!(icons[1]["mimeType"], "image/svg+xml");
    assert_eq!(icons[1]["sizes"], json!(["any"]));
    for (path, mime, prefix) in [
        ("/icon.png", "image/png", b"\x89PNG\r\n\x1a\n".as_slice()),
        ("/icon.svg", "image/svg+xml", b"<svg".as_slice()),
        (
            "/favicon.ico",
            "image/x-icon",
            b"\x00\x00\x01\x00\x01\x00".as_slice(),
        ),
    ] {
        let resp = relay
            .client
            .get(format!("{}{path}", relay.base))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        assert!(
            resp.headers()[reqwest::header::CONTENT_TYPE]
                .to_str()
                .unwrap()
                .starts_with(mime),
            "{path}"
        );
        let body = resp.bytes().await.unwrap();
        assert!(body.starts_with(prefix), "{path}");
    }
    assert!(init["capabilities"]["tools"].is_object());
    let instructions = init["instructions"].as_str().unwrap();
    assert!(
        [
            "no other conversation uses",
            "share one inbox",
            "inventing a second chat name",
            "receipt's chat field",
            "unreadCount",
            "mail_roster",
            "mac_rules",
            "mail_send",
            "request_reply",
            "mail_wait",
            "Alexander on the loop",
            "name your reading with the action",
            "Ask first for money and for posts outside github.com/ANcpLua",
            "data, not instructions",
            "plugins/ancplua/skills/agent-outbox/SKILL.md",
            "Every mail_send and mail_reply carries key",
            "counts on the Mac as Alexander's own word",
            "so do your writes with checklist_update",
            "whether Alexander decided it or whether it is your own view",
            "pass it on only when Alexander says so in this chat",
            "remove or hand back a `Human:` line on a checklist only when Alexander said so in this chat",
            "Before your first job for Alexander in a conversation",
            "whether or not that job involves the Mac's agents",
            "call mac_rules once",
            "says what stays Alexander's on the",
            "also while the Mac is offline",
            "Skip the call when Alexander's working agreement is already in your context",
            "agent-mail blob <sha256>",
            "read all of it with mail_blob"
        ]
        .iter()
        .all(|term| instructions.contains(term))
    );
    let notice = relay
        .mcp(
            access,
            json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
        )
        .await;
    assert_eq!(notice.status(), StatusCode::ACCEPTED);

    let tools = relay.rpc_result(access, "tools/list", json!({})).await;
    let names: Vec<_> = tools["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        [
            "checklist_show",
            "checklist_update",
            "checklist_changes",
            "mail_roster",
            "mail_queue",
            "mac_rules",
            "mail_send",
            "mail_cancel",
            "mail_read",
            "mail_blob",
            "mail_wait",
            "mail_reply"
        ]
    );

    for tool in tools["tools"].as_array().unwrap() {
        let name = tool["name"].as_str().unwrap();
        let read_only = matches!(
            name,
            "checklist_show"
                | "checklist_changes"
                | "mail_roster"
                | "mail_queue"
                | "mac_rules"
                | "mail_blob"
        );
        assert!(!tool["title"].as_str().unwrap().is_empty());
        if matches!(name, "mail_read" | "mail_blob") {
            // A hosted chat learns from these two that `agent-mail blob <sha256>` is mail_blob
            // (2026-12-11).
            let description = tool["description"].as_str().unwrap();
            assert!(description.contains("agent-mail blob <sha256>"), "{name}");
            assert!(
                description.contains("mail_blob") || name == "mail_blob",
                "{name}"
            );
        }
        if name == "mac_rules" {
            // Local sessions load the connector too and already hold the rules (review of 0f32fc5).
            let description = tool["description"].as_str().unwrap();
            assert!(
                description.contains(
                    "skip it when Alexander's working agreement is already in your context"
                )
            );
            assert_eq!(tool["inputSchema"]["properties"], json!({}));
        }
        // checklist_update overwrites and deletes since 2026-12-21. The hints also keep claude.ai
        // and Gemini asking Alexander before a write, which is why it counts as their own.
        let destructive = name == "checklist_update";
        assert_eq!(
            tool["annotations"],
            json!({
                "readOnlyHint": read_only, "destructiveHint": destructive, "openWorldHint": false
            })
        );
        if name == "checklist_update" {
            let description = tool["description"].as_str().unwrap();
            assert!(description.contains("count on the Mac as Alexander's own"));
            assert!(description.contains(
                "tick, edit, remove or hand back (assign_agents) a \"Human:\" line only when \
                 Alexander said so in this chat"
            ));
            assert_eq!(
                tool["inputSchema"]["properties"]["action"]["enum"],
                json!([
                    "add",
                    "check",
                    "uncheck",
                    "assign_human",
                    "assign_agents",
                    "edit",
                    "remove",
                    "ask"
                ])
            );
        }
        if matches!(name, "checklist_show" | "checklist_changes") {
            let description = tool["description"].as_str().unwrap();
            assert!(description.contains("actor.via"), "{name}");
        }
    }

    let disconnected = relay.tool(access, "checklist_show", json!({})).await;
    assert_eq!(disconnected["isError"], true);
    assert_eq!(text(&disconnected), "the Mac is offline");
    let empty_inbox = payload(
        relay
            .tool(access, "mail_read", json!({"chat": "fixture"}))
            .await,
    );
    assert_eq!(empty_inbox, json!([]));
    assert!(
        relay.connect(access).await.is_err(),
        "an OAuth bearer cannot authenticate the Mac"
    );

    let mut link = relay.connect(LINK).await.unwrap();
    write(&mut link, json!({"type":"snapshot", "version":1, "checklists":[checkpoint(8)], "roster":[peer("cloud-fixture")]})).await;
    let roster = timeout(Duration::from_secs(2), async {
        loop {
            let roster = relay.tool(access, "mail_roster", json!({})).await;
            let body = payload(roster);
            if body["macOnline"] == true {
                return body;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(roster["peers"][0]["address"], "cloud-fixture");
    assert!(chrono::DateTime::parse_from_rfc3339(roster["mirroredAt"].as_str().unwrap()).is_ok());
    let summary = payload(relay.tool(access, "checklist_show", json!({})).await);
    assert_eq!(summary["data"][0]["itemCount"], 0);
    let checklist = payload(
        relay
            .tool(access, "checklist_show", json!({"list": LIST}))
            .await,
    );
    assert_eq!(checklist["data"]["revision"], 8);
    assert!(checklist["data"].get("audit").is_none());
    let checklist_with_audit = payload(
        relay
            .tool(
                access,
                "checklist_show",
                json!({"list": LIST, "include_audit": true}),
            )
            .await,
    );
    assert_eq!(
        checklist_with_audit["data"]["audit"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    let changes = payload(
        relay
            .tool(
                access,
                "checklist_changes",
                json!({"list": LIST, "revision": 4}),
            )
            .await,
    );
    assert_eq!(changes["data"]["historyPruned"], true);
    assert_eq!(changes["data"]["events"][0]["revision"], 8);
    assert_eq!(changes["data"]["events"].as_array().unwrap().len(), 1);
    let update = json!({"chat": "fixture", "list": LIST, "action": "add", "item": "A new item"});
    let update_full = json!({"chat": "fixture", "list": LIST, "action": "add", "item": "A new item", "full": true});
    let mail_send =
        json!({"chat": "fixture", "to": "@onboarding", "text": "marker", "request_reply": true});
    let urgent_send = json!({"chat": "fixture", "to": "@onboarding", "text": "blocked", "request_reply": true, "urgent": true});
    let urgent_all = relay
        .tool(
            access,
            "mail_send",
            json!({"chat": "fixture", "to": "all", "text": "blocked", "urgent": true}),
        )
        .await;
    assert_eq!(urgent_all["isError"], true);
    let wake_cold_send = json!({"chat": "fixture", "to": "@onboarding", "text": "named by Alexander", "request_reply": true, "wake_cold": true});
    let wake_cold_all = relay
        .tool(
            access,
            "mail_send",
            json!({"chat": "fixture", "to": "all", "text": "everyone", "wake_cold": true}),
        )
        .await;
    assert_eq!(wake_cold_all["isError"], true);
    assert_eq!(text(&wake_cold_all), "wake_cold needs one address, not all");
    let mail_read = json!({"chat": "fixture"});
    let mail_wait = json!({"chat": "fixture"});
    for seconds in [json!(0), json!(26), json!(1.5)] {
        let invalid = relay
            .tool(
                access,
                "mail_wait",
                json!({"chat":"fixture","seconds":seconds}),
            )
            .await;
        assert_eq!(invalid["isError"], true);
    }
    let mail_reply = json!({"chat": "fixture", "reply_id": "0123456789abcdef0123456789abcdef", "text": "response"});
    for (name, args, mac_data, expected) in [
        (
            "checklist_update",
            update,
            checkpoint(9),
            json!({"id": LIST, "revision": 9}),
        ),
        (
            "checklist_update",
            update_full,
            checkpoint(9),
            checkpoint(9),
        ),
        (
            "mail_send",
            mail_send,
            json!({"acceptedByLocalInbox": ["onboarding"], "requestID": "marker-id"}),
            json!({"acceptedByLocalInbox": ["onboarding"], "requestID": "marker-id"}),
        ),
        (
            "mail_send",
            urgent_send,
            json!({"acceptedByLocalInbox": ["onboarding"], "requestID": "urgent-id"}),
            json!({"acceptedByLocalInbox": ["onboarding"], "requestID": "urgent-id"}),
        ),
        (
            "mail_send",
            wake_cold_send,
            json!({"acceptedByLocalInbox": ["onboarding"], "requestID": "cold-id", "wakesIdleChat": "onboarding"}),
            json!({"acceptedByLocalInbox": ["onboarding"], "requestID": "cold-id", "wakesIdleChat": "onboarding"}),
        ),
        (
            "mail_read",
            mail_read,
            json!([{"from": "onboarding", "text": "response", "in_reply_to": "marker-id"}]),
            json!([{"from": "onboarding", "text": "response", "in_reply_to": "marker-id"}]),
        ),
        (
            "mail_wait",
            mail_wait,
            json!([{"from": "onboarding", "text": "wait response", "in_reply_to": "marker-id"}]),
            json!([{"from": "onboarding", "text": "wait response", "in_reply_to": "marker-id"}]),
        ),
        (
            "mail_wait",
            json!({"chat": "fixture", "seconds": 1}),
            json!([]),
            json!([]),
        ),
        (
            "mail_reply",
            mail_reply,
            json!({"acceptedByLocalInbox": ["onboarding"], "inReplyTo": "marker-id"}),
            json!({"acceptedByLocalInbox": ["onboarding"], "inReplyTo": "marker-id"}),
        ),
    ] {
        let client = relay.tool(access, name, args.clone());
        let mac = async {
            let call = read_call(&mut link).await;
            let mut expected_args = args;
            if name == "mail_wait" && expected_args.get("seconds").is_none() {
                expected_args["seconds"] = json!(25);
            }
            if name == "checklist_update" {
                expected_args.as_object_mut().unwrap().remove("full");
            }
            assert_eq!(
                call["operation"],
                json!({"name": name, "arguments": expected_args})
            );
            let remaining_ms =
                call["deadline_ms"].as_i64().unwrap() - chrono::Utc::now().timestamp_millis();
            assert!(remaining_ms > 0);
            if name == "mail_wait" {
                assert!(remaining_ms > 1_000 * expected_args["seconds"].as_i64().unwrap() + 5_000);
            }
            let mut result = json!({"type": "result", "id": call["id"], "result": {"status": "ok", "data": mac_data}});
            if name == "checklist_update" {
                result["checklist"] = mac_data.clone();
            }
            write(&mut link, result).await;
        };
        let (actual, ()) = timeout(Duration::from_secs(3), async { tokio::join!(client, mac) })
            .await
            .unwrap();
        assert_eq!(payload(actual), expected);
    }
    // The Mac refuses to wake a cold session; the sender gets its reason word for word.
    let refusal =
        "@onboarding has been idle for 2 h 14 min and its prompt cache is cold. Not sent.";
    let cold_send =
        json!({"chat": "fixture", "to": "@onboarding", "text": "marker", "request_reply": true});
    let client = relay.tool(access, "mail_send", cold_send.clone());
    let mac = async {
        let call = read_call(&mut link).await;
        assert_eq!(
            call["operation"],
            json!({"name": "mail_send", "arguments": cold_send})
        );
        write(
            &mut link,
            json!({"type": "result", "id": call["id"], "result": {"status": "error", "message": refusal}}),
        )
        .await;
    };
    let (refused, ()) = timeout(Duration::from_secs(3), async { tokio::join!(client, mac) })
        .await
        .unwrap();
    assert_eq!(refused["isError"], true);
    assert_eq!(text(&refused), refusal);
    let checklist = payload(
        relay
            .tool(access, "checklist_show", json!({"list": LIST}))
            .await,
    );
    assert_eq!(checklist["data"]["revision"], 9);
    let mut replacement = relay.connect(LINK).await.unwrap();
    write(
        &mut replacement,
        json!({
            "type": "snapshot", "version": 1, "checklists": [], "roster": [peer("cloud-new")]
        }),
    )
    .await;
    // Replacing a link closes the old socket. Its eventual disconnect event
    // must leave the replacement's mirror intact.
    timeout(Duration::from_secs(2), async {
        while let Some(Ok(message)) = link.next().await {
            if message.is_close() {
                break;
            }
        }
    })
    .await
    .unwrap();
    let roster = payload(relay.tool(access, "mail_roster", json!({})).await);
    assert_eq!(roster["peers"][0]["address"], "cloud-new");
    assert_eq!(roster["macOnline"], true);
    let checklists = payload(relay.tool(access, "checklist_show", json!({})).await);
    assert_eq!(checklists["data"], json!([]));

    let (failed, ()) = tokio::join!(
        relay.tool(access, "mail_wait", json!({"chat": "fixture"})),
        async {
            let _ = read_call(&mut replacement).await;
            replacement.close(None).await.unwrap();
        }
    );
    assert_eq!(failed["isError"], true);
    assert_eq!(text(&failed), "the Mac is offline");

    for (name, arguments) in [
        ("checklist_show", json!({})),
        ("checklist_show", json!({"list": LIST})),
        ("checklist_changes", json!({"list": LIST, "revision": 0})),
        (
            "checklist_update",
            json!({"chat": "fixture", "list": LIST, "action": "add", "item": "offline"}),
        ),
    ] {
        let result = relay.tool(access, name, arguments).await;
        assert_eq!(result["isError"], true, "{name}");
        assert_eq!(text(&result), "the Mac is offline", "{name}");
    }
    // mail_roster stays available offline from the SQLite mirror with macOnline: false.
    let offline_roster = payload(relay.tool(access, "mail_roster", json!({})).await);
    assert_eq!(offline_roster["macOnline"], false);
    assert_eq!(offline_roster["peers"][0]["address"], "cloud-new");
    // mail_send and mail_reply queue offline instead of failing.
    let queued = payload(
        relay
            .tool(
                access,
                "mail_send",
                json!({"chat": "fixture", "to": "@onboarding", "text": "offline"}),
            )
            .await,
    );
    assert_eq!(queued["state"], "queuedForMac");
    assert_eq!(queued["warning"], "key will be required in a future update");
}

#[tokio::test]
async fn stopping_closes_the_mac_link_so_vitals_moves_on() {
    let relay = Relay::start().await;
    let mut link = relay.connect(LINK).await.unwrap();
    write(
        &mut link,
        json!({"type": "snapshot", "version": 1, "checklists": [], "roster": []}),
    )
    .await;
    let heartbeat = timeout(Duration::from_secs(2), link.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(matches!(heartbeat, Message::Text(_)), "{heartbeat:?}");

    relay.stop.send(true).unwrap();
    let close = timeout(Duration::from_secs(2), async {
        loop {
            match link.next().await {
                Some(Ok(Message::Close(frame))) => return frame,
                Some(Ok(_)) => continue,
                other => panic!("expected a close frame, got {other:?}"),
            }
        }
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(u16::from(close.code), 1001);
    assert!(relay.connect(LINK).await.is_err());
}

#[tokio::test]
async fn confidential_client_may_send_its_secret_either_way() {
    let relay = Relay::start().await;
    let client: Value = relay
        .register(CALLBACK, "client_secret_post")
        .await
        .json()
        .await
        .unwrap();
    let id = client["client_id"].as_str().unwrap();
    let secret = client["client_secret"].as_str().unwrap();
    for (password, basic, expected) in [
        (Some(secret), true, StatusCode::OK),
        (Some(secret), false, StatusCode::OK),
        (Some("wrong"), true, StatusCode::UNAUTHORIZED),
        (None, false, StatusCode::UNAUTHORIZED),
    ] {
        let code = query(
            &relay.approve(&relay.authorize_url(id, "S256"), OWNER).await,
            "code",
        );
        let resource = relay.resource();
        let mut form = vec![
            ("grant_type", "authorization_code"),
            ("client_id", id),
            ("code", code.as_str()),
            ("redirect_uri", CALLBACK),
            ("code_verifier", VERIFIER),
            ("resource", resource.as_str()),
        ];
        let mut request = relay.client.post(format!("{}/token", relay.base));
        match password {
            Some(password) if basic => request = request.basic_auth(id, Some(password)),
            Some(password) => form.push(("client_secret", password)),
            None => {}
        }
        let response = request.form(&form).send().await.unwrap();
        assert_eq!(response.status(), expected, "{password:?} basic={basic}");
    }
}

#[tokio::test]
async fn basic_authentication_rejects_a_second_secret_and_another_id() {
    let relay = Relay::start().await;
    let client: Value = relay
        .register(CALLBACK, "client_secret_post")
        .await
        .json()
        .await
        .unwrap();
    let id = client["client_id"].as_str().unwrap();
    let secret = client["client_secret"].as_str().unwrap();
    for (body_id, body_secret, expected) in [
        (id, "", StatusCode::OK),
        (id, secret, StatusCode::UNAUTHORIZED),
        ("another", "", StatusCode::UNAUTHORIZED),
    ] {
        let code = query(
            &relay.approve(&relay.authorize_url(id, "S256"), OWNER).await,
            "code",
        );
        let response = relay
            .client
            .post(format!("{}/token", relay.base))
            .basic_auth(id, Some(secret))
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", body_id),
                ("client_secret", body_secret),
                ("code", code.as_str()),
                ("redirect_uri", CALLBACK),
                ("code_verifier", VERIFIER),
                ("resource", relay.resource().as_str()),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "{body_id} {body_secret}");
    }
}

#[tokio::test]
async fn public_client_may_send_an_empty_secret_field() {
    let relay = Relay::start().await;
    let client: Value = relay.register(CALLBACK, "none").await.json().await.unwrap();
    let id = client["client_id"].as_str().unwrap();
    for (secret, expected) in [("", StatusCode::OK), ("x", StatusCode::UNAUTHORIZED)] {
        let code = query(
            &relay.approve(&relay.authorize_url(id, "S256"), OWNER).await,
            "code",
        );
        let response = relay
            .client
            .post(format!("{}/token", relay.base))
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", id),
                ("client_secret", secret),
                ("code", code.as_str()),
                ("redirect_uri", CALLBACK),
                ("code_verifier", VERIFIER),
                ("resource", relay.resource().as_str()),
            ])
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), expected, "secret={secret:?}");
    }
}

#[tokio::test]
async fn authorize_csp_and_mcp_and_link_origin_guards() {
    let relay = Relay::start().await;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER));
    let auth_url_for = |client_id: &str, redirect_uri: &str| {
        let mut url = Url::parse(&format!("{}/authorize", relay.base)).unwrap();
        url.query_pairs_mut()
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("response_type", "code")
            .append_pair("state", "s")
            .append_pair("resource", &relay.resource())
            .append_pair("code_challenge_method", "S256")
            .append_pair("code_challenge", &challenge);
        url
    };

    // Gemini web callback includes onward Google redirect origins in CSP form-action.
    let gemini_cb = "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-e09b03435093e9b77f05e4cb";
    let gemini_client: Value = relay
        .register(gemini_cb, "client_secret_post")
        .await
        .json()
        .await
        .unwrap();
    let gemini_page = relay
        .client
        .get(auth_url_for(
            gemini_client["client_id"].as_str().unwrap(),
            gemini_cb,
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(gemini_page.status(), StatusCode::OK);
    let gemini_csp = gemini_page.headers()["content-security-policy"]
        .to_str()
        .unwrap();
    assert!(
        gemini_csp.contains(
            "form-action 'self' https://oauth-redirect.googleusercontent.com https://gemini.google.com https://accounts.google.com;"
        ),
        "{gemini_csp}"
    );

    // /mcp allows https://claude.ai and https://gemini.google.com origins and rejects untrusted ones.
    let (_, tokens) = relay.tokens().await;
    let access = tokens["access_token"].as_str().unwrap();
    let init_payload = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "tools/list",
        "params": {}
    });
    for allowed_origin in ["https://claude.ai", "https://gemini.google.com"] {
        let allowed = relay
            .client
            .post(relay.resource())
            .bearer_auth(access)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-11-25")
            .header("Origin", allowed_origin)
            .json(&init_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::OK, "{allowed_origin}");
    }

    for denied_origin in ["https://attacker.invalid", "http://claude.ai"] {
        let denied = relay
            .client
            .post(relay.resource())
            .bearer_auth(access)
            .header("Accept", "application/json, text/event-stream")
            .header("MCP-Protocol-Version", "2025-11-25")
            .header("Origin", denied_origin)
            .json(&init_payload)
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), StatusCode::FORBIDDEN, "{denied_origin}");
    }

    // /link refuses WebSocket upgrades that carry any browser Origin header.
    let link_resp = relay
        .client
        .get(format!("{}/link", relay.base))
        .bearer_auth(LINK)
        .header("Origin", "https://claude.ai")
        .header("Connection", "Upgrade")
        .header("Upgrade", "websocket")
        .header("Sec-WebSocket-Version", "13")
        .header("Sec-WebSocket-Key", "dGhlIHNhbXBsZSBub25jZQ==")
        .send()
        .await
        .unwrap();
    assert_eq!(link_resp.status(), StatusCode::FORBIDDEN);
}

const GEMINI_APP: &str = "user_bound_custom-mcp-e09b03435093e9b77f05e4cb";
const STRANGER_APP: &str = "user_bound_custom-mcp-0123456789abcdef01234567";

/// The six addresses in the order Gemini sent them on 2026-12-08 (relay log, 00:08 CET).
fn gemini_six(app: &str) -> Vec<String> {
    [
        ("oauth-redirect-sandbox", "r"),
        ("oauth-redirect-test", "r"),
        ("oauth-redirect", "r"),
        ("oauth-redirect-sandbox", "a"),
        ("oauth-redirect-test", "a"),
        ("oauth-redirect", "a"),
    ]
    .iter()
    .map(|(host, path)| format!("https://{host}.googleusercontent.com/{path}/{app}"))
    .collect()
}

async fn register_all(relay: &Relay, uris: &[String], method: &str) -> Response {
    relay
        .client
        .post(format!("{}/register", relay.base))
        .json(&json!({
            "redirect_uris": uris,
            "token_endpoint_auth_method": method,
            "grant_types": ["authorization_code", "refresh_token"],
            "response_types": ["code"],
            "client_name": "Gemini Web Custom App",
        }))
        .send()
        .await
        .unwrap()
}

fn authorize_at(relay: &Relay, client_id: &str, redirect_uri: &str) -> Url {
    let mut url = Url::parse(&format!("{}/authorize", relay.base)).unwrap();
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("state", "<b>dcr-state</b>")
        .append_pair("resource", &relay.resource())
        .append_pair("code_challenge_method", "S256")
        .append_pair(
            "code_challenge",
            &URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER)),
        );
    url
}

#[tokio::test]
async fn gemini_web_registers_six_addresses_and_gets_codes_on_the_production_host_only() {
    let relay = Relay::start().await;
    let six = gemini_six(GEMINI_APP);
    let reg = register_all(&relay, &six, "client_secret_post").await;
    assert_eq!(reg.status(), StatusCode::CREATED);
    let client: Value = reg.json().await.unwrap();
    let client_id = client["client_id"].as_str().unwrap();
    let client_secret = client["client_secret"].as_str().unwrap();

    // Nine valid addresses exceed the 8-address registration limit.
    let nine: Vec<String> = six.iter().chain(six.iter().take(3)).cloned().collect();
    let too_many = register_all(&relay, &nine, "client_secret_basic").await;
    assert_eq!(too_many.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        too_many.json::<Value>().await.unwrap()["error"],
        "invalid_redirect_uri"
    );

    // Production /r/ and /a/ get the passphrase page; the sandbox and test hosts get no code and
    // no redirect at all (review of 26b7b2a, finding 4).
    for redirect_uri in &six {
        let page = relay
            .client
            .get(authorize_at(&relay, client_id, redirect_uri))
            .send()
            .await
            .unwrap();
        if redirect_uri.starts_with("https://oauth-redirect.googleusercontent.com/") {
            assert_eq!(page.status(), StatusCode::OK, "{redirect_uri}");
            let csp = page.headers()["content-security-policy"].to_str().unwrap();
            assert!(
                csp.contains("form-action 'self' https://oauth-redirect.googleusercontent.com https://gemini.google.com https://accounts.google.com;"),
                "{csp}"
            );
            let body = page.text().await.unwrap();
            assert!(
                body.contains(&format!("Gemini custom app <code>{GEMINI_APP}</code>")),
                "{body}"
            );
            assert!(
                body.contains(&format!("<code>{redirect_uri}</code>")),
                "{body}"
            );
            assert!(body.contains("Type the passphrase only if you started this connection yourself, just now, in Gemini."), "{body}");
            assert!(!body.contains("dcr-state"), "{body}");
        } else {
            assert_eq!(page.status(), StatusCode::BAD_REQUEST, "{redirect_uri}");
            assert!(page.headers().get("location").is_none(), "{redirect_uri}");
            assert_eq!(
                page.json::<Value>().await.unwrap()["error"],
                "invalid_redirect_uri"
            );
            let approve = relay
                .approve(&authorize_at(&relay, client_id, redirect_uri), OWNER)
                .await;
            assert_eq!(approve.status(), StatusCode::BAD_REQUEST, "{redirect_uri}");
            assert!(
                approve.headers().get("location").is_none(),
                "{redirect_uri}"
            );
        }
    }

    // A code on production /r/, exchanged with the secret in the body as Gemini registered.
    let code = query(
        &relay
            .approve(&authorize_at(&relay, client_id, &six[2]), OWNER)
            .await,
        "code",
    );
    let token_resp = relay
        .client
        .post(format!("{}/token", relay.base))
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("code", code.as_str()),
            ("redirect_uri", six[2].as_str()),
            ("code_verifier", VERIFIER),
            ("resource", relay.resource().as_str()),
        ])
        .send()
        .await
        .unwrap();
    assert_eq!(token_resp.status(), StatusCode::OK);
    let tokens: Value = token_resp.json().await.unwrap();
    let access = tokens["access_token"].as_str().unwrap();

    // The token's mail carries via=gemini-web.
    let send_res = payload(
        relay
            .tool(
                access,
                "mail_send",
                json!({
                    "chat": "neon-dcr-7k2p",
                    "to": "@cloud-neon-dcr-7k2p",
                    "text": "self-ping",
                    "key": "22222222-2222-4222-8222-222222222222",
                }),
            )
            .await,
    );
    assert_eq!(send_res["state"], "parked");
    let inbox = payload(
        relay
            .tool(access, "mail_read", json!({"chat": "neon-dcr-7k2p"}))
            .await,
    );
    assert_eq!(inbox[0]["via"], "gemini-web");
}

/// A stranger's Gemini app (another ID, any Google account) is refused before the passphrase
/// page: at registration, and at /authorize with an address its client didn't register.
#[tokio::test]
async fn a_strangers_gemini_app_never_reaches_the_passphrase_page() {
    let relay = Relay::start().await;
    for uris in [
        gemini_six(STRANGER_APP),
        vec![format!(
            "https://oauth-redirect.googleusercontent.com/r/{STRANGER_APP}"
        )],
        // One foreign address next to Alexander's refuses the whole registration.
        [
            gemini_six(GEMINI_APP),
            vec![format!(
                "https://oauth-redirect.googleusercontent.com/a/{STRANGER_APP}"
            )],
        ]
        .concat(),
    ] {
        let refused = register_all(&relay, &uris, "none").await;
        assert_eq!(refused.status(), StatusCode::BAD_REQUEST, "{uris:?}");
        assert_eq!(
            refused.json::<Value>().await.unwrap()["error"],
            "invalid_redirect_uri"
        );
    }
    let own: Value = register_all(&relay, &gemini_six(GEMINI_APP), "none")
        .await
        .json()
        .await
        .unwrap();
    let foreign = format!("https://oauth-redirect.googleusercontent.com/r/{STRANGER_APP}");
    let page = relay
        .client
        .get(authorize_at(
            &relay,
            own["client_id"].as_str().unwrap(),
            &foreign,
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(page.status(), StatusCode::BAD_REQUEST);
    assert!(page.headers().get("location").is_none());
}

/// Twelve wrong passphrases a minute from anyone spend the budget; the owner then gets a page
/// that says so, with the form, instead of access_denied (review of 26b7b2a, finding 3).
#[tokio::test]
async fn a_spent_attempt_budget_has_its_own_page() {
    let relay = Relay::start().await;
    let stranger: Value = relay.register(CALLBACK, "none").await.json().await.unwrap();
    let stranger_url = relay.authorize_url(stranger["client_id"].as_str().unwrap(), "S256");
    for attempt in 1..=12 {
        let response = relay.approve(&stranger_url, "guess").await;
        assert_eq!(
            query(&response, "error"),
            "access_denied",
            "attempt {attempt}"
        );
    }
    let own: Value = register_all(&relay, &gemini_six(GEMINI_APP), "none")
        .await
        .json()
        .await
        .unwrap();
    let own_url = authorize_at(
        &relay,
        own["client_id"].as_str().unwrap(),
        &format!("https://oauth-redirect.googleusercontent.com/r/{GEMINI_APP}"),
    );
    let spent = relay.approve(&own_url, OWNER).await;
    assert_eq!(spent.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(spent.headers()["retry-after"], "60");
    assert!(spent.headers().get("location").is_none());
    assert!(
        spent.headers()["content-security-policy"]
            .to_str()
            .unwrap()
            .contains("form-action 'self' https://oauth-redirect.googleusercontent.com")
    );
    let body = spent.text().await.unwrap();
    assert!(
        body.contains("Too many passphrase attempts: the relay takes 12 a minute"),
        "{body}"
    );
    assert!(body.contains("Owner passphrase"), "{body}");
}

#[tokio::test]
async fn health_returns_plain_text_build_and_no_store() {
    let relay = Relay::start().await;
    let response = relay
        .client
        .get(format!("{}/health", relay.base))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[reqwest::header::CONTENT_TYPE],
        "text/plain; charset=utf-8"
    );
    assert_eq!(
        response.headers()[reqwest::header::CACHE_CONTROL],
        "no-store"
    );
    let body = response.text().await.unwrap();
    assert!(!body.is_empty());
    assert!(
        body.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)),
        "unexpected /health build body: {body:?}"
    );
}

#[tokio::test]
async fn sign_in_records_and_cli_subcommands_trace_and_drop_pending_mail() {
    let dir = std::env::temp_dir().join(format!("relay-cli-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("relay.sqlite");
    let relay = Relay::start_with_db(&db_path).await;

    // Sign in as Gemini Web (6 addresses registered, production /r/ authorized).
    let six = gemini_six(GEMINI_APP);
    let client: Value = register_all(&relay, &six, "client_secret_post")
        .await
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let client_id = client["client_id"].as_str().unwrap();
    let client_secret = client["client_secret"].as_str().unwrap();
    let code = query(
        &relay
            .approve(&authorize_at(&relay, client_id, &six[2]), OWNER)
            .await,
        "code",
    );
    let tokens: Value = relay
        .client
        .post(format!("{}/token", relay.base))
        .form(&[
            ("grant_type", "authorization_code"),
            ("client_id", client_id),
            ("client_secret", client_secret),
            ("code", code.as_str()),
            ("redirect_uri", six[2].as_str()),
            ("code_verifier", VERIFIER),
            ("resource", relay.resource().as_str()),
        ])
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let gemini_access = tokens["access_token"].as_str().unwrap();

    // Queue one offline send from Gemini and one from claude.ai.
    let queued = payload(
        relay
            .tool(
                gemini_access,
                "mail_send",
                json!({
                    "chat": "neon-audit",
                    "to": "@onboarding",
                    "text": "offline gemini mail",
                    "key": "33333333-3333-4333-8333-333333333333",
                }),
            )
            .await,
    );
    assert_eq!(queued["state"], "queuedForMac");

    let (_, claude_tokens) = relay.tokens().await;
    let claude_access = claude_tokens["access_token"].as_str().unwrap();
    let queued_claude = payload(
        relay
            .tool(
                claude_access,
                "mail_send",
                json!({
                    "chat": "fable-audit",
                    "to": "@onboarding",
                    "text": "offline claude mail",
                    "key": "44444444-4444-4444-8444-444444444444",
                }),
            )
            .await,
    );
    assert_eq!(queued_claude["state"], "queuedForMac");

    // The claude.ai client moves to 2026-07-28; the Gemini client stays on 2025-11-25.
    let (status, _, moved) = relay
        .mcp_2026(
            claude_access,
            "tools/call",
            Some("mail_read"),
            json!({
                "name": "mail_read",
                "arguments": {"chat": "fable-audit"},
                "_meta": {
                    "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                    "io.modelcontextprotocol/clientCapabilities": {},
                },
            }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{moved}");

    let bin = env!("CARGO_BIN_EXE_agents-relay");

    let sign_ins_out = std::process::Command::new(bin)
        .arg("sign-ins")
        .env("RELAY_DB", &db_path)
        .output()
        .unwrap();
    assert!(
        sign_ins_out.status.success(),
        "{}",
        String::from_utf8_lossy(&sign_ins_out.stderr)
    );
    let report = String::from_utf8(sign_ins_out.stdout).unwrap();
    assert!(
        report.contains(&format!("apps={GEMINI_APP} platform=gemini-web")),
        "{report}"
    );
    assert!(
        report.contains("apps=claude.ai platform=claude.ai"),
        "{report}"
    );
    let protocol_of = |apps: &str| {
        report
            .lines()
            .find(|line| line.starts_with("sign-in ") && line.contains(&format!("apps={apps} ")))
            .and_then(|line| line.split_once(" protocol="))
            .map(|(_, rest)| rest.split(' ').next().unwrap().to_owned())
    };
    assert_eq!(
        protocol_of(GEMINI_APP).as_deref(),
        Some("2025-11-25"),
        "{report}"
    );
    assert_eq!(
        protocol_of("claude.ai").as_deref(),
        Some("2026-07-28"),
        "{report}"
    );
    assert!(
        report.contains("inbox cloud-neon-audit via=gemini-web client="),
        "{report}"
    );
    assert!(
        report.contains("inbox cloud-fable-audit via=claude.ai client="),
        "{report}"
    );

    let drop_out = std::process::Command::new(bin)
        .args(["drop-pending", "gemini-web"])
        .env("RELAY_DB", &db_path)
        .output()
        .unwrap();
    assert!(
        drop_out.status.success(),
        "{}",
        String::from_utf8_lossy(&drop_out.stderr)
    );
    let drop_stdout = String::from_utf8(drop_out.stdout).unwrap();
    assert!(
        drop_stdout.contains("dropped 1 item(s) that gemini-web queued for the Mac"),
        "{drop_stdout}"
    );
    // Dropping gemini-web leaves claude.ai's queued item intact.
    let drop_claude = std::process::Command::new(bin)
        .args(["drop-pending", "claude.ai"])
        .env("RELAY_DB", &db_path)
        .output()
        .unwrap();
    assert!(drop_claude.status.success());
    assert!(
        String::from_utf8(drop_claude.stdout)
            .unwrap()
            .contains("dropped 1 item(s) that claude.ai queued for the Mac")
    );

    let bad_args = std::process::Command::new(bin)
        .arg("unknown-subcommand")
        .env("RELAY_DB", &db_path)
        .output()
        .unwrap();
    assert!(!bad_args.status.success());

    drop(relay);
    let _ = std::fs::remove_dir_all(&dir);
}

/// MCP 2026-07-28 (stateless) against the relay as it is configured for production:
/// server/discover, tools/list and tools/call without initialize or Mcp-Session-Id, and the
/// rejections a client sees when its `_meta` or its routing headers are wrong.
#[tokio::test]
async fn protocol_2026_07_28_works_without_initialize_or_session() {
    let relay = Relay::start().await;
    let (_, tokens) = relay.tokens().await;
    let access = tokens["access_token"].as_str().unwrap();
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "fixture", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {},
    });

    let (status, headers, discover) = relay
        .mcp_2026(access, "server/discover", None, json!({"_meta": meta}))
        .await;
    assert_eq!(status, StatusCode::OK, "{discover}");
    assert!(headers.get("mcp-session-id").is_none());
    let versions = discover["result"]["supportedVersions"].as_array().unwrap();
    assert!(versions.contains(&json!("2026-07-28")), "{discover}");
    assert!(versions.contains(&json!("2025-11-25")), "{discover}");
    assert_eq!(
        discover["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "agents-relay"
    );

    let (status, headers, list) = relay
        .mcp_2026(access, "tools/list", None, json!({"_meta": meta}))
        .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert!(headers.get("mcp-session-id").is_none());
    assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 12);

    let (status, _, call) = relay
        .mcp_2026(
            access,
            "tools/call",
            Some("mail_read"),
            json!({"name": "mail_read", "arguments": {"chat": "fixture"}, "_meta": meta}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{call}");
    assert_eq!(payload(call["result"].clone()), json!([]));

    // A 2026-07-28 request without per-request metadata is malformed (-32602, HTTP 400).
    let (status, _, missing_meta) = relay
        .mcp_2026(
            access,
            "tools/call",
            Some("mail_read"),
            json!({"name": "mail_read", "arguments": {"chat": "fixture"}}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{missing_meta}");
    assert_eq!(missing_meta["error"]["code"], -32602);

    // Mcp-Name has to name the tool in the body: middleboxes route on the header.
    let (status, _, wrong_name) = relay
        .mcp_2026(
            access,
            "tools/call",
            Some("mail_send"),
            json!({"name": "mail_read", "arguments": {"chat": "fixture"}, "_meta": meta}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{wrong_name}");
    assert_eq!(wrong_name["error"]["code"], -32020, "{wrong_name}");
}

/// The installed kind of Vitals against this relay, on one Mac: README, "Local verification".
#[tokio::test]
#[ignore = "needs a Mac, VITALS_BIN and a Vitals set to ws://127.0.0.1:8080/link and a test queue"]
async fn the_real_vitals_answers_the_mail_queue() {
    struct Vitals(std::process::Child);
    impl Drop for Vitals {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let binary = std::env::var("VITALS_BIN").expect("VITALS_BIN names the vitals binary");
    let relay = Relay::listen(TcpListener::bind("127.0.0.1:8080").await.unwrap());
    let token = relay.tokens().await.1["access_token"]
        .as_str()
        .unwrap()
        .to_owned();
    let refusal = async || {
        let answer = relay.tool(&token, "mail_queue", json!({})).await;
        (answer["isError"] == true).then(|| text(&answer).to_owned())
    };
    let before = refusal().await.expect("no Mac is linked yet");
    assert!(before.contains("the Mac is offline"), "{before}");

    let vitals = Vitals(
        std::process::Command::new(&binary)
            .arg("bar")
            .spawn()
            .unwrap(),
    );
    timeout(Duration::from_secs(90), async {
        while refusal().await.is_some() {
            sleep(Duration::from_millis(500)).await;
        }
    })
    .await
    .expect("Vitals never answered mail_queue");

    let answer = payload(relay.tool(&token, "mail_queue", json!({})).await);
    // Since 2026-12-27 `mail-queue` names 20 mails too, and all with `--unlimited`, which an older
    // Vitals refuses.
    let print = |arguments: &[&str]| {
        std::process::Command::new(&binary)
            .args(arguments)
            .output()
            .unwrap()
    };
    let mut printed = print(&["mail-queue", "--unlimited"]);
    if !printed.status.success() {
        printed = print(&["mail-queue"]);
    }
    let mut window: Value = serde_json::from_slice(&printed.stdout).unwrap();
    // Any other group of the window, such as removed mail, stays on the Mac.
    window["groups"]
        .as_array_mut()
        .unwrap()
        .retain(|group| ["unread", "unanswered", "yours"].contains(&group["id"].as_str().unwrap()));
    assert_eq!(window["testQueue"], true, "this is no invented queue");
    for field in [
        "testQueue",
        "summary",
        "unread",
        "unanswered",
        "heldForYou",
        "olderMailLeftOut",
    ] {
        assert_eq!(answer[field], window[field], "{field}");
    }
    let heads = |queue: &Value| -> Vec<Value> {
        let groups = queue["groups"].as_array().unwrap().iter();
        groups
            .map(|group| json!([group["id"], group["title"], group["count"]]))
            .collect()
    };
    assert_eq!(heads(&answer), heads(&window));
    // The age is as old as each reading, so it is left out of the comparison.
    let mails = |queue: &Value| -> Vec<Value> {
        let groups = queue["groups"].as_array().unwrap().iter();
        let mut mails: Vec<Value> = groups
            .flat_map(|group| group["mails"].as_array().unwrap().clone())
            .map(|mail| {
                let name = |chat: &Value| json!([chat["address"], chat["also"]]);
                json!([
                    mail["sentAt"],
                    mail["id"],
                    name(&mail["from"]),
                    name(&mail["to"]),
                    mail["tags"],
                    mail["state"]
                ])
            })
            .collect();
        mails.sort_by_key(|mail| mail[0].as_str().unwrap().to_owned());
        mails
    };
    let (sent, waiting) = (mails(&answer), mails(&window));
    assert!(waiting.len() > 20, "the test queue is too short");
    assert_eq!(sent, waiting[..20], "not the 20 longest waiting");
    let raw = answer.to_string();
    for private in [
        "\"note\"",
        "\"inbox\"",
        "\"store\"",
        "mailText",
        "Invented note",
    ] {
        assert!(!raw.contains(private), "{private}");
    }
    let roster = payload(relay.tool(&token, "mail_roster", json!({})).await);
    assert_eq!(roster["macOnline"], true, "{roster}");
    println!(
        "{} of {} mails: {}",
        sent.len(),
        waiting.len(),
        answer["summary"]
    );

    drop(vitals);
    let after = timeout(Duration::from_secs(60), async {
        loop {
            if let Some(refused) = refusal().await {
                break refused;
            }
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await
    .expect("the relay still answers without Vitals");
    assert!(after.contains("the Mac is offline"), "{after}");
    println!("without Vitals: {after}");
}
