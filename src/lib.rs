mod broker;
mod icon;
mod mail_queue;
mod oauth;
pub mod protocol;
mod store;
mod tools;

use std::{path::Path, sync::Arc, time::Duration};

use axum::{
    Json, Router,
    extract::{
        DefaultBodyLimit, Path as UrlPath, Request, State, WebSocketUpgrade,
        rejection::PathRejection,
        ws::{CloseFrame, Message, WebSocket, close_code},
    },
    http::{HeaderMap, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::get,
};
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::never::NeverSessionManager,
};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, interval_at, timeout},
};
use uuid::Uuid;

use broker::{Broker, Lists, VitalsBuild};
use oauth::{Auth, OAuth};
use protocol::{
    BLOB_MAX, FromMac, Read, ToMac, VERSION_V1, VERSION_V2, is_valid_chat_name, normalize_sha256,
};
use store::Store;
use tools::AgentTools;

const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
/// The largest MCP request body: a `mail_send` of `BLOB_MAX` bytes (since 2026-12-11) whose
/// every byte a client escaped as `\u00XX` (6 bytes), plus room for the rest of the call. Until
/// then a mail fit in 128 KiB.
const MAX_MCP_BODY_BYTES: usize = 6 * BLOB_MAX + 64 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(15);
const SOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
pub struct RelayOptions<'a> {
    pub db_path: Option<&'a Path>,
    pub require_key: bool,
}

pub fn app(
    issuer: &str,
    passphrase: &str,
    link_token: &str,
    signing_key: &str,
    stopping: watch::Receiver<bool>,
) -> Result<Router, &'static str> {
    app_with_options(
        issuer,
        passphrase,
        link_token,
        signing_key,
        stopping,
        RelayOptions::default(),
    )
}

pub fn app_with_options(
    issuer: &str,
    passphrase: &str,
    link_token: &str,
    signing_key: &str,
    stopping: watch::Receiver<bool>,
    options: RelayOptions<'_>,
) -> Result<Router, &'static str> {
    let auth = Auth::new(issuer, passphrase, link_token, signing_key)?;
    let store = match options.db_path {
        Some(path) => Store::open_path(path).map_err(|_| "failed to open relay SQLite database")?,
        None => Store::open_memory().map_err(|_| "failed to open in-memory SQLite database")?,
    };
    // Taking an app off the allow-lists (`GEMINI_APP_IDS`, `CALLBACKS`) takes effect with this
    // start: its clients' tokens no longer count (`client_allowed`), and here go their sign-in
    // records and the mail they queued for the Mac, which would otherwise reach it unheld on
    // the next link. Before any link connects; a store that can't drop them doesn't start.
    match store.end_unlisted(&oauth::app_listed) {
        Ok((0, 0)) => {}
        Ok((queued, sign_ins)) => oauth::log(&format!(
            "relay start: dropped {queued} item(s) queued for the Mac and {sign_ins} sign-in record(s) of apps no longer listed"
        )),
        Err(_) => {
            return Err("failed to drop what apps no longer listed left in the relay database");
        }
    }
    let broker = Broker::start_with_store(store, options.require_key);
    let tools = AgentTools::new(broker.clone(), auth.issuer());
    let transport = StreamableHttpService::new(
        move || Ok(tools.clone()),
        Arc::new(NeverSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_allowed_hosts([auth.authority()])
            .with_allowed_origins(["https://claude.ai:443", "https://gemini.google.com:443"])
            .with_max_request_body_bytes(MAX_MCP_BODY_BYTES),
    );
    let state = OAuth {
        auth: auth.clone(),
        broker,
    };
    Ok(Router::new()
        .route_service("/mcp", transport)
        .route_layer(middleware::from_fn_with_state(state.clone(), authorize_mcp))
        .route("/health", get(health))
        .route(
            "/confirm/{chat}/{id}/{sha256}",
            get(confirm).with_state(state.broker.clone()),
        )
        .route("/icon.png", get(icon_png))
        .route("/icon.svg", get(icon_svg))
        .route("/favicon.ico", get(favicon_ico))
        .route(
            "/link",
            get(link).with_state(LinkState {
                oauth: state.clone(),
                stopping,
            }),
        )
        .merge(oauth::routes(state).layer(DefaultBodyLimit::max(32 * 1024))))
}

/// The commit this binary was built from: `deployment/build`, which the deploy command writes
/// before `fly deploy` (RUNBOOK section 2, step 4) and the Docker build passes as `RELAY_BUILD`;
/// `unknown` for any other build, and for anything but a short plain name.
fn build() -> &'static str {
    sanitize_build(option_env!("RELAY_BUILD"))
}

fn sanitize_build(raw: Option<&'static str>) -> &'static str {
    match raw {
        Some(build)
            if (1..=64).contains(&build.len())
                && build
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte)) =>
        {
            build
        }
        _ => "unknown",
    }
}

/// Readiness, as before (200 while the relay serves), now with the build as its body, because
/// Fly records no commit for `fly deploy`.
async fn health() -> Response {
    (
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        build(),
    )
        .into_response()
}

/// Whether a signed-in hosted chat sent this message through the relay to the Mac: agent-mail
/// asks before it shows mail as coming from a hosted chat, because any process on the Mac can
/// write mail under a `@cloud-` name. No authentication: a caller has to know the message's UUID
/// and the hash of its text already, and the answer holds no text. A failure is a 503 without a
/// body, never `carried: false`.
async fn confirm(
    State(broker): State<Broker>,
    path: Result<UrlPath<(String, String, String)>, PathRejection>,
) -> Response {
    let parsed = path.ok().and_then(|UrlPath((chat, id, sha256))| {
        Some(Read::Confirm {
            chat: is_valid_chat_name(&chat).then_some(chat)?,
            // `parse_str` also takes the forms without hyphens, in braces and as a URN.
            id: Uuid::parse_str(&id).ok().filter(|_| id.len() == 36)?,
            sha256: normalize_sha256(&sha256)?,
        })
    });
    let answer = match parsed {
        None => StatusCode::BAD_REQUEST.into_response(),
        Some(read) => match broker.read(read).await {
            Ok(Value::Null) => {
                (StatusCode::NOT_FOUND, Json(json!({"carried": false}))).into_response()
            }
            Ok(row) => Json(row).into_response(),
            Err(_) => StatusCode::SERVICE_UNAVAILABLE.into_response(),
        },
    };
    ([(header::CACHE_CONTROL, "no-store")], answer).into_response()
}

/// The stored sign-in records (which app signed in, when, as which client and platform) and
/// which client last used each hosted inbox, from the relay database at `db_path`, one line
/// each: `agents-relay sign-ins` (RUNBOOK section 4) traces a hosted chat's mail to an app.
pub fn sign_in_report(db_path: &Path) -> Result<Vec<String>, &'static str> {
    if !db_path.is_file() {
        return Err("no relay database at that path (RELAY_DB)");
    }
    let store = Store::open_path(db_path).map_err(|_| "failed to open relay SQLite database")?;
    store
        .sign_in_report()
        .map_err(|_| "failed to read the sign-in records")
}

/// Deletes the mail one platform (`claude.ai`, `gemini-web` or `unknown`) queued for the Mac
/// while it was away, and the rows that confirm its earlier mail (`carried`), from the relay database
/// at `db_path`; returns how many queued items went.
/// RUNBOOK section 4: once an app ID leaves `GEMINI_APP_IDS` or claude.ai's callback leaves
/// `CALLBACKS`, its tokens end, but mail its chats queued keeps its `via` and would reach the
/// Mac unheld on the next link. Run it while the Mac link is off.
pub fn drop_pending_mail(db_path: &Path, via: &str) -> Result<usize, &'static str> {
    if !matches!(via, "claude.ai" | "gemini-web" | "unknown") {
        return Err("name the platform: claude.ai, gemini-web or unknown");
    }
    if !db_path.is_file() {
        return Err("no relay database at that path (RELAY_DB)");
    }
    let store = Store::open_path(db_path).map_err(|_| "failed to open relay SQLite database")?;
    store
        .delete_pending_via(via)
        .map_err(|_| "failed to delete the queued mail")
}

/// Deletes the Mac's rules files the relay stored for `mac_rules`, from the relay database at
/// `db_path`; returns how many went. RUNBOOK section 4: cutting the Mac link leaves the last
/// copy readable by every signed-in connector. The running relay reads the database on each
/// call, so `mac_rules` answers "not sent yet" at once. Vitals sends both files again at its
/// next connect, so run it after the link is off.
pub fn drop_rules(db_path: &Path) -> Result<usize, &'static str> {
    if !db_path.is_file() {
        return Err("no relay database at that path (RELAY_DB)");
    }
    let store = Store::open_path(db_path).map_err(|_| "failed to open relay SQLite database")?;
    store
        .delete_mac_rules()
        .map_err(|_| "failed to delete the stored rules")
}

async fn icon_png() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        icon::ICON_PNG,
    )
        .into_response()
}

async fn icon_svg() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml; charset=utf-8"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        icon::ICON_SVG,
    )
        .into_response()
}

async fn favicon_ico() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/x-icon"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        icon::FAVICON_ICO,
    )
        .into_response()
}

async fn authorize_mcp(
    State(OAuth { auth, broker }): State<OAuth>,
    mut request: Request,
    next: Next,
) -> Response {
    let Some(verified) = auth.verify_access(request.headers()) else {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, auth.challenge())],
        )
            .into_response();
    };
    // Which MCP revision each client speaks (`agents-relay sign-ins`), noted before rmcp
    // answers, so a version it refuses shows too. A request without the header (initialize
    // before 2026-07-28) notes nothing.
    if let (Some(client), Some(version)) = (verified.client.id, protocol_version(request.headers()))
    {
        broker.note_protocol(client, version);
    }
    request.extensions_mut().insert(verified);
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
}

/// The `MCP-Protocol-Version` header when it has the form of an MCP revision (`YYYY-MM-DD`).
fn protocol_version(headers: &HeaderMap) -> Option<&str> {
    let version = headers.get("mcp-protocol-version")?.to_str().ok()?;
    let digits = |range: std::ops::Range<usize>| version[range].bytes().all(|b| b.is_ascii_digit());
    (version.len() == 10
        && version.is_ascii()
        && &version[4..5] == "-"
        && &version[7..8] == "-"
        && digits(0..4)
        && digits(5..7)
        && digits(8..10))
    .then_some(version)
}

#[derive(Clone)]
struct LinkState {
    oauth: OAuth,
    stopping: watch::Receiver<bool>,
}

async fn link(
    State(LinkState {
        oauth: state,
        stopping,
    }): State<LinkState>,
    headers: HeaderMap,
    upgrade: WebSocketUpgrade,
) -> Response {
    if *stopping.borrow() {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    if !state.auth.verify_link(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if headers.contains_key(header::ORIGIN) {
        return StatusCode::FORBIDDEN.into_response();
    }
    upgrade
        .max_frame_size(MAX_FRAME_BYTES)
        .max_message_size(MAX_FRAME_BYTES)
        .on_upgrade(move |socket| serve_link(socket, state.broker, stopping))
}

async fn serve_link(mut socket: WebSocket, broker: Broker, mut stopping: watch::Receiver<bool>) {
    // Do not displace a healthy link until the newcomer supplies a valid full snapshot.
    let initial = timeout(SOCKET_WRITE_TIMEOUT, socket.recv()).await;
    let Ok(Some(Ok(Message::Text(text)))) = initial else {
        return;
    };
    let Ok(FromMac::Snapshot {
        version,
        checklists,
        roster,
        rules,
        blob_max,
        checklist_edit,
        mail_queue,
        checklist_ask,
        checklist_tags,
    }) = serde_json::from_str(&text)
    else {
        return;
    };
    if version != VERSION_V1 && version != VERSION_V2 {
        return;
    }
    let (sender, mut outgoing) = mpsc::channel(64);
    let id = Uuid::new_v4();
    let vitals = VitalsBuild {
        version,
        blob_max,
        checklist_edit,
        checklist_ask,
        mail_queue,
    };
    let lists = Lists {
        checklists,
        tags: checklist_tags,
    };
    let Some(mut replaced) = broker.connect(id, vitals, sender, lists, roster).await else {
        return;
    };

    if !rules.is_empty() && !broker.receive(id, FromMac::Rules { rules }).await {
        return;
    }

    if !send_json(&mut socket, &ToMac::Heartbeat).await {
        broker.disconnect(id).await;
        return;
    }

    let mut last_seen = Instant::now();
    let mut heartbeat = interval_at(last_seen + HEARTBEAT, HEARTBEAT);
    loop {
        tokio::select! {
            biased;
            _ = &mut replaced => break,
            shutdown = async { stopping.wait_for(|stopping| *stopping).await.is_ok() } => {
                if shutdown {
                    let _ = send(
                        &mut socket,
                        Message::Close(Some(CloseFrame {
                            code: close_code::AWAY,
                            reason: "relay restarting".into(),
                        })),
                    )
                    .await;
                }
                break;
            }
            _ = heartbeat.tick() => {
                if last_seen.elapsed() >= HEARTBEAT * 3
                    || !send(&mut socket, Message::Ping(Vec::new().into())).await
                    || !send_json(&mut socket, &ToMac::Heartbeat).await
                {
                    break;
                }
            }
            outgoing = outgoing.recv() => {
                let Some(outgoing) = outgoing else { break };
                if !send_json(&mut socket, &outgoing).await {
                    break;
                }
            }
            incoming = socket.recv() => {
                last_seen = Instant::now();
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        let Ok(message) = serde_json::from_str(&text) else { break };
                        if !broker.receive(id, message).await {
                            break;
                        }
                    }
                    Some(Ok(Message::Pong(_) | Message::Ping(_))) => {}
                    _ => break,
                }
            }
        }
    }
    broker.disconnect(id).await;
}

async fn send_json(socket: &mut WebSocket, frame: &ToMac) -> bool {
    send(
        socket,
        Message::Text(
            serde_json::to_string(frame)
                .expect("serializable frame")
                .into(),
        ),
    )
    .await
}

async fn send(socket: &mut WebSocket, frame: Message) -> bool {
    matches!(
        timeout(SOCKET_WRITE_TIMEOUT, socket.send(frame)).await,
        Ok(Ok(()))
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use store::PendingMacItem;

    #[test]
    fn protocol_version_takes_only_a_dated_revision() {
        let with = |value: &str| {
            let mut headers = HeaderMap::new();
            headers.insert("MCP-Protocol-Version", value.parse().unwrap());
            protocol_version(&headers).map(str::to_owned)
        };
        assert_eq!(with("2026-07-28").as_deref(), Some("2026-07-28"));
        assert_eq!(with("2025-11-25").as_deref(), Some("2025-11-25"));
        for refused in [
            "",
            "2026-7-28",
            "2026-07-28 ",
            "2026/07/28",
            "latest",
            "2026-07-280",
        ] {
            assert_eq!(with(refused), None, "{refused:?}");
        }
        assert_eq!(protocol_version(&HeaderMap::new()), None);
    }

    #[test]
    fn sanitize_build_accepts_short_plain_names_only() {
        assert_eq!(sanitize_build(Some("1fc8715")), "1fc8715");
        assert_eq!(sanitize_build(Some("e7ddd91-dirty")), "e7ddd91-dirty");
        assert_eq!(sanitize_build(Some("v1.2_3")), "v1.2_3");
        assert_eq!(sanitize_build(None), "unknown");
        assert_eq!(sanitize_build(Some("")), "unknown");
        assert_eq!(sanitize_build(Some("bad build")), "unknown");
        assert_eq!(sanitize_build(Some("bad\nbuild")), "unknown");
        assert_eq!(sanitize_build(Some("bad/build")), "unknown");
        assert_eq!(
            sanitize_build(Some(
                "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0"
            )),
            "unknown"
        );
    }

    #[tokio::test]
    async fn app_startup_drops_unlisted_sign_ins_and_pending_mail() {
        let dir = std::env::temp_dir().join(format!("relay-startup-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("relay.sqlite");

        let listed_app = "user_bound_custom-mcp-e09b03435093e9b77f05e4cb";
        let unlisted_app = "user_bound_custom-mcp-0123456789abcdef01234567";
        let now = 1_796_700_000;
        {
            let store = Store::open_path(&db).unwrap();
            store
                .record_sign_in("client-listed", listed_app, "gemini-web", now)
                .unwrap();
            store
                .record_sign_in("client-unlisted", unlisted_app, "gemini-web", now)
                .unwrap();
            for (chat, client, apps) in [
                ("listed-chat", "client-listed", listed_app),
                ("unlisted-chat", "client-unlisted", unlisted_app),
                ("legacy-chat", "", ""),
            ] {
                let id = Uuid::new_v4();
                store
                    .enqueue_pending(
                        &PendingMacItem {
                            id,
                            chat: chat.into(),
                            via: "gemini-web".into(),
                            op_kind: "send".into(),
                            target: "@onboarding".into(),
                            text: format!("from {chat}"),
                            key: id,
                            thread: Uuid::new_v4().hyphenated().to_string(),
                            hop: 0,
                            request_reply: false,
                            request_id: None,
                            urgent: false,
                            wake_cold: false,
                            in_reply_to: None,
                            released: None,
                            client: client.into(),
                            apps: apps.into(),
                        },
                        now,
                    )
                    .unwrap();
            }
        }

        let (_stop, stopping) = watch::channel(false);
        let _router = app_with_options(
            "http://127.0.0.1:8080",
            "owner-passphrase",
            "link-token-value",
            "0123456789abcdef0123456789abcdef",
            stopping,
            RelayOptions {
                db_path: Some(db.as_path()),
                require_key: false,
            },
        )
        .unwrap();

        let store = Store::open_path(&db).unwrap();
        let remaining_chats: Vec<String> = store
            .list_pending()
            .into_iter()
            .map(|item| item.chat)
            .collect();
        assert_eq!(remaining_chats, vec!["listed-chat", "legacy-chat"]);
        let report = sign_in_report(&db).unwrap();
        assert_eq!(report.len(), 1, "{report:?}");
        assert!(report[0].contains("client=client-listed"), "{report:?}");

        assert!(drop_pending_mail(&db, "bogus").is_err());
        assert!(drop_pending_mail(&dir.join("missing.sqlite"), "gemini-web").is_err());
        assert!(sign_in_report(&dir.join("missing.sqlite")).is_err());
        assert_eq!(drop_pending_mail(&db, "gemini-web").unwrap(), 2);
        assert!(store.list_pending().is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
