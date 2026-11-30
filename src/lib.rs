mod broker;
mod oauth;
pub mod protocol;
mod tools;

use std::{sync::Arc, time::Duration};

use axum::{
    Router,
    extract::{
        DefaultBodyLimit, Request, State, WebSocketUpgrade,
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
use tokio::{
    sync::{mpsc, watch},
    time::{Instant, interval_at, timeout},
};
use uuid::Uuid;

use broker::Broker;
use oauth::{Auth, OAuth};
use protocol::{FromMac, ToMac, VERSION};
use tools::AgentTools;

const MAX_FRAME_BYTES: usize = 32 * 1024 * 1024;
const HEARTBEAT: Duration = Duration::from_secs(15);
const SOCKET_WRITE_TIMEOUT: Duration = Duration::from_secs(5);

pub fn app(
    issuer: &str,
    passphrase: &str,
    link_token: &str,
    signing_key: &str,
    stopping: watch::Receiver<bool>,
) -> Result<Router, &'static str> {
    let auth = Auth::new(issuer, passphrase, link_token, signing_key)?;
    let broker = Broker::start();
    let tools = AgentTools::new(broker.clone());
    let transport = StreamableHttpService::new(
        move || Ok(tools.clone()),
        Arc::new(NeverSessionManager::default()),
        StreamableHttpServerConfig::default()
            .with_legacy_session_mode(false)
            .with_json_response(true)
            .with_allowed_hosts([auth.authority()])
            .with_allowed_origins(["https://chatgpt.com:443", "https://claude.ai:443"])
            .with_max_request_body_bytes(128 * 1024),
    );
    let state = OAuth {
        auth: auth.clone(),
        broker,
    };
    Ok(Router::new()
        .route_service("/mcp", transport)
        .route_layer(middleware::from_fn_with_state(auth, authorize_mcp))
        .route("/health", get(|| async { StatusCode::OK }))
        .route(
            "/link",
            get(link).with_state(LinkState {
                oauth: state.clone(),
                stopping,
            }),
        )
        .merge(oauth::routes(state).layer(DefaultBodyLimit::max(32 * 1024))))
}

async fn authorize_mcp(State(auth): State<Auth>, request: Request, next: Next) -> Response {
    if !auth.verify_access(request.headers()) {
        return (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, auth.challenge())],
        )
            .into_response();
    }
    let mut response = next.run(request).await;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    response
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
        version: VERSION,
        checklists,
        roster,
    }) = serde_json::from_str(&text)
    else {
        return;
    };
    let (sender, mut outgoing) = mpsc::channel(16);
    let id = Uuid::new_v4();
    let Some(mut replaced) = broker.connect(id, sender, checklists, roster).await else {
        return;
    };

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
            true = async { stopping.wait_for(|stopping| *stopping).await.is_ok() } => {
                let _ = send(
                    &mut socket,
                    Message::Close(Some(CloseFrame {
                        code: close_code::AWAY,
                        reason: "relay restarting".into(),
                    })),
                )
                .await;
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
