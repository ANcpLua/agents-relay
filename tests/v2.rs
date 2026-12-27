use std::{path::Path, time::Duration};

use agents_relay::protocol::{BLOB_MAX, BLOB_SLICE, HOP_LIMIT, MAX_TEXT, spill};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::{SinkExt, StreamExt};
use reqwest::{Client, redirect::Policy};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::watch,
    task::JoinHandle,
    time::timeout,
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};
use url::Url;
use uuid::Uuid;

const OWNER: &str = "synthetic owner passphrase";
const LINK: &str = "synthetic-link-token";
const KEY: &str = "synthetic-signing-key-for-local-tests-only";
const CLAUDE_CB: &str = "https://claude.ai/api/mcp/auth_callback";
const GEMINI_CB: &str =
    "https://oauth-redirect.googleusercontent.com/r/user_bound_custom-mcp-e09b03435093e9b77f05e4cb";
const VERIFIER: &str = "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

type Link = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct Relay {
    base: String,
    client: Client,
    server: JoinHandle<()>,
    _stop: watch::Sender<bool>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Relay {
    async fn start(db_path: Option<&Path>, require_key: bool) -> Self {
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
                db_path,
                require_key,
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
            _stop: stop,
        }
    }

    async fn authorize_token(&self, callback: &str) -> String {
        let reg: Value = self
            .client
            .post(format!("{}/register", self.base))
            .json(&json!({
                "redirect_uris": [callback],
                "token_endpoint_auth_method": "none",
                "grant_types": ["authorization_code", "refresh_token"],
                "response_types": ["code"],
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let client_id = reg["client_id"].as_str().unwrap();
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER));
        let mut auth_url = Url::parse(&format!("{}/authorize", self.base)).unwrap();
        auth_url
            .query_pairs_mut()
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", callback)
            .append_pair("response_type", "code")
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", &format!("{}/mcp", self.base));
        let resp = self
            .client
            .post(auth_url)
            .form(&[("passphrase", OWNER)])
            .send()
            .await
            .unwrap();
        let loc = Url::parse(resp.headers().get("location").unwrap().to_str().unwrap()).unwrap();
        let code = loc
            .query_pairs()
            .find(|(k, _)| k == "code")
            .unwrap()
            .1
            .into_owned();
        let tok: Value = self
            .client
            .post(format!("{}/token", self.base))
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", client_id),
                ("code", code.as_str()),
                ("code_verifier", VERIFIER),
                ("redirect_uri", callback),
                ("resource", &format!("{}/mcp", self.base)),
            ])
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        tok["access_token"].as_str().unwrap().to_owned()
    }

    async fn connect_v2(&self) -> Link {
        self.connect_v2_with(None).await
    }

    /// A Vitals link whose snapshot names `blob_max` (since 2026-12-11) or, with `None`, one
    /// from before that leaves it out.
    async fn connect_v2_with(&self, blob_max: Option<usize>) -> Link {
        self.connect_v2_naming(blob_max.map_or(json!({}), |max| json!({"blob_max": max})))
            .await
    }

    /// A Vitals link whose snapshot also holds the fields of `extra`.
    async fn connect_v2_naming(&self, extra: Value) -> Link {
        let ws_url = self.base.replacen("http://", "ws://", 1) + "/link";
        let mut req = ws_url.into_client_request().unwrap();
        req.headers_mut()
            .insert("authorization", format!("Bearer {LINK}").parse().unwrap());
        let (mut ws, _) = connect_async(req).await.unwrap();
        let mut snapshot = json!({
            "type": "snapshot",
            "version": 2,
            "checklists": [],
            "roster": [{"address": "onboarding", "live": true}]
        });
        for (field, value) in extra.as_object().unwrap() {
            snapshot[field] = value.clone();
        }
        write_frame(&mut ws, snapshot).await;
        ws
    }

    async fn tool(&self, token: &str, name: &str, arguments: Value) -> Value {
        let resp: Value = self
            .client
            .post(format!("{}/mcp", self.base))
            .bearer_auth(token)
            .header("accept", "application/json, text/event-stream")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": name, "arguments": arguments }
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        resp["result"].clone()
    }

    async fn list_tools(&self, token: &str) -> Value {
        let resp: Value = self
            .client
            .post(format!("{}/mcp", self.base))
            .bearer_auth(token)
            .header("accept", "application/json, text/event-stream")
            .json(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/list",
                "params": {}
            }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        resp["result"]["tools"].clone()
    }
}

fn text(result: &Value) -> &str {
    result["content"][0]["text"].as_str().unwrap()
}

/// `text`, for tests whose own variable is called `text`.
fn text_of(result: &Value) -> &str {
    text(result)
}

fn payload(result: &Value) -> Value {
    assert_eq!(result["isError"], false, "unexpected error: {result}");
    serde_json::from_str(text(result)).unwrap()
}

async fn write_frame(ws: &mut Link, frame: Value) {
    ws.send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

async fn next_non_heartbeat(ws: &mut Link) -> Value {
    timeout(Duration::from_secs(3), async {
        loop {
            if let Some(Ok(Message::Text(raw))) = ws.next().await {
                let val: Value = serde_json::from_str(&raw).unwrap();
                if val["type"] != "heartbeat" {
                    return val;
                }
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a1_hosted_to_hosted_offline_and_mail_wait_wakes() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let gemini = relay.authorize_token(GEMINI_CB).await;

    // A1: link is down, chat a sends to @cloud-b -> parked, b reads it.
    let key = Uuid::new_v4().hyphenated().to_string();
    let receipt = payload(
        &relay
            .tool(
                &claude,
                "mail_send",
                json!({"chat": "alpha", "to": "@cloud-beta", "text": "hello offline", "key": key}),
            )
            .await,
    );
    assert_eq!(receipt["state"], "parked");
    assert_eq!(receipt["id"], key);
    assert_eq!(receipt["recipient"], "cloud-02");
    assert_eq!(receipt["chat"], "alpha");
    assert_eq!(receipt["address"], "cloud-01");

    let inbox = payload(
        &relay
            .tool(&gemini, "mail_read", json!({"chat": "beta"}))
            .await,
    );
    assert_eq!(inbox.as_array().unwrap().len(), 1);
    assert_eq!(inbox[0]["from"], "cloud-01");
    assert_eq!(inbox[0]["via"], "claude.ai");
    assert_eq!(inbox[0]["text"], "hello offline");
    assert_eq!(inbox[0]["hop"], 0);

    // Second read is empty.
    assert_eq!(
        payload(
            &relay
                .tool(&gemini, "mail_read", json!({"chat": "beta"}))
                .await
        ),
        json!([])
    );

    // mail_wait wakes immediately when a second message arrives.
    let key2 = Uuid::new_v4().hyphenated().to_string();
    let waiter = relay.tool(&gemini, "mail_wait", json!({"chat": "beta", "seconds": 10}));
    let sender = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        payload(
            &relay
                .tool(
                    &claude,
                    "mail_send",
                    json!({"chat": "alpha", "to": "@cloud-beta", "text": "wake up", "key": key2}),
                )
                .await,
        );
    };
    let (waited, ()) = timeout(Duration::from_secs(2), async {
        tokio::join!(waiter, sender)
    })
    .await
    .unwrap();
    let msgs = payload(&waited);
    assert_eq!(msgs[0]["text"], "wake up");
}

/// The hosted rows of `mail_roster`, or of a `hosted_roster` frame: name, address, who it works for.
fn hosted_rows(rows: &Value) -> Vec<(&str, &str, &str)> {
    rows.as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let field = |name: &str| row[name].as_str().unwrap_or_default();
            (field("name"), field("address"), field("worksFor"))
        })
        .collect()
}

#[tokio::test]
async fn a_hosted_chat_is_reached_by_its_number_and_by_its_chat_name() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let gemini = relay.authorize_token(GEMINI_CB).await;
    let send = async |token: &str, chat: &str, to: &str, text: &str, key: Uuid| {
        relay
            .tool(
                token,
                "mail_send",
                json!({"chat": chat, "to": to, "text": text, "key": key, "request_reply": true}),
            )
            .await
    };

    // An order opens the second inbox; its chat reads it, and is an orchestrator from then on.
    let key = Uuid::new_v4();
    let order = "Count the tests.\nReport to: @cloud-boss";
    let first = payload(&send(&claude, "boss", "@cloud-helper", order, key).await);
    assert_eq!(first["address"], "cloud-01");
    assert_eq!(first["recipient"], "cloudOrchestrator-02");
    let mail = payload(
        &relay
            .tool(&claude, "mail_read", json!({"chat": "helper"}))
            .await,
    );
    assert_eq!(mail[0]["from"], "cloud-01");
    // The same send again, by the number it was told: the first receipt, and no second mail.
    let again = payload(&send(&claude, "boss", "@cloudOrchestrator-02", order, key).await);
    assert_eq!(again, first);

    // Its answer names both by number, and both spellings land in the one inbox.
    let reply = json!({
        "chat": "helper", "reply_id": mail[0]["reply_id"], "text": "629", "key": Uuid::new_v4(),
    });
    let receipt = payload(&relay.tool(&claude, "mail_reply", reply).await);
    assert_eq!(receipt["recipient"], "cloud-01");
    assert_eq!(receipt["address"], "cloudOrchestrator-02");
    for (at, to) in ["@cloud-01", "@Cloud-1", "@cloud-boss"].iter().enumerate() {
        let sent = send(&gemini, "third", to, &format!("mail {at}"), Uuid::new_v4()).await;
        assert_eq!(payload(&sent)["recipient"], "cloud-01", "{to}");
    }
    let inbox = payload(
        &relay
            .tool(&claude, "mail_read", json!({"chat": "boss"}))
            .await,
    );
    let from: Vec<_> = inbox
        .as_array()
        .unwrap()
        .iter()
        .map(|mail| {
            (
                mail["from"].as_str().unwrap(),
                mail["text"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        from,
        [
            ("cloudOrchestrator-02", "629"),
            ("cloud-03", "mail 0"),
            ("cloud-03", "mail 1"),
            ("cloud-03", "mail 2"),
        ]
    );

    // A number nobody has is an error, and a number is no chat name. Neither opens an inbox.
    let nobody = send(&claude, "boss", "@cloud-04", "hello", Uuid::new_v4()).await;
    assert_eq!(nobody["isError"], true);
    assert!(text(&nobody).contains("@cloud-04"), "{nobody}");
    for chat in ["cloud-01", "01"] {
        let refused = relay
            .tool(&claude, "mail_read", json!({"chat": chat}))
            .await;
        assert_eq!(refused["isError"], true);
        assert!(text(&refused).contains("mail_roster"), "{refused}");
    }
    let roster = payload(&relay.tool(&claude, "mail_roster", json!({})).await);
    let expected = [
        ("boss", "cloud-01", ""),
        ("helper", "cloudOrchestrator-02", "cloud-01"),
        ("third", "cloud-03", ""),
    ];
    assert_eq!(hosted_rows(&roster["hosted"]), expected);

    // The Mac gets the numbers as addresses, beside the names it knows the chats by.
    let mut ws = relay.connect_v2().await;
    let frame = next_of_type(&mut ws, "hosted_roster").await;
    let pushed: Vec<_> = hosted_rows(&frame["inboxes"])
        .into_iter()
        .map(|(name, address, _)| (name, address))
        .collect();
    assert_eq!(
        pushed,
        [
            ("boss", "cloud-01"),
            ("helper", "cloudOrchestrator-02"),
            ("third", "cloud-03"),
        ]
    );
}

#[tokio::test]
async fn a2_a17_offline_send_queues_and_drains_with_key_and_queued_flag() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let k1 = Uuid::new_v4().hyphenated().to_string();
    let k2 = Uuid::new_v4().hyphenated().to_string();

    let r1 = payload(
        &relay
            .tool(
                &claude,
                "mail_send",
                json!({"chat": "alpha", "to": "@onboarding", "text": "first", "key": k1}),
            )
            .await,
    );
    let r2 = payload(
        &relay
            .tool(
                &claude,
                "mail_send",
                json!({"chat": "alpha", "to": "@onboarding", "text": "second", "key": k2}),
            )
            .await,
    );
    assert_eq!(r1["state"], "queuedForMac");
    assert_eq!(r2["state"], "queuedForMac");

    let mut ws = relay.connect_v2().await;
    let mut delivered = Vec::new();
    while delivered.len() < 2 {
        let frame = next_non_heartbeat(&mut ws).await;
        if frame["type"] == "call" {
            let args = &frame["operation"]["arguments"];
            assert_eq!(args["queued"], true);
            assert_eq!(args["via"], "claude.ai");
            delivered.push((
                args["key"].as_str().unwrap().to_owned(),
                args["text"].as_str().unwrap().to_owned(),
            ));
            write_frame(
                &mut ws,
                json!({
                    "type": "result",
                    "id": frame["id"],
                    "result": {"status": "ok", "data": {"id": args["key"], "state": "parked", "recipient": "onboarding"}}
                }),
            )
            .await;
        }
    }
    assert_eq!(
        delivered,
        vec![(k1, "first".to_owned()), (k2, "second".to_owned())]
    );
}

#[tokio::test]
async fn a3_idempotency_conflict_and_refused_does_not_consume_key() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let mut ws = relay.connect_v2().await;
    let _roster = next_non_heartbeat(&mut ws).await; // hosted_roster

    // Cold-wake refusal returns isError: false and does NOT consume key.
    let k = Uuid::new_v4().hyphenated().to_string();
    let call1 = relay.tool(
        &claude,
        "mail_send",
        json!({"chat": "alpha", "to": "@cold-peer", "text": "ping", "key": k}),
    );
    let mac1 = async {
        let mut frame = next_non_heartbeat(&mut ws).await;
        while frame["type"] != "call" {
            frame = next_non_heartbeat(&mut ws).await;
        }
        write_frame(
            &mut ws,
            json!({
                "type": "result",
                "id": frame["id"],
                "result": {"status": "ok", "data": {"state": "refused", "reason": "cold cache"}}
            }),
        )
        .await;
    };
    let (res1, ()) = tokio::join!(call1, mac1);
    let r1 = payload(&res1);
    assert_eq!(r1["state"], "refused");

    // Retrying same key with wake_cold: true succeeds as a fresh attempt.
    let call2 = relay.tool(
        &claude,
        "mail_send",
        json!({"chat": "alpha", "to": "@cold-peer", "text": "ping", "key": k, "wake_cold": true}),
    );
    let mac2 = async {
        let frame = next_non_heartbeat(&mut ws).await;
        assert_eq!(frame["type"], "call");
        assert_eq!(frame["operation"]["arguments"]["wake_cold"], true);
        write_frame(
            &mut ws,
            json!({
                "type": "result",
                "id": frame["id"],
                "result": {"status": "ok", "data": {"id": k, "state": "woke", "recipient": "cold-peer"}}
            }),
        )
        .await;
    };
    let (res2, ()) = tokio::join!(call2, mac2);
    let r2 = payload(&res2);
    assert_eq!(r2["state"], "woke");

    // Re-sending same key after link drop returns exact stored first receipt without hitting Mac.
    ws.close(None).await.unwrap();
    let r3 = payload(
        &relay
            .tool(
                &claude,
                "mail_send",
                json!({"chat": "alpha", "to": "@cold-peer", "text": "ping", "key": k}),
            )
            .await,
    );
    assert_eq!(r3, r2);

    // Same key with different text is rejected.
    let conflict = relay
        .tool(
            &claude,
            "mail_send",
            json!({"chat": "alpha", "to": "@cold-peer", "text": "different", "key": k}),
        )
        .await;
    assert_eq!(conflict["isError"], true);
    assert_eq!(
        text(&conflict),
        "delivery key already used for a different target or message"
    );
}

#[tokio::test]
async fn a4_key_required_and_tools_schema_hides_provenance() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;

    let tools = relay.list_tools(&claude).await;
    for tool in tools.as_array().unwrap() {
        let props = &tool["inputSchema"]["properties"];
        assert!(props.get("via").is_none());
        assert!(props.get("thread").is_none());
        assert!(props.get("hop").is_none());
        // Rollout step 4: chats learn about the key from the tool list, so the schema says it.
        let name = tool["name"].as_str().unwrap();
        let requires_key = tool["inputSchema"]["required"]
            .as_array()
            .is_some_and(|required| required.iter().any(|field| field == "key"));
        assert_eq!(
            requires_key,
            matches!(name, "mail_send" | "mail_reply"),
            "{name}: key must be required exactly for mail_send and mail_reply"
        );
    }

    let missing_send = relay
        .tool(
            &claude,
            "mail_send",
            json!({"chat": "alpha", "to": "@cloud-beta", "text": "no key"}),
        )
        .await;
    assert_eq!(missing_send["isError"], true);
    assert_eq!(
        text(&missing_send),
        "key required: add key, a new UUID for this message, and repeat the same key if you retry"
    );

    let missing_reply = relay
        .tool(
            &claude,
            "mail_reply",
            json!({"chat": "alpha", "reply_id": "0123456789abcdef0123456789abcdef", "text": "no key"}),
        )
        .await;
    assert_eq!(missing_reply["isError"], true);
    assert_eq!(
        text(&missing_reply),
        "key required: add key, a new UUID for this message, and repeat the same key if you retry"
    );
}

#[tokio::test]
async fn a5_outbound_deliver_deduplicates_retries() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let _ = payload(
        &relay
            .tool(&claude, "mail_read", json!({"chat": "alpha"}))
            .await,
    );

    let mut ws = relay.connect_v2().await;
    let _roster = next_non_heartbeat(&mut ws).await;

    let out_key = Uuid::new_v4().hyphenated().to_string();
    let frame = json!({
        "type": "outbound_deliver",
        "key": out_key,
        "sender": "fprog-6f",
        "to_chat": "alpha",
        "text": "from mac",
        "thread": Uuid::new_v4().hyphenated().to_string(),
        "hop": 0
    });
    write_frame(&mut ws, frame.clone()).await;
    let ack1 = next_non_heartbeat(&mut ws).await;
    assert_eq!(ack1["type"], "outbound_ack");
    assert_eq!(ack1["status"], "stored");

    // Re-offer same key (simulating reconnect before ack arrived).
    write_frame(&mut ws, frame).await;
    let ack2 = next_of_type(&mut ws, "outbound_ack").await;
    assert_eq!(ack2["status"], "stored");

    let inbox = payload(
        &relay
            .tool(&claude, "mail_read", json!({"chat": "alpha"}))
            .await,
    );
    assert_eq!(inbox.as_array().unwrap().len(), 1);
    assert_eq!(inbox[0]["text"], "from mac");
}

#[tokio::test]
async fn a_message_alexander_takes_back_goes_unread_or_stays_read_and_repeats_its_answer() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let read = || async {
        payload(
            &relay
                .tool(&claude, "mail_read", json!({"chat": "alpha"}))
                .await,
        )
    };
    let _ = read().await;
    let mut ws = relay.connect_v2().await;
    let roster = next_of_type(&mut ws, "hosted_roster").await;
    assert_eq!(roster["retract"], true);

    let deliver = |key: &str, text: &str| {
        json!({
            "type": "outbound_deliver", "key": key, "sender": "fprog-6f", "to_chat": "alpha", "text": text,
            "thread": Uuid::new_v4().to_string(), "hop": 0,
            "request_reply": true, "request_id": Uuid::new_v4().simple().to_string()
        })
    };
    let retract = |key: &str| json!({"type": "retract", "key": key, "to_chat": "alpha"});
    let [unread, fetched, late] = [(); 3].map(|()| Uuid::new_v4().to_string());

    write_frame(&mut ws, deliver(&fetched, "fetched")).await;
    next_of_type(&mut ws, "outbound_ack").await;
    assert_eq!(read().await[0]["text"], "fetched");
    write_frame(&mut ws, deliver(&unread, "unread")).await;
    next_of_type(&mut ws, "outbound_ack").await;

    // Twice each: Vitals asks again when the answer got lost with its link.
    for (key, status) in [
        (&unread, "removed"),
        (&fetched, "read"),
        (&late, "removed"),
        (&unread, "removed"),
        (&fetched, "read"),
        (&late, "removed"),
    ] {
        write_frame(&mut ws, retract(key)).await;
        let ack = next_of_type(&mut ws, "retract_ack").await;
        assert_eq!((&ack["key"], &ack["status"]), (&json!(key), &json!(status)));
    }

    // Neither a message removed before it came nor a repeat of a removed one gets in.
    for key in [&late, &unread] {
        write_frame(&mut ws, deliver(key, "too late")).await;
        let ack = next_of_type(&mut ws, "outbound_ack").await;
        assert_eq!(
            (&ack["status"], &ack["error_code"]),
            (&json!("rejected"), &json!("retracted"))
        );
    }
    assert_eq!(read().await, json!([]));
}

#[tokio::test]
async fn a7_a8_provenance_cannot_be_forged_and_chat_name_is_bound() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let gemini = relay.authorize_token(GEMINI_CB).await;

    let key = Uuid::new_v4().hyphenated().to_string();
    // Attempt to spoof via/hop/thread in arguments.
    let _ = payload(
        &relay
            .tool(
                &claude,
                "mail_send",
                json!({
                    "chat": "owned",
                    "to": "@cloud-reader",
                    "text": "spoof test",
                    "key": key,
                    "via": "gemini-web",
                    "hop": 4,
                    "thread": "forged-thread"
                }),
            )
            .await,
    );
    let inbox = payload(
        &relay
            .tool(&gemini, "mail_read", json!({"chat": "reader"}))
            .await,
    );
    assert_eq!(inbox[0]["via"], "claude.ai");
    assert_eq!(inbox[0]["hop"], 0);
    assert_ne!(inbox[0]["thread"], "forged-thread");

    // A8: gemini cannot reuse chat name 'owned' bound to claude.ai.
    let hijack = relay
        .tool(&gemini, "mail_read", json!({"chat": "owned"}))
        .await;
    assert_eq!(hijack["isError"], true);
    assert_eq!(
        text(&hijack),
        "chat name 'owned' is bound to platform 'claude.ai'; pick another chat name"
    );
}

#[tokio::test]
async fn a11_hop_limit_stops_notifies_vitals_and_continue_releases_at_hop_zero() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let gemini = relay.authorize_token(GEMINI_CB).await;
    let mut ws = relay.connect_v2().await;
    let _ = next_non_heartbeat(&mut ws).await; // hosted_roster

    // Bounce hops 0..HOP_LIMIT between chat a and chat b; a sends the even hops.
    for hop in 0..HOP_LIMIT {
        let (tok, from, to) = if hop % 2 == 0 {
            (&claude, "a", "b")
        } else {
            (&gemini, "b", "a")
        };
        let key = Uuid::new_v4().hyphenated().to_string();
        let _ = payload(
            &relay
                .tool(
                    tok,
                    "mail_send",
                    json!({"chat": from, "to": format!("@cloud-{to}"), "text": format!("hop {hop}"), "key": key}),
                )
                .await,
        );
        let recv_tok = if to == "b" { &gemini } else { &claude };
        let msgs = payload(&relay.tool(recv_tok, "mail_read", json!({"chat": to})).await);
        assert_eq!(msgs[0]["hop"], hop);
    }

    // The send that reaches HOP_LIMIT stops.
    let (stop_tok, stop_from, stop_to) = if HOP_LIMIT.is_multiple_of(2) {
        (&claude, "a", "b")
    } else {
        (&gemini, "b", "a")
    };
    let stop_key = Uuid::new_v4().hyphenated().to_string();
    let stopped = relay
        .tool(
            stop_tok,
            "mail_send",
            json!({"chat": stop_from, "to": format!("@cloud-{stop_to}"), "text": "too far", "key": stop_key}),
        )
        .await;
    assert_eq!(stopped["isError"], true);
    assert_eq!(text(&stopped), "hop limit: Alexander was told");

    let mut notice_frame = next_non_heartbeat(&mut ws).await;
    while notice_frame["type"] != "notices" {
        notice_frame = next_non_heartbeat(&mut ws).await;
    }
    let item = &notice_frame["items"][0];
    assert_eq!(item["kind"], "hop_limit");
    let msg_id = item["message_id"].as_str().unwrap().to_owned();
    let notice_id = item["notice_id"].as_str().unwrap().to_owned();

    write_frame(
        &mut ws,
        json!({"type": "notices_ack", "notice_ids": [notice_id]}),
    )
    .await;
    write_frame(
        &mut ws,
        json!({"type": "continue_stopped", "message_id": msg_id, "action": "continue"}),
    )
    .await;

    let released = timeout(Duration::from_secs(2), async {
        loop {
            let msgs = payload(&relay.tool(&gemini, "mail_read", json!({"chat": "b"})).await);
            if !msgs.as_array().unwrap().is_empty() {
                return msgs;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(released[0]["text"], "too far");
    assert_eq!(released[0]["hop"], 0);
    assert_eq!(released[0]["released"], "released by Alexander");
}

#[tokio::test]
async fn sqlite_store_persists_roster_and_inbox_across_restart() {
    let dir = std::env::temp_dir().join(format!("agents-relay-test-{}", Uuid::new_v4()));
    let db = dir.join("relay.sqlite");
    let key = Uuid::new_v4().hyphenated().to_string();

    {
        let relay = Relay::start(Some(&db), true).await;
        let claude = relay.authorize_token(CLAUDE_CB).await;
        let mut ws = relay.connect_v2().await;
        let _ = next_non_heartbeat(&mut ws).await;
        let _ = payload(
            &relay
                .tool(
                    &claude,
                    "mail_send",
                    json!({"chat": "alpha", "to": "@cloud-beta", "text": "survives restart", "key": key}),
                )
                .await,
        );
    }

    {
        let relay = Relay::start(Some(&db), true).await;
        let gemini = relay.authorize_token(GEMINI_CB).await;
        let roster = payload(&relay.tool(&gemini, "mail_roster", json!({})).await);
        assert_eq!(roster["macOnline"], false);
        assert_eq!(roster["peers"][0]["address"], "onboarding");
        let msgs = payload(
            &relay
                .tool(&gemini, "mail_read", json!({"chat": "beta"}))
                .await,
        );
        assert_eq!(msgs[0]["text"], "survives restart");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

/// Poll `mac_rules` until its answer satisfies `done`: the link's frames are applied in order,
/// but a tool call can overtake a frame that is still on its way.
async fn rules_until(relay: &Relay, token: &str, done: impl Fn(&Value) -> bool) -> Value {
    timeout(Duration::from_secs(3), async {
        loop {
            let result = relay.tool(token, "mac_rules", json!({})).await;
            if done(&result) {
                return result;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("mac_rules never gave the expected answer")
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[tokio::test]
async fn mac_rules_serves_the_callers_file_offline_and_keeps_it_when_a_push_is_too_large() {
    let dir = std::env::temp_dir().join(format!("agents-relay-test-{}", Uuid::new_v4()));
    let db = dir.join("relay.sqlite");
    let claude_rules = "# This Mac\n\nSynthetic rules for a Claude chat: Vollmacht, ä, 規則.\n";
    let gemini_rules = "# This Mac\n\nSynthetic rules for a Gemini chat.\n";
    let gemini_later = "# This Mac\n\nSynthetic rules for a Gemini chat, second edition.\n";

    {
        let relay = Relay::start(Some(&db), true).await;
        let claude = relay.authorize_token(CLAUDE_CB).await;
        let gemini = relay.authorize_token(GEMINI_CB).await;

        // Before the first mirror the tool says so in plain words, with the Mac off and on.
        let early = relay.tool(&claude, "mac_rules", json!({})).await;
        assert_eq!(early["isError"], true);
        assert!(text(&early).starts_with("The Mac has not sent its rules to the relay yet"));
        let mut old_vitals = relay.connect_v2().await;
        let _ = next_non_heartbeat(&mut old_vitals).await;
        let early = relay.tool(&gemini, "mac_rules", json!({})).await;
        assert_eq!(
            early["isError"], true,
            "a snapshot without rules mirrors none"
        );
        drop(old_vitals);

        // A rules frame carries both files; each caller gets the one of its platform, and an
        // argument that names the other file or a path changes nothing.
        let mut ws = relay.connect_v2().await;
        write_frame(
            &mut ws,
            json!({"type": "rules", "rules": [
                {"platform": "claude.ai", "text": claude_rules},
                {"platform": "gemini-web", "text": gemini_rules},
                {"platform": "antigravity", "text": "not a platform of the relay"},
            ]}),
        )
        .await;
        let mine = payload(&rules_until(&relay, &claude, |r| r["isError"] == false).await);
        assert_eq!(mine["file"], "CLAUDE.md");
        assert_eq!(mine["platform"], "claude.ai");
        assert_eq!(mine["text"], claude_rules);
        assert_eq!(mine["bytes"], claude_rules.len());
        assert_eq!(mine["sha256"], sha256_hex(claude_rules));
        assert_eq!(mine["macOnline"], true);
        assert!(mine["mirroredAt"].as_str().unwrap().ends_with('Z'));
        let asked_for_other = payload(
            &relay
                .tool(
                    &claude,
                    "mac_rules",
                    json!({"platform": "gemini-web", "file": "gemini-web.md", "path": "/etc/passwd"}),
                )
                .await,
        );
        assert_eq!(asked_for_other["file"], "CLAUDE.md");
        assert_eq!(asked_for_other["text"], claude_rules);
        let theirs = payload(&relay.tool(&gemini, "mac_rules", json!({})).await);
        assert_eq!(theirs["file"], "gemini-web.md");
        assert_eq!(theirs["platform"], "gemini-web");
        assert_eq!(theirs["text"], gemini_rules);
        assert_eq!(theirs["sha256"], sha256_hex(gemini_rules));

        // A file over the limit of a mail body is not stored: the earlier one stays. The file
        // beside it in the same frame is stored, which also shows the frame was applied.
        let oversized = "x".repeat(16_001);
        write_frame(
            &mut ws,
            json!({"type": "rules", "rules": [
                {"platform": "claude.ai", "text": oversized},
                {"platform": "gemini-web", "text": gemini_later},
            ]}),
        )
        .await;
        let later =
            payload(&rules_until(&relay, &gemini, |r| text(r).contains("second edition")).await);
        assert_eq!(later["sha256"], sha256_hex(gemini_later));
        let kept = payload(&relay.tool(&claude, "mac_rules", json!({})).await);
        assert_eq!(kept["text"], claude_rules);
        // At the limit itself a file is stored.
        let at_limit = "y".repeat(16_000);
        write_frame(
            &mut ws,
            json!({"type": "rules", "rules": [{"platform": "claude.ai", "text": at_limit}]}),
        )
        .await;
        let full = payload(&rules_until(&relay, &claude, |r| text(r).contains("yyyy")).await);
        assert_eq!(full["bytes"], 16_000);
        write_frame(
            &mut ws,
            json!({"type": "rules", "rules": [{"platform": "claude.ai", "text": claude_rules}]}),
        )
        .await;
        let _ = rules_until(&relay, &claude, |r| text(r).contains("Vollmacht")).await;

        // With the Mac's link gone the last mirror is still served, and says the Mac is off.
        drop(ws);
        let offline = payload(
            &rules_until(&relay, &claude, |r| text(r).contains("\"macOnline\":false")).await,
        );
        assert_eq!(offline["text"], claude_rules);
        assert!(offline["mirroredAt"].as_str().unwrap() >= mine["mirroredAt"].as_str().unwrap());
        assert_eq!(
            text(&relay.tool(&claude, "checklist_show", json!({})).await),
            "the Mac is offline"
        );
    }

    {
        // A restart keeps both files, and a snapshot that carries rules replaces one.
        let relay = Relay::start(Some(&db), true).await;
        let claude = relay.authorize_token(CLAUDE_CB).await;
        let gemini = relay.authorize_token(GEMINI_CB).await;
        let kept = payload(&relay.tool(&claude, "mac_rules", json!({})).await);
        assert_eq!(kept["text"], claude_rules);
        assert_eq!(kept["macOnline"], false);
        let kept = payload(&relay.tool(&gemini, "mac_rules", json!({})).await);
        assert_eq!(kept["text"], gemini_later);

        let ws_url = relay.base.replacen("http://", "ws://", 1) + "/link";
        let mut req = ws_url.into_client_request().unwrap();
        req.headers_mut()
            .insert("authorization", format!("Bearer {LINK}").parse().unwrap());
        let (mut ws, _) = connect_async(req).await.unwrap();
        write_frame(
            &mut ws,
            json!({
                "type": "snapshot", "version": 2, "checklists": [], "roster": [],
                "rules": [{"platform": "gemini-web", "text": gemini_rules}]
            }),
        )
        .await;
        let back =
            payload(&rules_until(&relay, &gemini, |r| !text(r).contains("second edition")).await);
        assert_eq!(back["text"], gemini_rules);
        assert_eq!(back["macOnline"], true);

        // `agents-relay drop-rules` (RUNBOOK section 4) takes both files back while the relay
        // runs: the next read finds none, for either platform, and a second run drops nothing.
        drop(ws);
        let _ = rules_until(&relay, &gemini, |r| text(r).contains("\"macOnline\":false")).await;
        let run = || {
            let out = std::process::Command::new(env!("CARGO_BIN_EXE_agents-relay"))
                .arg("drop-rules")
                .env("RELAY_DB", &db)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };
        assert!(run().starts_with("dropped 2 stored rules file(s)"));
        for token in [&claude, &gemini] {
            let gone = relay.tool(token, "mac_rules", json!({})).await;
            assert_eq!(gone["isError"], true);
            assert!(text(&gone).starts_with("The Mac has not sent its rules to the relay yet"));
        }
        assert!(run().starts_with("dropped 0 stored rules file(s)"));
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn pending_permanent_error_creates_dead_letter_and_sender_record_delivers() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let k = Uuid::new_v4().hyphenated().to_string();

    let r = payload(
        &relay
            .tool(
                &claude,
                "mail_send",
                json!({"chat": "alpha", "to": "@ghost", "text": "hello ghost", "key": k}),
            )
            .await,
    );
    assert_eq!(r["state"], "queuedForMac");

    let mut ws = relay.connect_v2().await;
    let mut call_frame = next_non_heartbeat(&mut ws).await;
    while call_frame["type"] != "call" {
        call_frame = next_non_heartbeat(&mut ws).await;
    }
    write_frame(
        &mut ws,
        json!({
            "type": "result",
            "id": call_frame["id"],
            "result": {
                "status": "error",
                "code": "unknown_recipient",
                "retryable": false,
                "message": "no unique live recipient"
            }
        }),
    )
    .await;

    let mut notice = next_non_heartbeat(&mut ws).await;
    while notice["type"] != "notices" {
        notice = next_non_heartbeat(&mut ws).await;
    }
    assert_eq!(notice["type"], "notices");
    assert_eq!(notice["items"][0]["kind"], "dead_letter");
    assert_eq!(notice["items"][0]["reason"], "unknown recipient");

    // Also deliver a sender_record (e.g. held mail released by Alexander) and verify idempotent ack.
    let rec_key = Uuid::new_v4().hyphenated().to_string();
    let rec_frame = json!({
        "type": "sender_record",
        "key": rec_key,
        "to_chat": "alpha",
        "record": {
            "kind": "released",
            "id": Uuid::new_v4().hyphenated().to_string(),
            "recipient": "fprog-6f",
            "note": "released by Alexander"
        }
    });
    write_frame(&mut ws, rec_frame.clone()).await;
    assert_eq!(
        next_of_type(&mut ws, "outbound_ack").await["status"],
        "stored"
    );
    write_frame(&mut ws, rec_frame).await;
    assert_eq!(
        next_of_type(&mut ws, "outbound_ack").await["status"],
        "stored"
    );

    let msgs = payload(
        &relay
            .tool(&claude, "mail_read", json!({"chat": "alpha"}))
            .await,
    );
    let arr = msgs.as_array().unwrap();
    assert_eq!(arr.len(), 2);
    assert_eq!(arr[0]["kind"], "dead_letter");
    assert_eq!(arr[0]["dead"], "unknown recipient");
    assert_eq!(arr[1]["kind"], "released");
    assert_eq!(arr[1]["note"], "released by Alexander");
}

#[tokio::test]
async fn hop_limit_reply_to_local_asker_emits_cancel_request_and_held_skips_24h_timer() {
    let dir = std::env::temp_dir().join(format!("agents-relay-test-{}", Uuid::new_v4()));
    let db = dir.join("relay.sqlite");
    let relay = Relay::start(Some(&db), false).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let mut ws = relay.connect_v2().await;
    let _ = next_non_heartbeat(&mut ws).await; // initial hosted_roster on connect

    // Seed alpha inbox so outbound_deliver finds it.
    let _ = relay
        .tool(&claude, "mail_read", json!({"chat": "alpha"}))
        .await;
    let _ = next_non_heartbeat(&mut ws).await; // hosted_roster

    // Local asker sends a request at the last allowed hop to @cloud-alpha.
    let req_id = "0123456789abcdef0123456789abcdef";
    write_frame(
        &mut ws,
        json!({
            "type": "outbound_deliver",
            "key": Uuid::new_v4().hyphenated().to_string(),
            "sender": "fprog-6f",
            "to_chat": "alpha",
            "text": "ping at the last allowed hop",
            "thread": Uuid::new_v4().hyphenated().to_string(),
            "hop": HOP_LIMIT - 1,
            "request_reply": true,
            "request_id": req_id,
            "urgent": false,
            "in_reply_to": null,
            "released": null
        }),
    )
    .await;
    assert_eq!(next_non_heartbeat(&mut ws).await["type"], "outbound_ack");

    // Reply from @cloud-alpha reaches HOP_LIMIT: must error, push hop_limit notice AND cancel_request.
    let reply_res = relay
        .tool(
            &claude,
            "mail_reply",
            json!({
                "chat": "alpha",
                "reply_id": req_id,
                "text": "over-limit answer",
                "key": Uuid::new_v4().hyphenated().to_string()
            }),
        )
        .await;
    assert_eq!(reply_res["isError"], true);
    assert!(
        reply_res["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("hop limit: Alexander was told")
    );

    let mut saw_notice = false;
    let mut saw_cancel = false;
    for _ in 0..4 {
        let frame = next_non_heartbeat(&mut ws).await;
        match frame["type"].as_str() {
            Some("notices") => {
                assert_eq!(frame["items"][0]["kind"], "hop_limit");
                assert_eq!(frame["items"][0]["recipient"], "fprog-6f");
                saw_notice = true;
            }
            Some("cancel_request") => {
                assert_eq!(frame["request_id"], req_id);
                assert_eq!(frame["reason"], "hop limit");
                saw_cancel = true;
            }
            _ => {}
        }
        if saw_notice && saw_cancel {
            break;
        }
    }
    assert!(
        saw_notice && saw_cancel,
        "expected both notice and cancel_request"
    );

    // Reply to an unknown/pre-v2 local request omits thread/hop so agent-mail resolves them.
    let unknown_id = "fedcba9876543210fedcba9876543210";
    let mac_task = tokio::spawn(async move {
        let call = loop {
            let f = next_non_heartbeat(&mut ws).await;
            if f["type"] == "call" {
                break f;
            }
        };
        let args = &call["operation"]["arguments"];
        assert!(args.get("thread").is_none());
        assert!(args.get("hop").is_none());
        write_frame(
            &mut ws,
            json!({
                "type": "result",
                "id": call["id"],
                "result": {"status": "ok", "data": {"state": "delivered", "inReplyTo": unknown_id}}
            }),
        )
        .await;

        // Next call: direct send returning state "held" must NOT be recorded in relay requests.
        let held_call = loop {
            let f = next_non_heartbeat(&mut ws).await;
            if f["type"] == "call" {
                break f;
            }
        };
        write_frame(
            &mut ws,
            json!({
                "type": "result",
                "id": held_call["id"],
                "result": {"status": "ok", "data": {"state": "held", "requestID": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"}}
            }),
        )
        .await;
        ws
    });

    let unknown_res = relay
        .tool(
            &claude,
            "mail_reply",
            json!({
                "chat": "alpha",
                "reply_id": unknown_id,
                "text": "pre-v2 reply",
                "key": Uuid::new_v4().hyphenated().to_string()
            }),
        )
        .await;
    assert!(
        !unknown_res
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    );

    let held_res = relay
        .tool(
            &claude,
            "mail_send",
            json!({
                "chat": "alpha",
                "to": "@fprog-6f",
                "text": "held request",
                "request_reply": true,
                "key": Uuid::new_v4().hyphenated().to_string()
            }),
        )
        .await;
    assert!(
        !held_res
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false)
    );
    let _ws = mac_task.await.unwrap();

    // Open DB and confirm the held request was NOT added to the 24 h requests table.
    let conn = rusqlite::Connection::open(&db).unwrap();
    let count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM requests WHERE request_id = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        count, 0,
        "held request must not start relay 24 h timer before release"
    );
    drop(conn);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn chat_drift_guards_echo_chat_refuse_phantom_wait_catch_key_retry_and_report_counts() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let gemini = relay.authorize_token(GEMINI_CB).await;

    // First Gemini Web inbox sends a request to another hosted inbox: echoes chat, no drift note.
    let k1 = Uuid::new_v4().hyphenated().to_string();
    let r1 = payload(
        &relay
            .tool(
                &gemini,
                "mail_send",
                json!({
                    "chat": "neon-debugtrace-9r4m",
                    "to": "@cloud-opus-peer-1111",
                    "text": "check debug-trace",
                    "key": k1,
                    "request_reply": true
                }),
            )
            .await,
    );
    assert_eq!(r1["chat"], "neon-debugtrace-9r4m");
    assert!(r1.get("note").is_none());
    let req_id = r1["requestID"].as_str().unwrap().to_owned();

    // mail_roster exposes unreadCount and openRequests on hosted entries.
    let roster = payload(&relay.tool(&gemini, "mail_roster", json!({})).await);
    let hosted = roster["hosted"].as_array().unwrap();
    let asker_row = hosted
        .iter()
        .find(|row| row["name"] == "neon-debugtrace-9r4m")
        .unwrap();
    assert_eq!(asker_row["openRequests"], 1);
    assert_eq!(asker_row["unreadCount"], 0);
    let target_row = hosted
        .iter()
        .find(|row| row["name"] == "opus-peer-1111")
        .unwrap();
    assert_eq!(target_row["unreadCount"], 1);

    // Calling mail_wait on a drifted unknown name on the same platform fails immediately
    // without sleeping or creating a phantom inbox.
    let drifted_wait = timeout(
        Duration::from_secs(2),
        relay.tool(
            &gemini,
            "mail_wait",
            json!({"chat": "neon-skillcheck-8r3q", "seconds": 25}),
        ),
    )
    .await
    .expect("drifted mail_wait must reject immediately");
    assert_eq!(drifted_wait["isError"], true);
    let wait_err = text(&drifted_wait);
    assert!(
        wait_err.contains("unknown chat 'neon-skillcheck-8r3q'"),
        "{wait_err}"
    );
    assert!(wait_err.contains("neon-debugtrace-9r4m"), "{wait_err}");
    assert!(wait_err.contains("1 open request"), "{wait_err}");

    // Retrying the same key/target/text under a drifted name on the same platform names the
    // original chat and creates no phantom inbox.
    let drifted_retry = relay
        .tool(
            &gemini,
            "mail_send",
            json!({
                "chat": "neon-skillcheck-8r3q",
                "to": "@cloud-opus-peer-1111",
                "text": "check debug-trace",
                "key": k1,
                "request_reply": true
            }),
        )
        .await;
    assert_eq!(drifted_retry["isError"], true);
    assert!(
        text(&drifted_retry).contains("delivery key already used by chat 'neon-debugtrace-9r4m'"),
        "{}",
        text(&drifted_retry)
    );

    // A different platform probing the same key gets generic conflict, leaking no chat name.
    let cross_platform_retry = relay
        .tool(
            &claude,
            "mail_send",
            json!({
                "chat": "opus-probe-9999",
                "to": "@cloud-opus-peer-1111",
                "text": "check debug-trace",
                "key": k1
            }),
        )
        .await;
    assert_eq!(cross_platform_retry["isError"], true);
    assert_eq!(
        text(&cross_platform_retry),
        "delivery key already used for a different target or message"
    );

    // Confirm neither rejected call created a phantom inbox.
    let roster_after = payload(&relay.tool(&gemini, "mail_roster", json!({})).await);
    assert!(
        !roster_after["hosted"]
            .as_array()
            .unwrap()
            .iter()
            .any(|row| row["name"] == "neon-skillcheck-8r3q" || row["name"] == "opus-probe-9999")
    );

    // A genuinely new second chat on the same platform succeeds (non-blocking) and carries a note.
    let k2 = Uuid::new_v4().hyphenated().to_string();
    let r2 = payload(
        &relay
            .tool(
                &gemini,
                "mail_send",
                json!({
                    "chat": "neon-second-2222",
                    "to": "@cloud-opus-peer-1111",
                    "text": "separate tab",
                    "key": k2
                }),
            )
            .await,
    );
    assert_eq!(r2["chat"], "neon-second-2222");
    let note = r2["note"].as_str().expect("drift note on second new inbox");
    assert!(note.contains("neon-debugtrace-9r4m"), "{note}");

    // Follow-up send from that now-existing inbox does not repeat the creation note.
    let k3 = Uuid::new_v4().hyphenated().to_string();
    let r3 = payload(
        &relay
            .tool(
                &gemini,
                "mail_send",
                json!({
                    "chat": "neon-second-2222",
                    "to": "@cloud-opus-peer-1111",
                    "text": "follow-up",
                    "key": k3
                }),
            )
            .await,
    );
    assert_eq!(r3["chat"], "neon-second-2222");
    assert!(r3.get("note").is_none());

    // Another platform's fresh mail_wait is unaffected by gemini-web's active inboxes.
    let fresh_claude_wait = payload(
        &relay
            .tool(
                &claude,
                "mail_wait",
                json!({"chat": "opus-fresh-1234", "seconds": 1}),
            )
            .await,
    );
    assert_eq!(fresh_claude_wait, json!([]));

    // Replying closes the open request and increments unreadCount on the asker.
    let _ = payload(
        &relay
            .tool(&claude, "mail_read", json!({"chat": "opus-peer-1111"}))
            .await,
    );
    let reply_receipt = payload(
        &relay
            .tool(
                &claude,
                "mail_reply",
                json!({
                    "chat": "opus-peer-1111",
                    "reply_id": req_id,
                    "text": "confirmed",
                    "key": Uuid::new_v4().hyphenated().to_string()
                }),
            )
            .await,
    );
    assert_eq!(reply_receipt["chat"], "opus-peer-1111");
    let roster_final = payload(&relay.tool(&gemini, "mail_roster", json!({})).await);
    let asker_final = roster_final["hosted"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "neon-debugtrace-9r4m")
        .unwrap();
    assert_eq!(asker_final["openRequests"], 0);
    assert_eq!(asker_final["unreadCount"], 1);
}

/// A text over the 16,000-byte mail limit, with two- and three-byte characters on every line.
fn long_text(first_line: &str, at_least: usize) -> String {
    let mut text = format!("{first_line}\n");
    let mut n = 0;
    while text.len() < at_least {
        text.push_str(&format!("line {n} with \u{e4} and \u{2713}\n"));
        n += 1;
    }
    text
}

async fn next_of_type(ws: &mut Link, kind: &str) -> Value {
    loop {
        let frame = next_non_heartbeat(ws).await;
        if frame["type"] == kind {
            return frame;
        }
        assert_ne!(
            frame["type"], "call",
            "unexpected call while waiting for {kind}: {frame}"
        );
    }
}

/// Every slice of a blob through `mail_blob`, joined, and how many calls it took.
async fn read_blob(relay: &Relay, token: &str, chat: &str, sha256: &str) -> (String, usize) {
    let mut joined = String::new();
    let mut offset = 0_u64;
    let mut calls = 0;
    loop {
        let slice = payload(
            &relay
                .tool(
                    token,
                    "mail_blob",
                    json!({"chat": chat, "sha256": sha256, "offset": offset}),
                )
                .await,
        );
        calls += 1;
        assert_eq!(slice["offset"], offset);
        let part = slice["text"].as_str().unwrap();
        assert!(
            !part.is_empty() && part.len() <= BLOB_SLICE,
            "{}",
            part.len()
        );
        joined.push_str(part);
        match slice["nextOffset"].as_u64() {
            Some(next) => {
                assert_eq!(next, offset + part.len() as u64);
                offset = next;
            }
            None => {
                assert!(slice["nextOffset"].is_null());
                assert_eq!(slice["bytes"], joined.len());
                return (joined, calls);
            }
        }
    }
}

#[tokio::test]
async fn long_hosted_mail_carries_the_short_body_and_mail_blob_reads_it_in_slices() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let gemini = relay.authorize_token(GEMINI_CB).await;

    // 200,000 bytes: over the 128 KiB an MCP request could carry until 2026-12-11.
    let text = long_text("Spec for beta", 200_000);
    let spilled = spill(&text);
    let blob = json!({"sha256": spilled.sha256, "bytes": text.len()});
    let receipt = payload(
        &relay
            .tool(
                &claude,
                "mail_send",
                json!({"chat": "alpha", "to": "@cloud-beta", "text": text, "request_reply": true,
                       "key": Uuid::new_v4().hyphenated().to_string()}),
            )
            .await,
    );
    assert_eq!(receipt["state"], "parked");
    assert_eq!(receipt["blob"], blob);

    let inbox = payload(
        &relay
            .tool(&gemini, "mail_read", json!({"chat": "beta"}))
            .await,
    );
    assert_eq!(inbox[0]["text"], spilled.short);
    assert!(
        spilled
            .short
            .ends_with(&format!("agent-mail blob {}", spilled.sha256))
    );
    assert_eq!(inbox[0]["blob"], blob);

    let (joined, calls) = read_blob(&relay, &gemini, "beta", &spilled.sha256.to_uppercase()).await;
    assert_eq!(joined, text);
    assert!(calls >= text.len().div_ceil(BLOB_SLICE), "{calls}");
    // The sender's own chat reads it back too.
    let (own, _) = read_blob(&relay, &claude, "alpha", &spilled.sha256).await;
    assert_eq!(own, text);

    let unknown = relay
        .tool(
            &gemini,
            "mail_blob",
            json!({"chat": "beta", "sha256": "0".repeat(64)}),
        )
        .await;
    assert_eq!(unknown["isError"], true);
    assert!(text_of(&unknown).contains("holds no long message"));
    let malformed = relay
        .tool(
            &gemini,
            "mail_blob",
            json!({"chat": "beta", "sha256": "abc123"}),
        )
        .await;
    assert_eq!(malformed["isError"], true);
    assert!(text_of(&malformed).contains("64 hex digits"));
    let inside_a_character = (1..text.len())
        .find(|&i| !text.is_char_boundary(i))
        .unwrap();
    for offset in [inside_a_character, text.len()] {
        let bad = relay
            .tool(
                &gemini,
                "mail_blob",
                json!({"chat": "beta", "sha256": spilled.sha256, "offset": offset}),
            )
            .await;
        assert_eq!(bad["isError"], true, "{offset}");
        assert!(text_of(&bad).contains("is not the start of a slice"));
    }
    // Absent or null offset is the first slice.
    let first = payload(
        &relay
            .tool(
                &gemini,
                "mail_blob",
                json!({"chat": "beta", "sha256": spilled.sha256, "offset": null}),
            )
            .await,
    );
    assert_eq!(first["offset"], 0);
    // Only an inbox the caller's platform owns reads, as for mail_read: not a made-up name...
    let made_up = relay
        .tool(
            &gemini,
            "mail_blob",
            json!({"chat": "made-up-name", "sha256": spilled.sha256}),
        )
        .await;
    assert_eq!(made_up["isError"], true);
    assert!(text_of(&made_up).contains("has no inbox on the relay"));
    // ...and not an inbox bound to the other platform.
    let foreign = relay
        .tool(
            &claude,
            "mail_blob",
            json!({"chat": "beta", "sha256": spilled.sha256}),
        )
        .await;
    assert_eq!(foreign["isError"], true);

    // A long answer between hosted chats goes the same way.
    let answer = long_text("Answer for alpha", 20_000);
    let answered = spill(&answer);
    let reply = payload(
        &relay
            .tool(
                &gemini,
                "mail_reply",
                json!({"chat": "beta", "reply_id": inbox[0]["reply_id"], "text": answer,
                       "key": Uuid::new_v4().hyphenated().to_string()}),
            )
            .await,
    );
    assert_eq!(reply["state"], "parked");
    assert_eq!(reply["blob"]["sha256"], answered.sha256);
    let got = payload(
        &relay
            .tool(&claude, "mail_read", json!({"chat": "alpha"}))
            .await,
    );
    assert_eq!(got[0]["text"], answered.short);
    assert_eq!(got[0]["in_reply_to"], inbox[0]["reply_id"]);
    assert_eq!(
        read_blob(&relay, &claude, "alpha", &answered.sha256)
            .await
            .0,
        answer
    );

    // Over BLOB_MAX the relay refuses before anything is stored.
    let too_long = relay
        .tool(
            &claude,
            "mail_send",
            json!({"chat": "alpha", "to": "@cloud-beta", "text": "x".repeat(BLOB_MAX + 1),
                   "key": Uuid::new_v4().hyphenated().to_string()}),
        )
        .await;
    assert_eq!(too_long["isError"], true);
    assert_eq!(text_of(&too_long), "invalid mail address or message");
}

#[tokio::test]
async fn a_long_hosted_send_reaches_a_vitals_that_names_blob_max_and_an_older_one_is_refused() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let text = long_text("Plan for onboarding", 30_000);
    let spilled = spill(&text);

    // A Vitals from before 2026-12-11 names no blob_max and would refuse the call itself.
    let _old = relay.connect_v2_with(None).await;
    let refused = relay
        .tool(
            &claude,
            "mail_send",
            json!({"chat": "alpha", "to": "@onboarding", "text": text,
                   "key": Uuid::new_v4().hyphenated().to_string()}),
        )
        .await;
    assert_eq!(refused["isError"], true);
    assert!(
        text_of(&refused).starts_with(&format!(
            "message is {} UTF-8 bytes; the Mac's Vitals takes at most 16000 per mail",
            text.len()
        )),
        "{}",
        text_of(&refused)
    );
    let refused_all = relay
        .tool(
            &claude,
            "mail_send",
            json!({"chat": "alpha", "to": "all", "text": text,
                   "key": Uuid::new_v4().hyphenated().to_string()}),
        )
        .await;
    assert_eq!(refused_all["isError"], true);

    // A Vitals since 2026-12-11 names blob_max; the relay names its own in the hosted roster.
    let mut ws = relay.connect_v2_with(Some(BLOB_MAX)).await;
    let roster = next_of_type(&mut ws, "hosted_roster").await;
    assert_eq!(roster["blob_max"], BLOB_MAX);

    let key = Uuid::new_v4().hyphenated().to_string();
    let send = relay.tool(
        &claude,
        "mail_send",
        json!({"chat": "alpha", "to": "@onboarding", "text": text, "key": key}),
    );
    let mac = async {
        let call = next_of_type(&mut ws, "call").await;
        let args = &call["operation"]["arguments"];
        assert_eq!(args["text"], text);
        assert_eq!(args["key"], key);
        // agent-mail since 2026-12-11 spills it and names the blob in its receipt.
        write_frame(
            &mut ws,
            json!({"type": "result", "id": call["id"], "result": {"status": "ok", "data": {
                "id": key, "state": "delivered", "recipient": "onboarding",
                "acceptedByLocalInbox": ["onboarding"],
                "blob": {"sha256": spilled.sha256, "bytes": text.len()}
            }}}),
        )
        .await;
    };
    let (result, ()) = tokio::join!(send, mac);
    let receipt = payload(&result);
    assert_eq!(receipt["state"], "delivered");
    assert_eq!(receipt["blob"]["sha256"], spilled.sha256);
    // The relay kept the text too, so the sender can read back what it sent.
    let own = payload(
        &relay
            .tool(
                &claude,
                "mail_blob",
                json!({"chat": "alpha", "sha256": spilled.sha256}),
            )
            .await,
    );
    assert_eq!(own["text"], text);
    assert!(own["nextOffset"].is_null());

    // agent-mail at 008855e and older refuses a hosted sender's long text and advises mailing a
    // file path, which a hosted chat cannot do; the relay says what happened instead.
    let key = Uuid::new_v4().hyphenated().to_string();
    let send = relay.tool(
        &claude,
        "mail_send",
        json!({"chat": "alpha", "to": "@onboarding", "text": text, "key": key}),
    );
    let mac = async {
        let call = next_of_type(&mut ws, "call").await;
        let old_reason = format!(
            "message is {} UTF-8 bytes; limit is 16000 (put the long text in a file and mail its path)",
            text.len()
        );
        write_frame(
            &mut ws,
            json!({"type": "result", "id": call["id"], "result": {"status": "ok", "data": {
                "state": "refused", "recipient": "onboarding", "bytes": text.len(),
                "limit": 16_000, "reason": old_reason, "acceptedByLocalInbox": []
            }}}),
        )
        .await;
    };
    let (result, ()) = tokio::join!(send, mac);
    let refused = payload(&result);
    assert_eq!(refused["state"], "refused");
    assert_eq!(
        refused["reason"],
        format!(
            "too long for the Mac's agent-mail, which takes 16000 UTF-8 bytes per mail ({} sent)",
            text.len()
        )
    );
}

#[tokio::test]
async fn a_long_send_queued_offline_returns_to_its_sender_when_an_older_vitals_connects() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let text = long_text("Queued plan", 20_000);
    let queued = payload(
        &relay
            .tool(
                &claude,
                "mail_send",
                json!({"chat": "alpha", "to": "@onboarding", "text": text,
                       "key": Uuid::new_v4().hyphenated().to_string()}),
            )
            .await,
    );
    assert_eq!(queued["state"], "queuedForMac");
    assert_eq!(queued["blob"]["sha256"], spill(&text).sha256);

    let mut old = relay.connect_v2_with(None).await;
    let notices = next_of_type(&mut old, "notices").await;
    assert_eq!(notices["items"][0]["kind"], "dead_letter");
    assert_eq!(
        notices["items"][0]["reason"],
        "too long for the Mac's Vitals, which takes 16,000 UTF-8 bytes per mail"
    );
    let back = payload(
        &relay
            .tool(&claude, "mail_read", json!({"chat": "alpha"}))
            .await,
    );
    assert_eq!(back[0]["kind"], "dead_letter");
    assert_eq!(back[0]["id"], queued["id"]);
}

#[tokio::test]
async fn a_long_send_queued_offline_reaches_a_vitals_that_takes_it_or_returns_when_agent_mail_refuses()
 {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let text = long_text("Queued spec", 20_000);
    for _ in 0..2 {
        let queued = payload(
            &relay
                .tool(
                    &claude,
                    "mail_send",
                    json!({"chat": "alpha", "to": "@onboarding", "text": text,
                           "key": Uuid::new_v4().hyphenated().to_string()}),
                )
                .await,
        );
        assert_eq!(queued["state"], "queuedForMac");
    }

    let mut ws = relay.connect_v2_with(Some(BLOB_MAX)).await;
    let first = next_of_type(&mut ws, "call").await;
    let second = next_of_type(&mut ws, "call").await;
    for call in [&first, &second] {
        assert_eq!(call["operation"]["arguments"]["text"], text);
        assert_eq!(call["operation"]["arguments"]["queued"], true);
    }
    write_frame(
        &mut ws,
        json!({"type": "result", "id": first["id"], "result": {"status": "ok", "data": {
            "id": first["operation"]["arguments"]["key"], "state": "delivered",
            "recipient": "onboarding", "acceptedByLocalInbox": ["onboarding"]
        }}}),
    )
    .await;
    // agent-mail at 008855e and older answers a hosted sender's long text with a refusal that
    // advises mailing a file path; the sender was told queuedForMac, so it gets the message back
    // with the relay's own reason.
    let mac_reason = "message is 20020 UTF-8 bytes; limit is 16000 (put the long text in a file and mail its path)";
    let reason =
        "too long for the Mac's agent-mail, which takes 16000 UTF-8 bytes per mail (20020 sent)";
    write_frame(
        &mut ws,
        json!({"type": "result", "id": second["id"], "result": {"status": "ok", "data": {
            "state": "refused", "reason": mac_reason, "bytes": 20_020, "limit": 16_000,
            "acceptedByLocalInbox": []
        }}}),
    )
    .await;
    let notices = next_of_type(&mut ws, "notices").await;
    assert_eq!(notices["items"][0]["kind"], "dead_letter");
    assert_eq!(notices["items"][0]["reason"], reason);
    let back = payload(
        &relay
            .tool(&claude, "mail_read", json!({"chat": "alpha"}))
            .await,
    );
    assert_eq!(back.as_array().unwrap().len(), 1);
    assert_eq!(back[0]["dead"], reason);
    assert_eq!(back[0]["id"], second["operation"]["arguments"]["key"]);
}

#[tokio::test]
async fn outbound_deliver_with_a_blob_arrives_as_the_short_body_and_a_bad_blob_is_rejected() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let _ = payload(
        &relay
            .tool(&claude, "mail_read", json!({"chat": "alpha"}))
            .await,
    );
    let mut ws = relay.connect_v2_with(Some(BLOB_MAX)).await;
    let roster = next_of_type(&mut ws, "hosted_roster").await;
    assert_eq!(roster["blob_max"], BLOB_MAX);

    let text = long_text("From the Mac", 40_000);
    let spilled = spill(&text);
    let frame = |key: &str, blob: Value| {
        json!({
            "type": "outbound_deliver",
            "key": key,
            "sender": "fprog-6f",
            "to_chat": "alpha",
            "text": spilled.short,
            "thread": Uuid::new_v4().hyphenated().to_string(),
            "hop": 0,
            "blob": blob
        })
    };
    let key = Uuid::new_v4().hyphenated().to_string();
    write_frame(
        &mut ws,
        frame(&key, json!({"sha256": spilled.sha256, "text": text})),
    )
    .await;
    let ack = next_of_type(&mut ws, "outbound_ack").await;
    assert_eq!(
        (ack["key"].as_str(), ack["status"].as_str()),
        (Some(key.as_str()), Some("stored"))
    );

    let inbox = payload(
        &relay
            .tool(&claude, "mail_read", json!({"chat": "alpha"}))
            .await,
    );
    assert_eq!(inbox.as_array().unwrap().len(), 1);
    assert_eq!(inbox[0]["text"], spilled.short);
    assert_eq!(
        inbox[0]["blob"],
        json!({"sha256": spilled.sha256, "bytes": text.len()})
    );
    let (joined, calls) = read_blob(&relay, &claude, "alpha", &spilled.sha256).await;
    assert_eq!(joined, text);
    assert_eq!(calls, 2);

    // A short body without its blob passes only when the relay holds the text it names, as when
    // a chat forwards a short body it got; otherwise it goes back to its sender.
    let forwarded = Uuid::new_v4().hyphenated().to_string();
    let mut plain = frame(&forwarded, Value::Null);
    plain.as_object_mut().unwrap().remove("blob");
    write_frame(&mut ws, plain).await;
    let ack = next_of_type(&mut ws, "outbound_ack").await;
    assert_eq!(
        (ack["key"].as_str(), ack["status"].as_str()),
        (Some(forwarded.as_str()), Some("stored"))
    );
    let _ = payload(
        &relay
            .tool(&claude, "mail_read", json!({"chat": "alpha"}))
            .await,
    );
    let orphan = Uuid::new_v4().hyphenated().to_string();
    let other = spill(&long_text("Never sent along", 20_000));
    write_frame(
        &mut ws,
        json!({
            "type": "outbound_deliver",
            "key": orphan,
            "sender": "fprog-6f",
            "to_chat": "alpha",
            "text": other.short,
            "thread": Uuid::new_v4().hyphenated().to_string(),
            "hop": 0
        }),
    )
    .await;
    let ack = next_of_type(&mut ws, "outbound_ack").await;
    assert_eq!(ack["key"], orphan);
    assert_eq!(ack["status"], "rejected");
    assert_eq!(ack["error_code"], "missing_blob");
    assert!(ack["reason"].as_str().unwrap().contains(&other.sha256));
    assert_eq!(
        payload(
            &relay
                .tool(&claude, "mail_read", json!({"chat": "alpha"}))
                .await
        ),
        json!([])
    );

    // A hash that is not the text's: rejected, so agent-mail tells the sender, and nothing stored.
    let bad = Uuid::new_v4().hyphenated().to_string();
    write_frame(
        &mut ws,
        frame(&bad, json!({"sha256": spill("other").sha256, "text": text})),
    )
    .await;
    let ack = next_of_type(&mut ws, "outbound_ack").await;
    assert_eq!(ack["key"], bad);
    assert_eq!(ack["status"], "rejected");
    assert_eq!(ack["error_code"], "invalid_blob");
    assert_eq!(ack["reason"], "blob sha256 does not match its text");
    assert_eq!(
        payload(
            &relay
                .tool(&claude, "mail_read", json!({"chat": "alpha"}))
                .await
        ),
        json!([])
    );
}

#[tokio::test]
async fn v21_mail_cancel_and_replaces_enforce_ownership_and_cancel_on_mac() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let gemini = relay.authorize_token(GEMINI_CB).await;

    // 1. Offline send with request_reply, then mail_cancel drops pending_for_mac cleanly.
    let k1 = Uuid::new_v4().hyphenated().to_string();
    let r1 = payload(
        &relay
            .tool(
                &claude,
                "mail_send",
                json!({
                    "chat": "alpha",
                    "to": "@onboarding",
                    "text": "offline question",
                    "key": k1,
                    "request_reply": true
                }),
            )
            .await,
    );
    let req1 = r1["requestID"].as_str().unwrap().to_owned();

    // Another chat cannot cancel alpha's request.
    let denied = relay
        .tool(
            &gemini,
            "mail_cancel",
            json!({"chat": "beta", "request_id": req1}),
        )
        .await;
    assert_eq!(denied["isError"], true);
    assert!(text(&denied).contains("another chat"));

    // Owner cancels while Mac is offline -> dropped from pending queue, idempotent on repeat.
    let cancelled = payload(
        &relay
            .tool(
                &claude,
                "mail_cancel",
                json!({"chat": "alpha", "request_id": req1, "reason": "no longer needed"}),
            )
            .await,
    );
    assert_eq!(cancelled["cancelled"], true);
    assert_eq!(cancelled["reason"], "no longer needed");

    let repeat = payload(
        &relay
            .tool(
                &claude,
                "mail_cancel",
                json!({"chat": "alpha", "request_id": req1}),
            )
            .await,
    );
    assert_eq!(repeat["cancelled"], false);
    assert_eq!(repeat["state"], "alreadyClosed");

    // 2. Live send to Mac, then superseded by a second mail_send with `replaces`.
    let mut ws = relay.connect_v2().await;
    let initial_roster = next_of_type(&mut ws, "hosted_roster").await;
    assert_eq!(initial_roster["inboxes"][0]["unread_count"], 0);
    assert_eq!(initial_roster["inboxes"][0]["open_requests"], 0);

    let k2 = Uuid::new_v4().hyphenated().to_string();
    let send2 = relay.tool(
        &claude,
        "mail_send",
        json!({
            "chat": "alpha",
            "to": "@onboarding",
            "text": "v1 request",
            "key": k2,
            "request_reply": true
        }),
    );
    let mac2 = async {
        let call = next_of_type(&mut ws, "call").await;
        let req_id = call["operation"]["arguments"]["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        write_frame(
            &mut ws,
            json!({
                "type": "result",
                "id": call["id"],
                "result": {
                    "status": "ok",
                    "data": {
                        "id": k2,
                        "state": "delivered",
                        "recipient": "onboarding",
                        "requestID": req_id
                    }
                }
            }),
        )
        .await;
    };
    let (res2, ()) = tokio::join!(send2, mac2);
    let req2 = payload(&res2)["requestID"].as_str().unwrap().to_owned();

    // hosted_roster now mirrors open_requests: 1 to Vitals.
    let roster_open = next_of_type(&mut ws, "hosted_roster").await;
    assert_eq!(roster_open["inboxes"][0]["open_requests"], 1);

    // Supersede req2 with a new send using `replaces` (must NOT forward `replaces` to Mac).
    let k3 = Uuid::new_v4().hyphenated().to_string();
    let send3 = relay.tool(
        &claude,
        "mail_send",
        json!({
            "chat": "alpha",
            "to": "@onboarding",
            "text": "v2 replacement",
            "key": k3,
            "request_reply": true,
            "replaces": req2
        }),
    );
    let mac3 = async {
        let mut saw_cancel = false;
        let mut saw_call = false;
        while !(saw_cancel && saw_call) {
            let frame = next_non_heartbeat(&mut ws).await;
            match frame["type"].as_str() {
                Some("cancel_request") => {
                    assert_eq!(frame["request_id"], req2);
                    assert_eq!(frame["reason"], "superseded");
                    saw_cancel = true;
                }
                Some("call") => {
                    assert!(
                        frame["operation"]["arguments"].get("replaces").is_none(),
                        "replaces is relay-only and must not cross /link"
                    );
                    let req_id = frame["operation"]["arguments"]["request_id"]
                        .as_str()
                        .unwrap()
                        .to_owned();
                    write_frame(
                        &mut ws,
                        json!({
                            "type": "result",
                            "id": frame["id"],
                            "result": {
                                "status": "ok",
                                "data": {
                                    "id": k3,
                                    "state": "delivered",
                                    "recipient": "onboarding",
                                    "requestID": req_id
                                }
                            }
                        }),
                    )
                    .await;
                    saw_call = true;
                }
                _ => {}
            }
        }
    };
    let (res3, ()) = tokio::join!(send3, mac3);
    let r3 = payload(&res3);
    assert_eq!(r3["replaced"], req2);

    // 3. Hosted-to-hosted request cancelled removes unread mail from target inbox.
    let k4 = Uuid::new_v4().hyphenated().to_string();
    let h2h = payload(
        &relay
            .tool(
                &claude,
                "mail_send",
                json!({
                    "chat": "alpha",
                    "to": "@cloud-beta",
                    "text": "never mind me",
                    "key": k4,
                    "request_reply": true
                }),
            )
            .await,
    );
    let req4 = h2h["requestID"].as_str().unwrap().to_owned();
    let c4 = payload(
        &relay
            .tool(
                &claude,
                "mail_cancel",
                json!({"chat": "alpha", "request_id": req4}),
            )
            .await,
    );
    assert_eq!(c4["cancelled"], true);
    assert_eq!(
        payload(
            &relay
                .tool(&gemini, "mail_read", json!({"chat": "beta"}))
                .await
        ),
        json!([])
    );
}

#[tokio::test]
async fn v21_checklist_read_diet_filters_finished_omits_audit_and_compacts_update() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let open_id = Uuid::new_v4().hyphenated().to_string();
    let done_id = Uuid::new_v4().hyphenated().to_string();
    let item_id = Uuid::new_v4().hyphenated().to_string();

    let ws_url = relay.base.replacen("http://", "ws://", 1) + "/link";
    let mut req = ws_url.into_client_request().unwrap();
    req.headers_mut()
        .insert("authorization", format!("Bearer {LINK}").parse().unwrap());
    let (mut ws, _) = connect_async(req).await.unwrap();
    write_frame(
        &mut ws,
        json!({
            "type": "snapshot",
            "version": 2,
            "roster": [],
            "checklists": [
                {
                    "formatVersion": 1,
                    "id": open_id,
                    "title": "Open list",
                    "workspace": "/open",
                    "createdAt": "2026-12-20T01:00:00Z",
                    "updatedAt": "2026-12-20T02:00:00Z",
                    "finishedAt": null,
                    "revision": 2,
                    "items": [{"id": item_id, "text": "Task", "done": false, "forHuman": false}],
                    "audit": [
                        {"revision": 1, "date": "2026-12-20T01:00:00Z", "actor": {"name": "a", "human": false}, "action": "created"},
                        {"revision": 2, "date": "2026-12-20T02:00:00Z", "actor": {"name": "You", "human": true}, "action": "edited"}
                    ]
                },
                {
                    "formatVersion": 1,
                    "id": done_id,
                    "title": "Done list",
                    "workspace": "/done",
                    "createdAt": "2026-12-19T01:00:00Z",
                    "updatedAt": "2026-12-19T02:00:00Z",
                    "finishedAt": "2026-12-19T02:00:00Z",
                    "revision": 3,
                    "items": [{"id": Uuid::new_v4().hyphenated().to_string(), "text": "Done", "done": true, "forHuman": false}],
                    "audit": []
                }
            ]
        }),
    )
    .await;
    let _ = next_of_type(&mut ws, "hosted_roster").await;

    // Default list omits finished; include_finished returns both.
    let open_only = payload(&relay.tool(&claude, "checklist_show", json!({})).await);
    assert_eq!(open_only["data"].as_array().unwrap().len(), 1);
    assert_eq!(open_only["data"][0]["id"], open_id);

    let all_lists = payload(
        &relay
            .tool(&claude, "checklist_show", json!({"include_finished": true}))
            .await,
    );
    assert_eq!(all_lists["data"].as_array().unwrap().len(), 2);

    // Default single-list omits audit; include_audit includes it; checklist_changes still works.
    let single = payload(
        &relay
            .tool(&claude, "checklist_show", json!({"list": open_id}))
            .await,
    );
    assert!(single["data"].get("audit").is_none());
    assert_eq!(single["data"]["items"].as_array().unwrap().len(), 1);

    let with_audit = payload(
        &relay
            .tool(
                &claude,
                "checklist_show",
                json!({"list": open_id, "include_audit": true}),
            )
            .await,
    );
    assert_eq!(with_audit["data"]["audit"].as_array().unwrap().len(), 2);

    // Default checklist_update returns compact receipt while mirror keeps full checklist + audit.
    let new_item_id = Uuid::new_v4().hyphenated().to_string();
    let updated_full = json!({
        "formatVersion": 1,
        "id": open_id,
        "title": "Open list",
        "workspace": "/open",
        "createdAt": "2026-12-20T01:00:00Z",
        "updatedAt": "2026-12-20T02:05:00Z",
        "finishedAt": null,
        "revision": 3,
        "items": [
            {"id": item_id, "text": "Task", "done": false, "forHuman": false},
            {"id": new_item_id, "text": "Human: confirm", "done": false, "forHuman": true}
        ],
        "audit": [
            {"revision": 1, "date": "2026-12-20T01:00:00Z", "actor": {"name": "a", "human": false}, "action": "created"},
            {"revision": 2, "date": "2026-12-20T02:00:00Z", "actor": {"name": "You", "human": true}, "action": "edited"},
            {"revision": 3, "date": "2026-12-20T02:05:00Z", "actor": {"name": "cloud-alpha", "human": false}, "action": "added"}
        ]
    });
    let upd = relay.tool(
        &claude,
        "checklist_update",
        json!({"chat": "alpha", "list": open_id, "action": "add", "item": "Human: confirm"}),
    );
    let mac = async {
        let call = next_of_type(&mut ws, "call").await;
        write_frame(
            &mut ws,
            json!({
                "type": "result",
                "id": call["id"],
                "checklist": updated_full,
                "result": {"status": "ok", "data": updated_full}
            }),
        )
        .await;
    };
    let (res, ()) = tokio::join!(upd, mac);
    let compact = payload(&res);
    assert_eq!(
        compact,
        json!({
            "id": open_id,
            "revision": 3,
            "itemID": new_item_id,
            "done": false,
            "forHuman": true
        })
    );
    // Mirror still holds full audit after compact return.
    let mirrored = payload(
        &relay
            .tool(
                &claude,
                "checklist_show",
                json!({"list": open_id, "include_audit": true}),
            )
            .await,
    );
    assert_eq!(mirrored["data"]["revision"], 3);
    assert_eq!(mirrored["data"]["audit"].as_array().unwrap().len(), 3);
}

const LIST: &str = "0d0a2e9c-5f0b-4d53-9a35-8a1c1b0a7e11";
const ITEM: &str = "7f2b6a51-3c1e-4d2a-9b77-2d1f0c9e4a10";

/// The list as Vitals sends it back after a write, with `items` left on it.
fn list_after(revision: u64, items: Value) -> Value {
    json!({
        "formatVersion": 1, "id": LIST, "title": "Release", "workspace": "/work",
        "createdAt": "2026-12-21T20:00:00Z", "updatedAt": "2026-12-21T21:00:00Z",
        "finishedAt": null, "revision": revision, "items": items, "audit": []
    })
}

/// Calls checklist_update and answers it on the Mac link with `after`. Returns the operation the
/// Mac saw and the tool's result.
async fn update_through(
    relay: &Relay,
    ws: &mut Link,
    token: &str,
    arguments: Value,
    after: &Value,
) -> (Value, Value) {
    let mac = async {
        let call = next_of_type(ws, "call").await;
        write_frame(
            ws,
            json!({
                "type": "result", "id": call["id"], "checklist": after,
                "result": {"status": "ok", "data": after}
            }),
        )
        .await;
        call["operation"].clone()
    };
    let (result, operation) = tokio::join!(relay.tool(token, "checklist_update", arguments), mac);
    (operation, result)
}

#[tokio::test]
async fn a_web_chat_edits_and_removes_a_line_under_the_platform_of_its_sign_in() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let gemini = relay.authorize_token(GEMINI_CB).await;
    let mut ws = relay
        .connect_v2_naming(json!({"checklist_edit": true}))
        .await;
    let _ = next_of_type(&mut ws, "hosted_roster").await;

    let line = |done: bool| json!([{"id": ITEM, "text": "Human: tick me", "done": done, "forHuman": true}]);
    let edited =
        json!([{"id": ITEM, "text": "Human: tick me today", "done": false, "forHuman": true}]);
    for (token, chat, platform, forged) in [
        (&claude, "opus-7k2p", "claude.ai", "gemini-web"),
        (&gemini, "neon-7k2p", "gemini-web", "claude.ai"),
    ] {
        // Every action carries the platform of the token. What the caller claims about itself,
        // under the relay's field name or another, never reaches the Mac.
        for (action, item, wording, after) in [
            ("add", "Human: tick me", None, line(false)),
            ("check", ITEM, None, line(true)),
            ("uncheck", ITEM, None, line(false)),
            ("assign_human", ITEM, None, line(false)),
            ("assign_agents", ITEM, None, line(false)),
            ("edit", ITEM, Some("Human: tick me today"), edited.clone()),
            ("remove", ITEM, None, json!([])),
        ] {
            let mut sent = json!({"chat": chat, "list": LIST, "action": action, "item": item});
            if let Some(wording) = wording {
                sent["text"] = json!(wording);
            }
            let mut arrives = sent.clone();
            arrives["via"] = json!(platform);
            for claim in ["via", "platform", "Via"] {
                sent[claim] = json!(forged);
            }
            sent["human"] = json!(true);
            sent["actor"] = json!({"name": "You", "human": true});
            let (operation, result) =
                update_through(&relay, &mut ws, token, sent, &list_after(4, after)).await;
            assert_eq!(
                operation,
                json!({"name": "checklist_update", "arguments": arrives}),
                "{action}"
            );
            let receipt = payload(&result);
            if action == "remove" {
                assert_eq!(
                    receipt,
                    json!({"id": LIST, "revision": 4, "itemID": ITEM, "removed": true})
                );
            } else {
                assert_eq!(
                    receipt,
                    json!({"id": LIST, "revision": 4, "itemID": ITEM,
                           "done": action == "check", "forHuman": true}),
                    "{action}"
                );
            }
        }
    }

    // A caller that claims no platform is not asked for one: the token still decides.
    let (operation, result) = update_through(
        &relay,
        &mut ws,
        &gemini,
        json!({"chat": "neon-7k2p", "list": LIST, "action": "remove", "item": ITEM, "full": true}),
        &list_after(5, json!([])),
    )
    .await;
    assert_eq!(operation["arguments"]["via"], "gemini-web");
    assert_eq!(payload(&result), list_after(5, json!([])));
}

#[tokio::test]
async fn a_checklist_write_under_another_platforms_chat_name_is_refused() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let gemini = relay.authorize_token(GEMINI_CB).await;
    let mut ws = relay
        .connect_v2_naming(json!({"checklist_edit": true}))
        .await;
    let _ = next_of_type(&mut ws, "hosted_roster").await;
    let write = |chat: &str, action: &str| {
        let mut call = json!({"chat": chat, "list": LIST, "action": action, "item": ITEM});
        if action == "edit" {
            call["text"] = json!("changed");
        }
        call
    };

    // Mail binds a name to its platform, and so does a checklist write.
    let _ = payload(
        &relay
            .tool(&claude, "mail_read", json!({"chat": "by-mail"}))
            .await,
    );
    let after = list_after(2, json!([{"id": ITEM, "text": "x", "done": true}]));
    let (_, first) =
        update_through(&relay, &mut ws, &claude, write("by-write", "check"), &after).await;
    // The receipt says that this new name stands beside the chat's other inbox.
    let note = payload(&first)["note"].as_str().unwrap().to_owned();
    assert!(note.contains("by-mail"), "{note}");

    for chat in ["by-mail", "by-write"] {
        for action in ["check", "edit", "remove"] {
            let refused = relay
                .tool(&gemini, "checklist_update", write(chat, action))
                .await;
            assert_eq!(refused["isError"], true, "{chat} {action}");
            assert_eq!(
                text(&refused),
                format!(
                    "chat name '{chat}' is bound to platform 'claude.ai'; pick another chat name"
                )
            );
        }
    }
    let mail = relay
        .tool(&gemini, "mail_read", json!({"chat": "by-write"}))
        .await;
    assert_eq!(mail["isError"], true);

    // The refused calls never reached the Mac: the next call it sees is the owner's.
    let (operation, second) =
        update_through(&relay, &mut ws, &claude, write("by-write", "check"), &after).await;
    assert_eq!(operation["arguments"]["chat"], "by-write");
    assert_eq!(operation["arguments"]["via"], "claude.ai");
    assert!(payload(&second).get("note").is_none());
}

#[tokio::test]
async fn a_checklist_write_the_mac_refuses_leaves_the_guard_against_switched_names_on() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let mut ws = relay
        .connect_v2_naming(json!({"checklist_edit": true}))
        .await;
    let _ = next_of_type(&mut ws, "hosted_roster").await;
    let _ = payload(
        &relay
            .tool(&claude, "mail_read", json!({"chat": "first"}))
            .await,
    );
    let write = json!({"chat": "second", "list": LIST, "action": "remove", "item": ITEM});

    let mac = async {
        let call = next_of_type(&mut ws, "call").await;
        write_frame(
            &mut ws,
            json!({"type": "result", "id": call["id"],
                   "result": {"status": "error", "message": "The checklist item could not be found."}}),
        )
        .await;
    };
    let (failed, ()) = tokio::join!(relay.tool(&claude, "checklist_update", write.clone()), mac);
    assert_eq!(failed["isError"], true);
    assert_eq!(text(&failed), "The checklist item could not be found.");
    let wait = relay
        .tool(
            &claude,
            "mail_wait",
            json!({"chat": "second", "seconds": 1}),
        )
        .await;
    assert_eq!(wait["isError"], true, "{wait}");
    assert!(text(&wait).contains("unknown chat 'second'"));

    // The write that goes through names the other inbox in its receipt.
    let after = list_after(4, json!([]));
    let (_, done) = update_through(&relay, &mut ws, &claude, write, &after).await;
    let note = payload(&done)["note"].as_str().unwrap().to_owned();
    assert!(note.contains("first"), "{note}");
}

#[tokio::test]
async fn a_link_replaced_during_an_edit_says_the_change_may_have_been_made() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let mut ws = relay
        .connect_v2_naming(json!({"checklist_edit": true}))
        .await;
    let _ = next_of_type(&mut ws, "hosted_roster").await;
    let edit =
        json!({"chat": "alpha", "list": LIST, "action": "edit", "item": ITEM, "text": "new"});
    let replace = async {
        let _ = next_of_type(&mut ws, "call").await;
        // An older Vitals takes over while the first link is still open.
        relay.connect_v2().await
    };
    let (lost, mut older) = tokio::join!(
        relay.tool(&claude, "checklist_update", edit.clone()),
        replace
    );
    assert_eq!(lost["isError"], true);
    assert!(
        text(&lost).contains("may have been made"),
        "{}",
        text(&lost)
    );

    let refused = relay.tool(&claude, "checklist_update", edit).await;
    assert!(text(&refused).contains("too old"), "{}", text(&refused));
    let check = json!({"chat": "alpha", "list": LIST, "action": "check", "item": ITEM});
    let after = list_after(2, json!([{"id": ITEM, "text": "x", "done": true}]));
    let (operation, _) = update_through(&relay, &mut older, &claude, check, &after).await;
    assert_eq!(operation["arguments"]["action"], "check");
}

/// What `vitals mail-queue` prints, with mail text in every place a later Vitals could put it.
fn queue_from_mac() -> Value {
    let chat = |address: &str, also: &str| json!({"address": address, "also": also, "inbox": "claude:SECRET", "firstLine": "SECRET"});
    json!({
        "store": "/Users/SECRET/mail.sqlite", "testQueue": false, "mailText": "SECRET",
        "summary": "1 unread", "unread": 1, "unanswered": 0, "heldForYou": 0, "olderMailLeftOut": false,
        "groups": [{
            "id": "unread", "title": "Not read yet", "count": 1, "preview": "SECRET",
            "mails": [{
                "id": ITEM, "from": chat("@localWorker-35", "vitals-c2"), "to": chat("@cloud-07", "cloud-alpha"),
                "sentAt": "2026-12-26T01:00:00Z", "age": "7m ago", "tags": ["at the relay", "Request"],
                "state": "At the relay until @cloud-07 reads its mail.",
                "note": "SECRET", "body": "SECRET", "text": "SECRET", "preview": "SECRET"
            }]
        }],
        "atRelayOnly": [{
            "to": {"address": "@cloud-09", "inbox": "cloud:SECRET"}, "count": 2, "state": "2 more mails wait.",
            "body": "SECRET"
        }]
    })
}

#[tokio::test]
async fn a_web_chat_sees_the_mail_queue_and_no_mail_text() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let mut ws = relay.connect_v2_naming(json!({"mail_queue": true})).await;
    let mut ask = async |result: Value| {
        let mac = async {
            let call = next_of_type(&mut ws, "call").await;
            assert_eq!(
                call["operation"],
                json!({"name": "mail_queue", "arguments": {}})
            );
            write_frame(
                &mut ws,
                json!({"type": "result", "id": call["id"], "result": result}),
            )
            .await;
        };
        tokio::join!(relay.tool(&claude, "mail_queue", json!({})), mac).0
    };

    let answer = ask(json!({"status": "ok", "data": queue_from_mac()})).await;
    assert!(!text(&answer).contains("SECRET"), "{}", text(&answer));
    assert_eq!(
        payload(&answer),
        json!({
            "testQueue": false, "summary": "1 unread", "unread": 1, "unanswered": 0, "heldForYou": 0,
            "olderMailLeftOut": false,
            "groups": [{
                "id": "unread", "title": "Not read yet", "count": 1,
                "mails": [{
                    "id": ITEM,
                    "from": {"address": "@localWorker-35", "also": "vitals-c2"},
                    "to": {"address": "@cloud-07", "also": "cloud-alpha"},
                    "sentAt": "2026-12-26T01:00:00Z", "age": "7m ago", "tags": ["at the relay", "Request"],
                    "state": "At the relay until @cloud-07 reads its mail."
                }]
            }],
            "atRelayOnly": [{"to": {"address": "@cloud-09"}, "count": 2, "state": "2 more mails wait."}]
        })
    );

    let empty = json!({
        "testQueue": false, "summary": "Nothing waits", "unread": 0, "unanswered": 0, "heldForYou": 0,
        "olderMailLeftOut": false, "groups": [], "atRelayOnly": []
    });
    let answer = ask(json!({"status": "ok", "data": empty})).await;
    assert_eq!(payload(&answer), empty);

    // An answer in another form is an error that quotes nothing, and the link stays.
    let odd = ask(json!({"status": "ok", "data": {"summary": ["SECRET"]}})).await;
    assert_eq!(odd["isError"], true);
    assert!(!text(&odd).contains("SECRET"), "{}", text(&odd));
    let failed = ask(json!({"status": "error", "message": "The mail store was not read."})).await;
    assert_eq!(text(&failed), "The mail store was not read.");

    // Asking opens no inbox.
    let roster = payload(&relay.tool(&claude, "mail_roster", json!({})).await);
    assert_eq!(roster["hosted"], json!([]));
}

#[tokio::test]
async fn a_vitals_without_the_mail_queue_never_sees_the_call() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let offline = relay.tool(&claude, "mail_queue", json!({})).await;
    assert_eq!(text(&offline), "the Mac is offline");

    for snapshot in [json!({}), json!({"mail_queue": false})] {
        let mut ws = relay.connect_v2_naming(snapshot.clone()).await;
        let _ = next_of_type(&mut ws, "hosted_roster").await;
        let refused = relay.tool(&claude, "mail_queue", json!({})).await;
        assert_eq!(refused["isError"], true, "{snapshot}");
        assert!(text(&refused).contains("too old"), "{}", text(&refused));
        // The first call it sees is one it knows, on the same link.
        let list = list_after(2, json!([{"id": ITEM, "text": "x", "done": true}]));
        let check = json!({"chat": "alpha", "list": LIST, "action": "check", "item": ITEM});
        let (operation, _) = update_through(&relay, &mut ws, &claude, check, &list).await;
        assert_eq!(operation["name"], "checklist_update", "{snapshot}");
    }
}

#[tokio::test]
async fn a_vitals_without_checklist_edit_never_sees_edit_or_remove() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let edit =
        json!({"chat": "alpha", "list": LIST, "action": "edit", "item": ITEM, "text": "new"});
    let remove = json!({"chat": "alpha", "list": LIST, "action": "remove", "item": ITEM});
    let check = json!({"chat": "alpha", "list": LIST, "action": "check", "item": ITEM});
    let after = list_after(2, json!([{"id": ITEM, "text": "x", "done": true}]));

    let offline = relay.tool(&claude, "checklist_update", edit.clone()).await;
    assert_eq!(offline["isError"], true);
    assert_eq!(text(&offline), "the Mac is offline");

    // A new Vitals, then one that was rolled back: each connect counts for itself.
    for (snapshot, knows) in [
        (json!({}), false),
        (json!({"checklist_edit": false}), false),
        (json!({"checklist_edit": true}), true),
        (json!({"blob_max": BLOB_MAX}), false),
    ] {
        let mut ws = relay.connect_v2_naming(snapshot.clone()).await;
        let _ = next_of_type(&mut ws, "hosted_roster").await;
        for call in [&edit, &remove] {
            if knows {
                let (operation, _) =
                    update_through(&relay, &mut ws, &claude, call.clone(), &after).await;
                assert_eq!(operation["arguments"]["action"], call["action"]);
                continue;
            }
            let refused = relay.tool(&claude, "checklist_update", call.clone()).await;
            assert_eq!(refused["isError"], true, "{snapshot}");
            assert!(text(&refused).contains("too old"), "{}", text(&refused));
        }
        // The first call an older Vitals sees is one it knows, on the same link.
        let (operation, result) =
            update_through(&relay, &mut ws, &claude, check.clone(), &after).await;
        assert_eq!(operation["arguments"]["action"], "check", "{snapshot}");
        assert_eq!(payload(&result)["done"], true);
    }
}

#[tokio::test]
async fn text_goes_with_edit_only_and_a_bad_edit_never_reaches_the_mac() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let mut ws = relay
        .connect_v2_naming(json!({"checklist_edit": true}))
        .await;
    let _ = next_of_type(&mut ws, "hosted_roster").await;
    let call = |action: &str, item: &str, wording: Option<&str>| {
        let mut call = json!({"chat": "alpha", "list": LIST, "action": action, "item": item});
        if let Some(wording) = wording {
            call["text"] = json!(wording);
        }
        call
    };
    let too_long = "x".repeat(MAX_TEXT + 1);
    let only_edit = "text goes with edit only; add takes the wording in item";
    let bad_wording = "invalid checklist item text";
    for (arguments, error) in [
        (
            call("edit", ITEM, None),
            "edit needs text, the item's new wording",
        ),
        (call("edit", ITEM, Some(" \n")), bad_wording),
        (call("edit", ITEM, Some("a\0b")), bad_wording),
        (call("edit", ITEM, Some(&too_long)), bad_wording),
        (
            call("edit", "Human: old", Some("new")),
            "item must be a UUID",
        ),
        (call("remove", "Human: old", None), "item must be a UUID"),
        (call("add", "a line", Some("new")), only_edit),
        (call("check", ITEM, Some("new")), only_edit),
        (call("uncheck", ITEM, Some("new")), only_edit),
        (call("assign_human", ITEM, Some("new")), only_edit),
        (call("assign_agents", ITEM, Some("new")), only_edit),
        (call("remove", ITEM, Some("")), only_edit),
        (call("delete", ITEM, None), "invalid tool arguments"),
    ] {
        let refused = relay
            .tool(&claude, "checklist_update", arguments.clone())
            .await;
        assert_eq!(refused["isError"], true, "{arguments}");
        assert_eq!(text(&refused), error, "{}", arguments["action"]);
    }
    let longest = "x".repeat(MAX_TEXT);
    let after = list_after(3, json!([{"id": ITEM, "text": longest, "done": false}]));
    let (operation, _) = update_through(
        &relay,
        &mut ws,
        &claude,
        call("edit", ITEM, Some(&longest)),
        &after,
    )
    .await;
    assert_eq!(operation["arguments"]["text"], longest.as_str());
}

#[tokio::test]
async fn changes_and_history_name_the_platform_a_web_chat_wrote_from() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let mut list = list_after(3, json!([{"id": ITEM, "text": "x", "done": true}]));
    let event = |revision: u64, actor: Value| json!({"revision": revision, "date": "2026-12-21T21:00:00Z", "actor": actor, "action": "checked", "itemID": ITEM});
    let click = event(1, json!({"name": "You", "human": true}));
    let web = event(
        2,
        json!({"name": "cloud-neon-7k2p", "human": true, "via": "gemini-web"}),
    );
    let agent = event(3, json!({"name": "worker8", "human": false}));
    list["audit"] = json!([click, web, agent]);
    let mut ws = relay
        .connect_v2_naming(json!({"checklists": [list], "checklist_edit": true}))
        .await;
    let _ = next_of_type(&mut ws, "hosted_roster").await;

    let changes = payload(
        &relay
            .tool(
                &claude,
                "checklist_changes",
                json!({"list": LIST, "revision": 0}),
            )
            .await,
    );
    assert_eq!(changes["data"]["events"], json!([click, web]));
    let shown = payload(
        &relay
            .tool(
                &claude,
                "checklist_show",
                json!({"list": LIST, "include_audit": true}),
            )
            .await,
    );
    assert_eq!(shown["data"]["audit"], json!([click, web, agent]));
}

#[tokio::test]
async fn in_flight_cancel_requeues_cancellation_after_ok_and_never_resurrects_on_disconnect() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let mut ws = relay.connect_v2().await;
    let _ = next_of_type(&mut ws, "hosted_roster").await;

    // 1. Lost-cancel race: cancel arrives while Mac is still executing mail_send; when Mac later
    //    replies Ok, the relay re-emits cancel_request so Mac cancels the newly committed row.
    let k1 = Uuid::new_v4().hyphenated().to_string();
    let send1 = relay.tool(
        &claude,
        "mail_send",
        json!({
            "chat": "alpha",
            "to": "@onboarding",
            "text": "race send",
            "key": k1,
            "request_reply": true
        }),
    );
    let race = async {
        let call = next_of_type(&mut ws, "call").await;
        let req_id = call["operation"]["arguments"]["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let cancel_res = relay
            .tool(
                &claude,
                "mail_cancel",
                json!({"chat": "alpha", "request_id": req_id, "reason": "changed mind"}),
            )
            .await;
        assert_eq!(payload(&cancel_res)["cancelled"], true);

        let first_cancel = next_of_type(&mut ws, "cancel_request").await;
        assert_eq!(first_cancel["request_id"], req_id);
        assert_eq!(first_cancel["reason"], "changed mind");

        // Mac commits the send AFTER the first cancel frame already ran on 0 rows.
        write_frame(
            &mut ws,
            json!({
                "type": "result",
                "id": call["id"],
                "result": {
                    "status": "ok",
                    "data": {
                        "id": k1,
                        "state": "delivered",
                        "recipient": "onboarding",
                        "requestID": req_id
                    }
                }
            }),
        )
        .await;

        let second_cancel = next_of_type(&mut ws, "cancel_request").await;
        assert_eq!(second_cancel["request_id"], req_id);
        assert_eq!(second_cancel["reason"], "changed mind");
    };
    let (res1, ()) = tokio::join!(send1, race);
    assert_ne!(res1["isError"], true);

    // 2. No resurrection on disconnect: cancel while in flight, then drop the WebSocket before
    //    Mac answers; reconnecting must NOT drain the cancelled message from pending_for_mac.
    let k2 = Uuid::new_v4().hyphenated().to_string();
    let send2 = relay.tool(
        &claude,
        "mail_send",
        json!({
            "chat": "alpha",
            "to": "@onboarding",
            "text": "do not resurrect",
            "key": k2,
            "request_reply": true
        }),
    );
    let drop_it = async {
        let call = next_of_type(&mut ws, "call").await;
        let req_id = call["operation"]["arguments"]["request_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let cancel_res = relay
            .tool(
                &claude,
                "mail_cancel",
                json!({"chat": "alpha", "request_id": req_id, "reason": "stop"}),
            )
            .await;
        assert_eq!(payload(&cancel_res)["cancelled"], true);
        let _ = next_of_type(&mut ws, "cancel_request").await;
        drop(ws);
        req_id
    };
    let (res2, req_id2) = tokio::join!(send2, drop_it);
    assert_eq!(res2["isError"], true);
    assert_eq!(text(&res2), "request was cancelled while in flight");

    // Reconnect and verify exactly one cancel_request is re-sent (in case the Mac committed
    // before the link dropped) and no resurrected call arrives.
    let mut ws2 = relay.connect_v2().await;
    let reconnect_cancel = next_of_type(&mut ws2, "cancel_request").await;
    assert_eq!(reconnect_cancel["request_id"], req_id2);
    assert_eq!(reconnect_cancel["reason"], "stop");
    let unexpected = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        next_of_type(&mut ws2, "call"),
    )
    .await;
    assert!(
        unexpected.is_err(),
        "cancelled in-flight send must not be resurrected after reconnect"
    );
}

#[tokio::test]
async fn mail_reply_enforces_recipient_ownership_and_blocks_cancelled_hosted_fallthrough() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let gemini = relay.authorize_token(GEMINI_CB).await;
    let mut ws = relay.connect_v2().await;
    let _ = next_of_type(&mut ws, "hosted_roster").await;

    // alpha -> beta with request_reply=true
    let k1 = Uuid::new_v4().hyphenated().to_string();
    let send1 = relay
        .tool(
            &claude,
            "mail_send",
            json!({
                "chat": "alpha",
                "to": "@cloud-beta",
                "text": "question for beta",
                "key": k1,
                "request_reply": true
            }),
        )
        .await;
    let req1 = payload(&send1)["requestID"].as_str().unwrap().to_owned();

    // Unrelated chat gamma on another platform tries to hijack reply_id -> rejected!
    let hijack = relay
        .tool(
            &gemini,
            "mail_reply",
            json!({
                "chat": "gamma",
                "reply_id": req1,
                "text": "spoofed answer",
                "key": Uuid::new_v4().hyphenated().to_string()
            }),
        )
        .await;
    assert_eq!(hijack["isError"], true);
    assert_eq!(text(&hijack), "request was not addressed to this chat");

    // beta reads the message, then alpha cancels the request; beta's late reply must fail cleanly
    // without falling through to the Mac link.
    let read_beta = relay
        .tool(&claude, "mail_read", json!({"chat": "beta"}))
        .await;
    assert_eq!(payload(&read_beta).as_array().unwrap().len(), 1);
    let cancel = relay
        .tool(
            &claude,
            "mail_cancel",
            json!({"chat": "alpha", "request_id": req1}),
        )
        .await;
    assert_eq!(payload(&cancel)["cancelled"], true);

    let late_reply = relay
        .tool(
            &claude,
            "mail_reply",
            json!({
                "chat": "beta",
                "reply_id": req1,
                "text": "too late",
                "key": Uuid::new_v4().hyphenated().to_string()
            }),
        )
        .await;
    assert_eq!(late_reply["isError"], true);
    assert_eq!(text(&late_reply), "request expired or was cancelled");

    let unexpected = tokio::time::timeout(
        std::time::Duration::from_millis(200),
        next_of_type(&mut ws, "call"),
    )
    .await;
    assert!(
        unexpected.is_err(),
        "cancelled hosted->hosted reply must not fall through to Mac"
    );
}

#[tokio::test]
async fn replaces_survives_preflight_failure_and_broadcast_trims_target() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let mut ws = relay.connect_v2_naming(json!({"blob_max": 64})).await;
    let _ = next_of_type(&mut ws, "hosted_roster").await;

    // Open a hosted->hosted request req1.
    let send1 = relay
        .tool(
            &claude,
            "mail_send",
            json!({
                "chat": "alpha",
                "to": "@cloud-beta",
                "text": "original request",
                "key": Uuid::new_v4().hyphenated().to_string(),
                "request_reply": true
            }),
        )
        .await;
    let req1 = payload(&send1)["requestID"].as_str().unwrap().to_owned();

    // Attempt replacement that fails preflight (exceeds connected Vitals' text_max of 16,000 bytes).
    let failed_replace = relay
        .tool(
            &claude,
            "mail_send",
            json!({
                "chat": "alpha",
                "to": "@onboarding",
                "text": "x".repeat(20_000),
                "key": Uuid::new_v4().hyphenated().to_string(),
                "replaces": req1
            }),
        )
        .await;
    assert_eq!(failed_replace["isError"], true);

    // req1 must still be open (not prematurely cancelled by the failed replacement).
    let cancel_after = relay
        .tool(
            &claude,
            "mail_cancel",
            json!({"chat": "alpha", "request_id": req1}),
        )
        .await;
    assert_eq!(payload(&cancel_after)["cancelled"], true);

    // Broadcast with surrounding whitespace (" all ") must be trimmed to "all" on /link.
    let k_bcast = Uuid::new_v4().hyphenated().to_string();
    let send_bcast = relay.tool(
        &claude,
        "mail_send",
        json!({
            "chat": "alpha",
            "to": " all ",
            "text": "For all: trimmed broadcast",
            "key": k_bcast
        }),
    );
    let mac_bcast = async {
        let call = next_of_type(&mut ws, "call").await;
        assert_eq!(call["operation"]["arguments"]["to"], "all");
        write_frame(
            &mut ws,
            json!({
                "type": "result",
                "id": call["id"],
                "result": {
                    "status": "ok",
                    "data": { "id": k_bcast, "state": "delivered", "recipients": [] }
                }
            }),
        )
        .await;
    };
    let (res_bcast, ()) = tokio::join!(send_bcast, mac_bcast);
    assert_ne!(res_bcast["isError"], true);
}

const SECOND: &str = "1d0a2e9c-5f0b-4d53-9a35-8a1c1b0a7e22";
const THIRD: &str = "2d0a2e9c-5f0b-4d53-9a35-8a1c1b0a7e33";

fn list_called(id: &str, revision: u64) -> Value {
    let mut list = list_after(revision, json!([]));
    list["id"] = json!(id);
    list["finishedAt"] = json!("2026-12-21T22:00:00Z");
    list["audit"] = json!([{"revision": 1, "date": "2026-12-21T21:00:00Z", "actor": {"name": "You", "human": true}, "action": "created"}]);
    list
}

fn tagged(id: &str, revision: u64, tag: &str) -> Value {
    json!({"tag": tag, "checklist": list_called(id, revision)})
}

/// The lists the relay asks for, sorted.
async fn wanted(ws: &mut Link) -> Vec<String> {
    let frame = next_of_type(ws, "checklists_wanted").await;
    let mut ids: Vec<String> = serde_json::from_value(frame["ids"].clone()).unwrap();
    ids.sort();
    ids
}

/// ID and revision of every list a web chat sees, once the relay serves them.
async fn served(relay: &Relay, token: &str, revisions: &[(&str, u64)]) {
    let expected: Vec<_> = revisions
        .iter()
        .map(|(id, revision)| (id.to_string(), *revision))
        .collect();
    let mut last = Vec::new();
    for _ in 0..200 {
        let answer = relay
            .tool(token, "checklist_show", json!({"include_finished": true}))
            .await;
        if answer["isError"] != true {
            last = payload(&answer)["data"]
                .as_array()
                .unwrap()
                .iter()
                .map(|list| {
                    (
                        list["id"].as_str().unwrap().to_owned(),
                        list["revision"].as_u64().unwrap(),
                    )
                })
                .collect();
            last.sort();
            if last == expected {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("the relay serves {last:?}, not {expected:?}");
}

#[tokio::test]
async fn only_changed_checklists_travel_and_the_mirror_is_whole_after_each_break() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;

    // A relay without any list asks for all of them and serves none until the last one is here.
    let tags = json!({"checklist_tags": {LIST: "a1", SECOND: "b1"}});
    let mut ws = relay.connect_v2_naming(tags).await;
    assert_eq!(wanted(&mut ws).await, [LIST, SECOND]);
    let roster = next_of_type(&mut ws, "hosted_roster").await;
    assert_eq!(roster["checklist_changes"], true);
    write_frame(
        &mut ws,
        json!({"type": "checklist_changes", "set": [tagged(LIST, 4, "a1")]}),
    )
    .await;
    let early = relay.tool(&claude, "checklist_show", json!({})).await;
    assert_eq!(early["isError"], true);
    assert!(
        early["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("still sending its checklists")
    );
    write_frame(
        &mut ws,
        json!({"type": "checklist_changes", "set": [tagged(SECOND, 7, "b1")]}),
    )
    .await;
    served(&relay, &claude, &[(LIST, 4), (SECOND, 7)]).await;

    // One change is one list. The same frame twice changes nothing.
    let change = json!({"type": "checklist_changes", "set": [tagged(LIST, 5, "a2")]});
    write_frame(&mut ws, change.clone()).await;
    write_frame(&mut ws, change).await;
    write_frame(
        &mut ws,
        json!({"type": "checklist_changes", "set": [tagged(THIRD, 1, "c1")]}),
    )
    .await;
    served(&relay, &claude, &[(LIST, 5), (SECOND, 7), (THIRD, 1)]).await;

    // A web chat's write brings the list ahead of a frame that was already on its way.
    let call = json!({"chat": "alpha", "list": LIST, "action": "check", "item": ITEM});
    let _ = update_through(&relay, &mut ws, &claude, call, &list_called(LIST, 7)).await;
    write_frame(
        &mut ws,
        json!({"type": "checklist_changes", "set": [tagged(LIST, 6, "a6")]}),
    )
    .await;
    served(&relay, &claude, &[(LIST, 7), (SECOND, 7), (THIRD, 1)]).await;
    // The Mac's own frame with that write counts again, and so does a list put back to an older state.
    for (revision, tag) in [(7, "a7"), (5, "a2")] {
        write_frame(
            &mut ws,
            json!({"type": "checklist_changes", "set": [tagged(LIST, revision, tag)]}),
        )
        .await;
        served(
            &relay,
            &claude,
            &[(LIST, revision), (SECOND, 7), (THIRD, 1)],
        )
        .await;
    }
    let shown = payload(
        &relay
            .tool(
                &claude,
                "checklist_show",
                json!({"list": SECOND, "include_audit": true}),
            )
            .await,
    );
    assert_eq!(shown["data"]["audit"][0]["action"], "created");
    write_frame(
        &mut ws,
        json!({"type": "checklist_changes", "set": [], "removed": [THIRD]}),
    )
    .await;
    served(&relay, &claude, &[(LIST, 5), (SECOND, 7)]).await;

    // While the link was down one list changed, one was deleted and one is new.
    ws.close(None).await.unwrap();
    let tags = json!({"checklist_tags": {LIST: "a3", THIRD: "c2"}});
    let mut ws = relay.connect_v2_naming(tags).await;
    assert_eq!(wanted(&mut ws).await, [LIST, THIRD]);
    // The link breaks again halfway: what came stays, the rest is asked for once more.
    write_frame(
        &mut ws,
        json!({"type": "checklist_changes", "set": [tagged(THIRD, 2, "c2")]}),
    )
    .await;
    ws.close(None).await.unwrap();
    while ws.next().await.is_some_and(|frame| frame.is_ok()) {}
    let tags = json!({"checklist_tags": {LIST: "a3", THIRD: "c2"}});
    let mut ws = relay.connect_v2_naming(tags).await;
    assert_eq!(wanted(&mut ws).await, [LIST]);
    // A list that was put back to an older revision is taken as it is now.
    write_frame(
        &mut ws,
        json!({"type": "checklist_changes", "set": [tagged(LIST, 2, "a3")]}),
    )
    .await;
    served(&relay, &claude, &[(LIST, 2), (THIRD, 2)]).await;

    // Nothing changed: nothing is asked for, and the lists are served at once.
    ws.close(None).await.unwrap();
    let tags = json!({"checklist_tags": {LIST: "a3", THIRD: "c2"}});
    let mut ws = relay.connect_v2_naming(tags).await;
    assert_eq!(wanted(&mut ws).await, Vec::<String>::new());
    served(&relay, &claude, &[(LIST, 2), (THIRD, 2)]).await;

    // An older Vitals sends all its lists and no tags. They replace everything.
    let mut old = relay
        .connect_v2_naming(json!({"checklists": [list_called(SECOND, 9)]}))
        .await;
    let _ = next_of_type(&mut old, "hosted_roster").await;
    served(&relay, &claude, &[(SECOND, 9)]).await;
    write_frame(
        &mut old,
        json!({"type": "checklists", "checklists": [list_called(LIST, 6)]}),
    )
    .await;
    served(&relay, &claude, &[(LIST, 6)]).await;
    old.close(None).await.unwrap();
    // What came without a tag is not trusted on the next link.
    let mut ws = relay
        .connect_v2_naming(json!({"checklist_tags": {LIST: "a6"}}))
        .await;
    assert_eq!(wanted(&mut ws).await, [LIST]);
}

#[tokio::test]
async fn ask_sets_what_an_item_wants_of_alexander_and_the_overview_names_the_lists_sentence() {
    let relay = Relay::start(None, true).await;
    let claude = relay.authorize_token(CLAUDE_CB).await;
    let ask = |fields: Value| {
        let mut call = json!({"chat": "alpha", "list": LIST, "action": "ask", "item": ITEM});
        for (field, value) in fields.as_object().unwrap() {
            call[field] = value.clone();
        }
        call
    };
    let good = ask(
        json!({"short": "Click once", "why": "", "minutes": 2, "colour": "red", "blocks": [SECOND]}),
    );

    // A Vitals that doesn't know it never sees it.
    let mut old = relay
        .connect_v2_naming(json!({"checklist_edit": true}))
        .await;
    let _ = next_of_type(&mut old, "hosted_roster").await;
    let refused = relay.tool(&claude, "checklist_update", good.clone()).await;
    assert!(
        text(&refused).contains("too old for ask"),
        "{}",
        text(&refused)
    );

    let light = json!({"colour": "red", "by": "alpha", "at": "2026-12-27T15:00:00Z"});
    let item = json!({"id": ITEM, "text": "x", "done": false, "short": "Click once", "minutes": 2, "light": light, "blocks": [SECOND]});
    let mut after = list_after(2, json!([item]));
    after["short"] = json!("One click is missing");
    let mut ws = relay
        .connect_v2_naming(json!({"checklists": [after.clone()], "checklist_ask": true}))
        .await;
    let _ = next_of_type(&mut ws, "hosted_roster").await;
    for (bad, reason) in [
        (ask(json!({})), "at least one of"),
        (ask(json!({"minutes": 0})), "from 1"),
        (
            ask(json!({"short": "x", "text": "y"})),
            "text goes with edit only",
        ),
        (
            json!({"chat": "alpha", "list": LIST, "action": "check", "item": ITEM, "colour": "red"}),
            "go with ask only",
        ),
        (
            json!({"chat": "alpha", "list": LIST, "action": "ask", "item": "x", "short": "y"}),
            "UUID",
        ),
        (ask(json!({"colour": "blue"})), ""),
    ] {
        let refused = relay.tool(&claude, "checklist_update", bad.clone()).await;
        assert!(refused.to_string().contains(reason), "{bad}: {refused}");
        assert_ne!(refused["isError"], false, "{bad}: {refused}");
    }
    // The first call Vitals sees is the good one, with an empty text kept and nothing added.
    let (operation, result) = update_through(&relay, &mut ws, &claude, good, &after).await;
    assert_eq!(
        operation["arguments"],
        json!({"chat": "alpha", "list": LIST, "action": "ask", "item": ITEM, "via": "claude.ai",
            "short": "Click once", "why": "", "minutes": 2, "colour": "red", "blocks": [SECOND]})
    );
    assert_eq!(payload(&result)["itemID"], ITEM);

    // The fields of an item and of its list travel as Vitals sent them, and the overview has the list's.
    let shown = payload(
        &relay
            .tool(&claude, "checklist_show", json!({"list": LIST}))
            .await,
    );
    assert_eq!(shown["data"]["items"][0]["light"], light);
    assert_eq!(shown["data"]["items"][0]["blocks"], json!([SECOND]));
    let overview = payload(&relay.tool(&claude, "checklist_show", json!({})).await);
    assert_eq!(overview["data"][0]["short"], "One click is missing");
}
