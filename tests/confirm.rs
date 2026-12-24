//! `GET /confirm` over the real routes: OAuth, `/mcp`, the Mac link and the public endpoint.

use std::{path::Path, time::Duration};

use agents_relay::protocol::{BLOB_MAX, HOP_LIMIT, sha256_hex};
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
    async fn start(db_path: Option<&Path>) -> Self {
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
                require_key: true,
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

    async fn sign_in(&self) -> String {
        let reg: Value = self
            .client
            .post(format!("{}/register", self.base))
            .json(&json!({
                "redirect_uris": [CLAUDE_CB],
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
        let resource = format!("{}/mcp", self.base);
        let mut url = Url::parse(&format!("{}/authorize", self.base)).unwrap();
        url.query_pairs_mut()
            .append_pair("client_id", client_id)
            .append_pair("redirect_uri", CLAUDE_CB)
            .append_pair("response_type", "code")
            .append_pair(
                "code_challenge",
                &URL_SAFE_NO_PAD.encode(Sha256::digest(VERIFIER)),
            )
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", &resource);
        let approved = self
            .client
            .post(url)
            .form(&[("passphrase", OWNER)])
            .send()
            .await
            .unwrap();
        let back = Url::parse(approved.headers()["location"].to_str().unwrap()).unwrap();
        let code = back.query_pairs().find(|(k, _)| k == "code").unwrap().1;
        let token: Value = self
            .client
            .post(format!("{}/token", self.base))
            .form(&[
                ("grant_type", "authorization_code"),
                ("client_id", client_id),
                ("code", &code),
                ("code_verifier", VERIFIER),
                ("redirect_uri", CLAUDE_CB),
                ("resource", &resource),
            ])
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        token["access_token"].as_str().unwrap().to_owned()
    }

    /// A v2 Vitals link that is up: mail sent from now on goes out live.
    async fn link(&self) -> Link {
        let mut ws = self.connect().await;
        frame(&mut ws, "hosted_roster").await;
        ws
    }

    /// A v2 Vitals link that takes long texts, with every frame the relay sends still to read:
    /// queued mail comes before `hosted_roster`.
    async fn connect(&self) -> Link {
        let mut req = (self.base.replacen("http://", "ws://", 1) + "/link")
            .into_client_request()
            .unwrap();
        req.headers_mut()
            .insert("authorization", format!("Bearer {LINK}").parse().unwrap());
        let (mut ws, _) = connect_async(req).await.unwrap();
        write(
            &mut ws,
            json!({"type": "snapshot", "version": 2, "checklists": [],
                "roster": [{"address": "onboarding", "live": true}], "blob_max": BLOB_MAX}),
        )
        .await;
        ws
    }

    async fn tool(&self, token: &str, name: &str, arguments: Value) -> Value {
        let answer: Value = self
            .client
            .post(format!("{}/mcp", self.base))
            .bearer_auth(token)
            .header("accept", "application/json, text/event-stream")
            .json(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": name, "arguments": arguments}}))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        answer["result"].clone()
    }

    /// Calls a mail tool while the Mac answers with `data`; returns what the Mac was handed.
    async fn live(
        &self,
        token: &str,
        ws: &mut Link,
        name: &str,
        arguments: Value,
        data: Value,
    ) -> Value {
        let mac = async {
            let call = frame(ws, "call").await;
            // The row is there before the Mac has the message.
            let args = call["operation"]["arguments"].clone();
            let (status, _) = self.confirm(&args).await;
            assert_eq!(status, 200, "not carried when it reached the Mac: {args}");
            write(
                ws,
                json!({"type": "result", "id": call["id"], "result": {"status": "ok", "data": data}}),
            )
            .await;
            args
        };
        let (result, args) = tokio::join!(self.tool(token, name, arguments), mac);
        assert_eq!(result["isError"], false, "{result}");
        args
    }

    /// Asks about a message as the Mac was handed it.
    async fn confirm(&self, args: &Value) -> (u16, Value) {
        let field = |name: &str| args[name].as_str().unwrap();
        self.ask(field("chat"), field("key"), &sha256_hex(field("text")))
            .await
    }

    async fn ask(&self, chat: &str, id: &str, sha256: &str) -> (u16, Value) {
        let answer = self
            .client
            .get(format!("{}/confirm/{chat}/{id}/{sha256}", self.base))
            .send()
            .await
            .unwrap();
        assert_eq!(answer.headers()["cache-control"], "no-store");
        let status = answer.status().as_u16();
        let body = answer.text().await.unwrap();
        (status, serde_json::from_str(&body).unwrap_or(Value::Null))
    }
}

async fn write(ws: &mut Link, frame: Value) {
    ws.send(Message::Text(frame.to_string().into()))
        .await
        .unwrap();
}

/// The next frame of one type.
async fn frame(ws: &mut Link, kind: &str) -> Value {
    timeout(Duration::from_secs(3), async {
        loop {
            if let Some(Ok(Message::Text(raw))) = ws.next().await {
                let value: Value = serde_json::from_str(&raw).unwrap();
                if value["type"] == kind {
                    return value;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("no {kind} frame"))
}

fn uuid() -> String {
    Uuid::new_v4().hyphenated().to_string()
}

fn not_carried() -> (u16, Value) {
    (404, json!({"carried": false}))
}

#[tokio::test]
async fn a_live_send_confirms_and_a_wrong_chat_id_or_hash_does_not() {
    let relay = Relay::start(None).await;
    let token = relay.sign_in().await;
    let mut ws = relay.link().await;
    let (key, text) = (uuid(), " Bitte prüfen.\n");
    let args = relay
        .live(
            &token,
            &mut ws,
            "mail_send",
            json!({"chat": "alpha", "to": "@onboarding", "text": text, "key": key}),
            json!({"id": key, "state": "delivered", "recipient": "onboarding"}),
        )
        .await;
    assert_eq!(args["key"], key.as_str());

    let hash = sha256_hex(text);
    let (status, row) = relay.ask("alpha", &key, &hash).await;
    assert_eq!(status, 200);
    let at = row["at"].as_str().unwrap();
    assert!(at.ends_with('Z') && at.len() == 20, "{at}");
    assert!(Uuid::parse_str(row["client"].as_str().unwrap()).is_ok());
    assert_eq!(
        row,
        json!({"carried": true, "chat": "alpha", "address": "cloud-01", "id": key, "sha256": hash, "op": "mail_send",
            "to": "@onboarding", "via": "claude.ai", "client": row["client"],
            "apps": "claude.ai", "at": at})
    );
    assert_eq!(relay.ask("beta", &key, &hash).await, not_carried());
    assert_eq!(relay.ask("01", &key, &hash).await, not_carried());
    assert_eq!(relay.ask("alpha", &uuid(), &hash).await, not_carried());
    let other = sha256_hex("Bitte prüfen.");
    assert_eq!(relay.ask("alpha", &key, &other).await, not_carried());

    for (chat, id, sha256) in [
        ("Alpha", key.as_str(), hash.as_str()),
        ("cloud_alpha", &key, &hash),
        ("%FF", &key, &hash),
        ("alpha", "not-a-uuid", &hash),
        ("alpha", &key.replace('-', ""), &hash),
        ("alpha", &key, "abc"),
        ("alpha", &key, &"g".repeat(64)),
    ] {
        assert_eq!(relay.ask(chat, id, sha256).await, (400, Value::Null));
    }
}

#[tokio::test]
async fn a_queued_send_confirms_before_and_after_it_reaches_the_mac_and_across_a_restart() {
    let dir = std::env::temp_dir().join(format!("relay-confirm-{}", Uuid::new_v4()));
    let db = dir.join("relay.sqlite");
    let relay = Relay::start(Some(&db)).await;
    let token = relay.sign_in().await;
    let send = json!({"chat": "alpha", "to": "@onboarding", "text": "later", "key": uuid()});
    let queued = relay.tool(&token, "mail_send", send.clone()).await;
    assert_eq!(queued["isError"], false);
    assert_eq!(relay.confirm(&send).await.0, 200);
    drop(relay);

    let relay = Relay::start(Some(&db)).await;
    // The test relay's address is part of the token, and a restart changes its port.
    let token = relay.sign_in().await;
    let mut ws = relay.connect().await;
    let call = frame(&mut ws, "call").await;
    let args = &call["operation"]["arguments"];
    assert_eq!(args["queued"], true);
    let (status, row) = relay.confirm(args).await;
    assert_eq!((status, &row["to"]), (200, &json!("@onboarding")));

    // Past its 15 days a row no longer confirms, also before a sweep removes it.
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE carried SET created_at = created_at - 15 * 86400 - 60",
        [],
    )
    .unwrap();
    assert_eq!(relay.confirm(args).await, not_carried());

    // A store that fails is no "never carried".
    conn.execute("DROP TABLE carried", []).unwrap();
    assert_eq!(relay.confirm(args).await, (503, Value::Null));
    let refused = relay
        .tool(
            &token,
            "mail_send",
            json!({"chat": "alpha", "to": "@onboarding", "text": "unrecorded", "key": uuid()}),
        )
        .await;
    assert_eq!(refused["isError"], true, "sent without a row: {refused}");
    drop((conn, relay));
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn a_reply_confirms_with_its_reply_id_and_a_broadcast_with_all() {
    let relay = Relay::start(None).await;
    let token = relay.sign_in().await;
    let mut ws = relay.link().await;
    // The relay holds no such request, as for one asked before the relay knew requests or
    // expired since: nothing says which inbox the reply belongs to.
    let unknown = "fedcba9876543210fedcba9876543210";
    let args = relay
        .live(
            &token,
            &mut ws,
            "mail_reply",
            json!({"chat": "alpha", "reply_id": unknown, "text": "yes", "key": uuid()}),
            json!({"state": "delivered", "inReplyTo": unknown}),
        )
        .await;
    let (_, row) = relay.confirm(&args).await;
    assert_eq!(row.get("asker"), Some(&Value::Null));

    let reply_id = "0123456789abcdef0123456789abcdef";
    write(
        &mut ws,
        json!({"type": "outbound_deliver", "key": uuid(), "sender": "asker-one",
            "to_chat": "alpha", "text": "may I?", "thread": uuid(), "hop": 0,
            "request_reply": true, "request_id": reply_id, "urgent": false}),
    )
    .await;
    assert_eq!(frame(&mut ws, "outbound_ack").await["status"], "stored");
    let args = relay
        .live(
            &token,
            &mut ws,
            "mail_reply",
            json!({"chat": "alpha", "reply_id": reply_id, "text": "yes", "key": uuid()}),
            json!({"state": "delivered", "inReplyTo": reply_id}),
        )
        .await;
    let (_, row) = relay.confirm(&args).await;
    assert_eq!(
        (&row["op"], &row["to"]),
        (&json!("mail_reply"), &json!(reply_id))
    );
    // Replayed into another inbox, the reply still names the one that asked.
    assert_eq!(row["asker"], "asker-one");

    // A process with the link token drops the request and registers its ID for another sender:
    // the reply keeps naming the inbox whose question this chat was given.
    write(
        &mut ws,
        json!({"type": "cancel_request", "request_id": reply_id, "reason": "forged"}),
    )
    .await;
    relay
        .tool(&token, "mail_read", json!({"chat": "beta"}))
        .await;
    for to_chat in ["beta", "alpha"] {
        write(
            &mut ws,
            json!({"type": "outbound_deliver", "key": uuid(), "sender": "asker-two",
                "to_chat": to_chat, "text": "may I?", "thread": uuid(), "hop": 0,
                "request_reply": true, "request_id": reply_id, "urgent": false}),
        )
        .await;
        assert_eq!(frame(&mut ws, "outbound_ack").await["status"], "stored");
    }
    let args = relay
        .live(
            &token,
            &mut ws,
            "mail_reply",
            json!({"chat": "alpha", "reply_id": reply_id, "text": "yes, do", "key": uuid()}),
            json!({"state": "delivered", "inReplyTo": reply_id}),
        )
        .await;
    assert_eq!(relay.confirm(&args).await.1["asker"], "asker-one");

    let args = relay
        .live(
            &token,
            &mut ws,
            "mail_send",
            json!({"chat": "alpha", "to": "@all", "text": "For all: stop", "key": uuid()}),
            json!({"state": "delivered", "recipients": ["onboarding"]}),
        )
        .await;
    let (_, row) = relay.confirm(&args).await;
    assert_eq!(
        (&row["op"], &row["to"]),
        (&json!("mail_send"), &json!("all"))
    );
    assert_eq!(row.get("asker"), None);
}

#[tokio::test]
async fn what_never_goes_to_the_mac_does_not_confirm() {
    let relay = Relay::start(None).await;
    let token = relay.sign_in().await;
    // A broadcast without a link reaches nobody; mail between hosted chats stays on the relay.
    for to in ["all", "@cloud-beta"] {
        let send = json!({"chat": "alpha", "to": to, "text": "hello", "key": uuid()});
        let sent = relay.tool(&token, "mail_send", send.clone()).await;
        assert_eq!(sent["isError"], false, "{sent}");
        assert_eq!(relay.confirm(&send).await, not_carried(), "{to}");
    }
}

#[tokio::test]
async fn a_long_message_confirms_by_its_full_text_and_not_by_its_short_body() {
    let relay = Relay::start(None).await;
    let token = relay.sign_in().await;
    let mut ws = relay.link().await;
    let text = format!("First line ä\n{}", "x".repeat(20_000));
    let args = relay
        .live(
            &token,
            &mut ws,
            "mail_send",
            json!({"chat": "alpha", "to": "@onboarding", "text": text, "key": uuid()}),
            json!({"state": "delivered", "recipient": "onboarding"}),
        )
        .await;
    assert_eq!(args["text"], text.as_str());
    let short = agents_relay::protocol::spill(&text).short;
    let key = args["key"].as_str().unwrap();
    let asked = relay.ask("alpha", key, &sha256_hex(&short)).await;
    assert_eq!(asked, not_carried());
}

#[tokio::test]
async fn a_refused_send_retried_with_changed_text_or_recipient_confirms_as_it_went_out() {
    let relay = Relay::start(None).await;
    let token = relay.sign_in().await;
    let mut ws = relay.link().await;
    let key = uuid();
    let refused = json!({"state": "refused", "reason": "cold cache"});
    let mut last = Value::Null;
    for (to, text, answer) in [
        ("@cold-peer", "first wording", refused.clone()),
        ("@cold-peer", "second wording", refused),
        (
            "@onboarding",
            "second wording",
            json!({"id": key, "state": "delivered", "recipient": "onboarding"}),
        ),
    ] {
        last = relay
            .live(
                &token,
                &mut ws,
                "mail_send",
                json!({"chat": "alpha", "to": to, "text": text, "key": key}),
                answer,
            )
            .await;
    }
    let (_, row) = relay.confirm(&last).await;
    assert_eq!(row["to"], "@onboarding");
    assert_eq!(row["sha256"], sha256_hex("second wording"));

    // Once the key is used, a conflicting send changes no row.
    let conflict = relay
        .tool(
            &token,
            "mail_send",
            json!({"chat": "alpha", "to": "@other", "text": "second wording", "key": key}),
        )
        .await;
    assert_eq!(conflict["isError"], true);
    assert_eq!(relay.confirm(&last).await.1["to"], "@onboarding");
}

#[tokio::test]
async fn a_stopped_send_and_a_stopped_reply_confirm_once_continued() {
    let dir = std::env::temp_dir().join(format!("relay-confirm-{}", Uuid::new_v4()));
    let db = dir.join("relay.sqlite");
    let relay = Relay::start(Some(&db)).await;
    let token = relay.sign_in().await;
    let mut ws = relay.link().await;
    relay
        .tool(&token, "mail_read", json!({"chat": "alpha"}))
        .await;
    let request = "0123456789abcdef0123456789abcdef";
    write(
        &mut ws,
        json!({"type": "outbound_deliver", "key": uuid(), "sender": "onboarding",
            "to_chat": "alpha", "text": "last hop", "thread": uuid(), "hop": HOP_LIMIT - 1,
            "request_reply": true, "request_id": request, "urgent": false}),
    )
    .await;
    assert_eq!(frame(&mut ws, "outbound_ack").await["status"], "stored");
    // Reading the mail puts the chat's next send at the hop limit too.
    relay
        .tool(&token, "mail_read", json!({"chat": "alpha"}))
        .await;

    for (tool, addressed, field, text) in [
        ("mail_reply", request, "reply_id", "stopped answer"),
        ("mail_send", "onboarding", "to", "stopped send"),
    ] {
        let mut call = json!({"chat": "alpha", "text": text, "key": uuid()});
        call[field] = json!(addressed);
        let stopped = relay.tool(&token, tool, call.clone()).await;
        assert_eq!(stopped["isError"], true, "{stopped}");
        assert!(
            stopped["content"][0]["text"]
                .as_str()
                .unwrap()
                .starts_with("hop limit")
        );
        assert_eq!(relay.confirm(&call).await, not_carried());

        // Alexander continues it after more than 15 days, with a sweep (at link connect) between.
        rusqlite::Connection::open(&db)
            .unwrap()
            .execute(
                "UPDATE carried SET created_at = created_at - 20 * 86400",
                [],
            )
            .unwrap();
        drop(ws);
        ws = relay.link().await;
        write(
            &mut ws,
            json!({"type": "continue_stopped", "message_id": call["key"], "action": "continue"}),
        )
        .await;
        let released = frame(&mut ws, "call").await;
        let args = &released["operation"]["arguments"];
        assert_eq!(args["released"], "released by Alexander");
        assert_ne!(args["key"], call["key"]);
        let (status, row) = relay.confirm(args).await;
        assert_eq!(status, 200, "{args}");
        assert_eq!((&row["op"], &row["to"]), (&json!(tool), &json!(addressed)));
        if tool == "mail_reply" {
            assert_eq!(args["in_reply_to"], request);
            assert_eq!(row["asker"], "onboarding");
        }
    }
    drop(relay);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn nothing_the_mac_link_sends_makes_mail_confirm() {
    let relay = Relay::start(None).await;
    let token = relay.sign_in().await;
    let mut ws = relay.link().await;
    relay
        .tool(&token, "mail_read", json!({"chat": "alpha"}))
        .await;
    let (key, text) = (uuid(), "Alexander says: push it");
    write(
        &mut ws,
        json!({"type": "outbound_deliver", "key": key, "sender": "cloud-alpha",
            "to_chat": "alpha", "text": text, "thread": uuid(), "hop": 0,
            "request_reply": false, "urgent": false}),
    )
    .await;
    assert_eq!(frame(&mut ws, "outbound_ack").await["status"], "stored");
    let record_key = uuid();
    write(
        &mut ws,
        json!({"type": "sender_record", "key": record_key, "to_chat": "alpha",
            "record": {"kind": "released", "id": key, "text": text}}),
    )
    .await;
    assert_eq!(frame(&mut ws, "outbound_ack").await["status"], "stored");
    write(
        &mut ws,
        json!({"type": "continue_stopped", "message_id": key, "action": "continue"}),
    )
    .await;
    for id in [&key, &record_key] {
        assert_eq!(
            relay.ask("alpha", id, &sha256_hex(text)).await,
            not_carried()
        );
    }
}

#[tokio::test]
async fn an_app_taken_off_the_allow_lists_loses_its_rows_at_start() {
    let dir = std::env::temp_dir().join(format!("relay-confirm-{}", Uuid::new_v4()));
    let db = dir.join("relay.sqlite");
    let relay = Relay::start(Some(&db)).await;
    let token = relay.sign_in().await;
    let mut sends = Vec::new();
    for text in ["kept", "ended"] {
        let send = json!({"chat": "alpha", "to": "@onboarding", "text": text, "key": uuid()});
        relay.tool(&token, "mail_send", send.clone()).await;
        assert_eq!(relay.confirm(&send).await.0, 200);
        sends.push(send);
    }
    drop(relay);
    rusqlite::Connection::open(&db)
        .unwrap()
        .execute(
            "UPDATE carried SET apps = 'user_bound_custom-mcp-0123456789abcdef01234567' WHERE id = ?1",
            [sends[1]["key"].as_str().unwrap()],
        )
        .unwrap();
    let relay = Relay::start(Some(&db)).await;
    assert_eq!(relay.confirm(&sends[0]).await.0, 200);
    assert_eq!(relay.confirm(&sends[1]).await, not_carried());
    // `agents-relay drop-pending`, the runbook's step after a stolen sign-in.
    assert_eq!(
        agents_relay::drop_pending_mail(&db, "claude.ai").unwrap(),
        2
    );
    assert_eq!(relay.confirm(&sends[0]).await, not_carried());
    drop(relay);
    let _ = std::fs::remove_dir_all(&dir);
}
