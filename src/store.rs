use std::path::Path;

use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    oauth::Platform,
    protocol::{
        CARRIED_TTL_SECS, CHIEF, HOP_LIMIT, HOSTED_RECENCY_STEP_SECS, HostedInboxEntry,
        KEY_CONFLICT_ERROR, ORCHESTRATOR, OutboundAckStatus, OutboundBlob, PENDING_TTL_SECS,
        RELEASED_NOTE, REQUEST_TTL_SECS, RelayNotice, RetractStatus, Room, THREAD_IDLE_TTL_SECS,
        chat_name_error, hosted_number, hosted_target_chat, is_valid_chat_name, named_blob,
        normalize_target, order_giver, plain_giver, preview_line, spell_hosted,
    },
};

pub struct Store {
    conn: Connection,
}

#[derive(Debug, Clone)]
pub struct PendingMacItem {
    pub id: Uuid,
    pub chat: String,
    pub via: String,
    pub op_kind: String, // "send" | "reply"
    pub target: String,
    pub text: String,
    pub key: Uuid,
    pub thread: String,
    pub hop: u8,
    pub request_reply: bool,
    pub request_id: Option<String>,
    pub urgent: bool,
    pub wake_cold: bool,
    pub in_reply_to: Option<String>,
    pub released: Option<String>,
    /// The signed-in client that queued it (UUID) and its apps (`claude.ai` or Gemini app IDs,
    /// comma-separated); empty for mail queued before 2026-12-08 or released by Alexander. At
    /// start the relay drops mail whose apps are no longer all listed (`end_unlisted`).
    pub client: String,
    pub apps: String,
}

#[derive(Debug, Clone)]
pub struct OutboundInput {
    pub key: Uuid,
    pub sender: String,
    pub to_chat: String,
    pub text: String,
    pub thread: String,
    pub hop: u8,
    pub request_reply: bool,
    pub request_id: Option<String>,
    pub urgent: bool,
    pub in_reply_to: Option<String>,
    pub released: Option<String>,
    /// The full text when `text` is the short body of a long message.
    pub blob: Option<OutboundBlob>,
}

#[derive(Debug, Clone)]
pub struct OutboundAckResult {
    pub status: OutboundAckStatus,
    pub error_code: Option<String>,
    pub reason: Option<String>,
    pub wake_chat: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RequestInfo {
    pub asker_chat: String,
    pub asker_local: bool,
    pub target: String,
    pub target_local: bool,
    pub thread: String,
    pub hop: u8,
    pub preview: String,
}

#[derive(Debug, Clone)]
pub struct OpenLocalRequest {
    pub request_id: String,
    pub asker_chat: String,
    pub target: String,
    pub preview: String,
}

/// What the relay recorded about one hosted message it took for a local inbox (`carried`), so
/// agent-mail can ask whether mail that claims to come from a hosted chat came through here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carried {
    pub chat: String,
    /// The key the relay passes to the Mac for this message.
    pub id: Uuid,
    /// SHA-256 of the full text as passed to the Mac.
    pub sha256: String,
    pub via: String,
    pub client: String,
    pub apps: String,
    /// `mail_send` or `mail_reply`: the tool the chat called.
    pub op: &'static str,
    /// The address of a send, `all` for a broadcast, the reply ID for a reply.
    pub target: String,
    /// For a reply, the local inbox whose request it answers (`local_asker`): a reply ID names no
    /// recipient, so without it a genuine reply could be shown again in another inbox. `None`
    /// when the chat's inbox holds no such request.
    pub asker: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CancelOutcome {
    Cancelled { needs_mac_cancel: bool },
    AlreadyClosed,
}

#[derive(Debug, Clone)]
pub enum IdempotencyLookup {
    Miss,
    Hit(Value),
    Conflict,
    /// The delivery key was already used by another inbox on the same platform.
    OtherChat(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TouchOutcome {
    pub roster_changed: bool,
    pub created_new: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActivePlatformInbox {
    pub name: String,
    pub age_secs: i64,
    pub unread: i64,
    pub open_requests: i64,
}

#[derive(Debug, Clone)]
pub struct HostedRosterRow {
    pub entry: HostedInboxEntry,
    /// Who gave the chat its last order by mail, as an address without `@`; empty without one.
    pub works_for: String,
    pub last_call_ts: i64,
    pub unread_count: i64,
    pub open_requests: i64,
}

/// One platform's rules file as the Mac last sent it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MacRules {
    pub mirrored_at: String,
    pub sha256: String,
    pub text: String,
}

#[derive(Debug, Default)]
pub struct SweepOutcome {
    pub roster_changed: bool,
    pub wake_chats: Vec<String>,
    pub has_notices: bool,
    pub has_cancellations: bool,
    /// Steps that failed and are retried at the next sweep, for the log.
    pub failures: Vec<String>,
}

impl Store {
    pub fn open_memory() -> rusqlite::Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::init(conn)
    }

    pub fn open_path(path: &Path) -> rusqlite::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let conn = Connection::open(path)?;
        Self::init(conn)
    }

    fn init(conn: Connection) -> rusqlite::Result<Self> {
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "busy_timeout", 5000)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS inboxes (
                name TEXT PRIMARY KEY,
                via TEXT NOT NULL DEFAULT '',
                last_call_at INTEGER NOT NULL,
                current_thread TEXT NOT NULL DEFAULT '',
                current_hop INTEGER NOT NULL DEFAULT 0,
                current_thread_at INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS messages (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT NOT NULL UNIQUE,
                to_chat TEXT NOT NULL,
                kind TEXT NOT NULL,
                record_json TEXT NOT NULL,
                thread TEXT NOT NULL DEFAULT '',
                hop INTEGER NOT NULL DEFAULT 0,
                seen INTEGER NOT NULL DEFAULT 0,
                arrived_at INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_messages_inbox ON messages(to_chat, seen, seq);
            CREATE TABLE IF NOT EXISTS requests (
                request_id TEXT PRIMARY KEY,
                asker_chat TEXT NOT NULL,
                asker_local INTEGER NOT NULL DEFAULT 0,
                target TEXT NOT NULL,
                target_local INTEGER NOT NULL DEFAULT 0,
                thread TEXT NOT NULL,
                hop INTEGER NOT NULL,
                preview TEXT NOT NULL,
                arrived_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS pending_for_mac (
                seq INTEGER PRIMARY KEY AUTOINCREMENT,
                id TEXT NOT NULL UNIQUE,
                chat TEXT NOT NULL,
                via TEXT NOT NULL,
                op_kind TEXT NOT NULL,
                target TEXT NOT NULL,
                text TEXT NOT NULL,
                key_id TEXT NOT NULL,
                thread TEXT NOT NULL,
                hop INTEGER NOT NULL,
                request_reply INTEGER NOT NULL,
                request_id TEXT,
                urgent INTEGER NOT NULL,
                wake_cold INTEGER NOT NULL,
                in_reply_to TEXT,
                released TEXT,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS stopped (
                id TEXT PRIMARY KEY,
                chat TEXT NOT NULL,
                via TEXT NOT NULL,
                op_kind TEXT NOT NULL,
                target TEXT NOT NULL,
                text TEXT NOT NULL,
                key_id TEXT NOT NULL,
                request_id TEXT,
                in_reply_to TEXT,
                preview TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS deliveries (
                chat TEXT NOT NULL,
                key_id TEXT NOT NULL,
                target TEXT NOT NULL,
                digest TEXT NOT NULL,
                receipt_json TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                PRIMARY KEY (chat, key_id)
            );
            CREATE INDEX IF NOT EXISTS idx_deliveries_key ON deliveries(key_id);
            CREATE TABLE IF NOT EXISTS outbound_keys (
                key_id TEXT PRIMARY KEY,
                target TEXT NOT NULL,
                digest TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS retracted (
                key_id TEXT PRIMARY KEY,
                status TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS notices (
                notice_id TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                message_id TEXT NOT NULL,
                sender TEXT NOT NULL,
                via TEXT NOT NULL,
                recipient TEXT NOT NULL,
                reason TEXT,
                request_id TEXT,
                preview TEXT NOT NULL,
                created_at INTEGER NOT NULL,
                acked INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE IF NOT EXISTS cancellations (
                request_id TEXT PRIMARY KEY,
                reason TEXT NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS roster_mirror (
                id INTEGER PRIMARY KEY CHECK (id = 1),
                mirrored_at TEXT NOT NULL,
                peers_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS rules_mirror (
                platform TEXT PRIMARY KEY,
                mirrored_at TEXT NOT NULL,
                sha256 TEXT NOT NULL,
                text TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS sign_ins (
                client TEXT PRIMARY KEY,
                apps TEXT NOT NULL,
                platform TEXT NOT NULL,
                signed_in_at INTEGER NOT NULL,
                last_token_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS blobs (
                sha256 TEXT PRIMARY KEY,
                text TEXT NOT NULL,
                bytes INTEGER NOT NULL,
                created_at INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS carried (
                chat TEXT NOT NULL,
                id TEXT NOT NULL,
                sha256 TEXT NOT NULL,
                via TEXT NOT NULL,
                client TEXT NOT NULL,
                apps TEXT NOT NULL,
                op TEXT NOT NULL,
                target TEXT NOT NULL,
                asker TEXT,
                created_at INTEGER NOT NULL,
                PRIMARY KEY (chat, id, sha256)
            );
            -- Since 2026-12-24 a hosted chat has a number, which it is shown by. AUTOINCREMENT and
            -- rows that stay give none out twice; held = 0 is a chat whose inbox is gone.
            CREATE TABLE IF NOT EXISTS names (
                n INTEGER PRIMARY KEY AUTOINCREMENT,
                chat TEXT NOT NULL,
                role TEXT NOT NULL,
                boss TEXT NOT NULL DEFAULT '',
                since INTEGER NOT NULL,
                held INTEGER NOT NULL DEFAULT 1
            );
            CREATE UNIQUE INDEX IF NOT EXISTS idx_names_chat ON names(chat) WHERE held = 1;",
        )?;
        // Columns added on 2026-12-08: which client queued an item, which client used an inbox.
        for (table, column) in [
            ("pending_for_mac", "client"),
            ("pending_for_mac", "apps"),
            ("inboxes", "client"),
        ] {
            add_column(&conn, table, column, "TEXT NOT NULL DEFAULT ''")?;
        }
        // Columns added on 2026-12-21: the MCP protocol version a client last sent, and since when.
        add_column(&conn, "sign_ins", "protocol", "TEXT NOT NULL DEFAULT ''")?;
        add_column(
            &conn,
            "sign_ins",
            "protocol_since",
            "INTEGER NOT NULL DEFAULT 0",
        )?;
        // Added on 2026-12-21: the id a stopped message gets if Alexander continues it, chosen
        // when it stops (`record_stopped`). Empty for one stopped by an earlier build.
        add_column(&conn, "stopped", "release_id", "TEXT NOT NULL DEFAULT ''")?;
        // Added on 2026-12-25: client/app provenance on stopped rows for end_unlisted revocation,
        // and original send timestamp on carried rows so continued messages keep sender attribution.
        add_column(&conn, "stopped", "client", "TEXT NOT NULL DEFAULT ''")?;
        add_column(&conn, "stopped", "apps", "TEXT NOT NULL DEFAULT ''")?;
        add_column(&conn, "carried", "sent_at", "INTEGER NOT NULL DEFAULT 0")?;
        // The number of the inbox. A build without numbers leaves it at 0, also when it gives an
        // expired inbox to a new owner.
        add_column(&conn, "inboxes", "n", "INTEGER NOT NULL DEFAULT 0")?;
        let store = Self { conn };
        store.number_inboxes()?;
        Ok(store)
    }

    /// What a build without numbers left to do: on the first start, and after a rollback to one.
    fn number_inboxes(&self) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        // Numbers whose inbox is gone or has a new owner, first: that one gets no mail meant for the old.
        tx.execute(
            "UPDATE names SET held = 0 WHERE held = 1
                 AND NOT EXISTS (SELECT 1 FROM inboxes i WHERE i.name = chat AND i.n = names.n)",
            [],
        )?;
        // Such a build took `@cloud-07` for a chat called `07` and opened an inbox nobody can read.
        let strays = tx
            .prepare(
                "SELECT i.name, c.chat FROM inboxes i JOIN names c ON c.n = CAST(i.name AS INTEGER)
                 WHERE i.n = 0 AND i.via = '' AND i.name NOT GLOB '*[^0-9]*' AND c.held = 1
                   AND c.chat != i.name",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
        for (stray, chat) in strays {
            tx.execute(
                "UPDATE messages SET to_chat = ?2 WHERE to_chat = ?1",
                params![stray, chat],
            )?;
            for table in ["requests", "deliveries", "stopped"] {
                tx.execute(
                    &format!("UPDATE {table} SET target = ?2 WHERE target = ?1"),
                    params![format!("cloud-{stray}"), format!("cloud-{chat}")],
                )?;
            }
            clear_inbox(&tx, &stray)?;
        }
        let last: i64 = tx.query_row("SELECT COALESCE(MAX(n), 0) FROM names", [], |r| r.get(0))?;
        // One that no chat has used yet has no platform and no role.
        tx.execute_batch(
            "INSERT INTO names(chat, role, since)
                 SELECT name, CASE via WHEN '' THEN '' ELSE 'Chief' END, last_call_at FROM inboxes
                 WHERE n = 0 ORDER BY rowid;
             UPDATE inboxes SET n = (SELECT c.n FROM names c WHERE c.chat = name AND c.held = 1)
                 WHERE n = 0;",
        )?;
        // The orders that came before the number.
        let mail = tx
            .prepare(
                "SELECT m.to_chat, m.record_json FROM messages m
                 JOIN names c ON c.chat = m.to_chat AND c.held = 1
                 WHERE c.n > ?1 AND m.kind = 'message' ORDER BY m.seq",
            )?
            .query_map(params![last], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<Vec<(String, String)>>>()?;
        for (chat, raw) in mail {
            let record: Value = serde_json::from_str(&raw).unwrap_or_default();
            if record.get("in_reply_to").is_some_and(|id| !id.is_null()) {
                continue;
            }
            let long: Option<String> = tx
                .query_row(
                    "SELECT text FROM blobs WHERE sha256 = ?1",
                    params![record["blob"]["sha256"].as_str().unwrap_or_default()],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(text) = long.as_deref().or(record["text"].as_str()) {
                self.note_order(&chat, text);
            }
        }
        tx.commit()
    }

    /// The hosted chat an address names: `cloud-<chat>` its own, a number the one that has it now.
    /// `None` for an address on the Mac, an error for a number without a chat, which must not open
    /// an inbox under that number.
    pub fn hosted_chat(&self, to: &str) -> Result<Option<String>, String> {
        let nobody = || {
            format!(
                "no hosted chat has the address @{}; mail_roster lists the ones there are",
                normalize_target(to)
            )
        };
        let Some(n) = hosted_number(to) else {
            // `@cloud-cloud-07` names no chat, because no chat can call itself that.
            return match hosted_target_chat(to) {
                Some(chat) if chat_name_error(chat).is_some() => Err(nobody()),
                chat => Ok(chat.map(str::to_owned)),
            };
        };
        self.conn
            .query_row(
                "SELECT chat FROM names WHERE n = ?1 AND held = 1",
                params![n],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("store error: {e}"))?
            .map(Some)
            .ok_or_else(nobody)
    }

    /// `cloud-<chat>` for a number whose inbox is gone, if `chat` sent it mail under this key
    /// within the idempotency TTL: a retry gets the stored receipt then, too.
    pub fn sent_to_gone(&self, chat: &str, key: Uuid, to: &str, now: i64) -> Option<String> {
        self.conn
            .query_row(
                "SELECT d.target FROM names c JOIN deliveries d ON d.target = 'cloud-' || c.chat
                 WHERE c.n = ?1 AND d.chat = ?2 AND d.key_id = ?3 AND d.created_at >= ?4",
                params![
                    hosted_number(to)?,
                    chat,
                    key.hyphenated().to_string(),
                    now - PENDING_TTL_SECS
                ],
                |r| r.get(0),
            )
            .ok()
    }

    /// How a hosted chat is shown now, or was when its inbox went; `cloud-<chat>` for one the relay
    /// never had.
    #[cfg(test)]
    pub fn hosted_address(&self, chat: &str) -> String {
        self.hosted_address_at(chat, i64::MAX)
    }

    /// The same for the chat that had this name at a time: after 7 days without a call the name can
    /// pass to another one, with another number. The first owner's number, when it had none yet.
    pub fn hosted_address_at(&self, chat: &str, at: i64) -> String {
        self.conn
            .query_row(
                "SELECT n, role FROM names WHERE chat = ?1
                 ORDER BY since <= ?2 DESC, CASE WHEN since <= ?2 THEN -n ELSE n END LIMIT 1",
                params![chat, at],
                |row| Ok(spell_hosted(row.get(0)?, &row.get::<_, String>(1)?)),
            )
            .unwrap_or_else(|_| format!("cloud-{chat}"))
    }

    /// Who gave an order, as `names.boss` keeps it: a hosted chat by its number, which stays its own.
    fn boss_address(&self, boss: String) -> String {
        hosted_number(&boss)
            .and_then(|n| {
                self.conn
                    .query_row("SELECT role FROM names WHERE n = ?1", params![n], |r| {
                        Ok(spell_hosted(n, &r.get::<_, String>(0)?))
                    })
                    .ok()
            })
            .unwrap_or(boss)
    }

    /// Names the hosted chats in what a caller gets by their numbers. The relay normally stores
    /// `cloud-<chat>`, which stays the same when a role changes, and which `confirm_carried` and
    /// Vitals know a chat by; continued stopped mail is the exception and stores the original
    /// sender's number (`hosted_address_at`) directly so a later chat-name reuse cannot steal
    /// attribution, so already-numbered addresses are left unchanged here. A receipt also says
    /// how its own chat is shown.
    pub fn show_addresses(&self, value: &mut Value) {
        self.show_addresses_at(value, i64::MAX);
    }

    fn show_addresses_at(&self, value: &mut Value, at: i64) {
        let Some(record) = value.as_object_mut() else {
            for record in value.as_array_mut().into_iter().flatten() {
                self.show_addresses_at(record, at);
            }
            return;
        };
        for field in ["from", "recipient"] {
            if let Some(name) = record.get_mut(field)
                && let Some(chat) = name.as_str().and_then(hosted_target_chat)
                && hosted_number(name.as_str().unwrap_or_default()).is_none()
            {
                *name = json!(self.hosted_address_at(chat, at));
            }
        }
        if let Some(chat) = record.get("chat").and_then(Value::as_str) {
            let address = self.hosted_address_at(chat, at);
            record.insert("address".into(), json!(address));
        }
    }

    /// A chat got mail with an order. It stands below who gave it, and is an orchestrator if it has
    /// never called itself: then the order opened its inbox, and not Alexander. No hosted chat is a
    /// worker, and a chief stays one. An answer is no order, and neither is one that the text quotes.
    pub fn note_order(&self, chat: &str, text: &str) {
        let own = |line: &&str| !line.trim_start().starts_with('>');
        let text: Vec<&str> = text.split('\n').filter(own).collect();
        let Some(giver) = order_giver(&text.join("\n")) else {
            return;
        };
        let boss = match plain_giver(&giver) {
            None => String::new(),
            Some(giver) => match self.hosted_chat(&giver) {
                Ok(Some(boss)) if boss == chat => return,
                Ok(Some(boss)) => self
                    .conn
                    .query_row(
                        "SELECT n FROM names WHERE chat = ?1 AND held = 1",
                        params![boss],
                        |r| Ok(spell_hosted(r.get(0)?, "")),
                    )
                    .unwrap_or(giver),
                _ => giver,
            },
        };
        let _ = self.conn.execute(
            "UPDATE names SET boss = ?2, role = CASE role WHEN '' THEN ?3 ELSE role END
             WHERE chat = ?1 AND held = 1",
            params![chat, boss, ORCHESTRATOR],
        );
    }

    pub fn digest(text: &str) -> String {
        let hash = Sha256::digest(text.as_bytes());
        let mut out = String::with_capacity(64);
        for byte in hash {
            use std::fmt::Write;
            let _ = write!(&mut out, "{byte:02x}");
        }
        out
    }

    pub fn fmt_ts(ts: i64) -> String {
        DateTime::<Utc>::from_timestamp(ts, 0)
            .unwrap_or_else(Utc::now)
            .to_rfc3339_opts(SecondsFormat::Secs, true)
    }

    /// Verify whether `via` may use `chat` without creating or mutating any inbox row.
    pub fn check_inbox_access(&self, chat: &str, via: Platform, now: i64) -> Result<(), String> {
        let existing: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT via, last_call_at FROM inboxes WHERE name = ?1",
                params![chat],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| format!("store error: {e}"))?;

        let Some((owner, last)) = existing else {
            return Ok(());
        };
        if now - last > PENDING_TTL_SECS || owner.is_empty() {
            return Ok(());
        }
        if via.is_known() && owner == via.as_str() {
            return Ok(());
        }
        Err(format!(
            "chat name '{chat}' is bound to platform '{owner}'; pick another chat name"
        ))
    }

    /// Touch or bind a hosted chat inbox. Returns whether `hosted_roster` changed.
    /// Implements section 1.4 (A8): first non-`unknown` platform owns `chat` for 7 days.
    /// Calling with `unknown` on an unbound name leaves it unbound (`via = ''`).
    pub fn touch_inbox(&self, chat: &str, via: Platform, now: i64) -> Result<bool, String> {
        self.touch_inbox_status(chat, via, now)
            .map(|outcome| outcome.roster_changed)
    }

    /// Touch or bind a hosted chat inbox and report both roster change and whether a new inbox row
    /// was created (or reclaimed after expiry).
    pub fn touch_inbox_status(
        &self,
        chat: &str,
        via: Platform,
        now: i64,
    ) -> Result<TouchOutcome, String> {
        let existing: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT via, last_call_at FROM inboxes WHERE name = ?1",
                params![chat],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(|e| format!("store error: {e}"))?;

        let expired = existing
            .as_ref()
            .is_some_and(|(_, last)| now - *last > PENDING_TTL_SECS);

        let active = if expired { None } else { existing };
        if active.is_some() {
            // The chat calls by itself before any order reached it, so Alexander opened it.
            self.conn
                .execute(
                    "UPDATE names SET role = ?2 WHERE chat = ?1 AND held = 1 AND role = ''",
                    params![chat, CHIEF],
                )
                .map_err(|e| format!("store error: {e}"))?;
        }
        match active {
            None => {
                let bound = if via.is_known() { via.as_str() } else { "" };
                self.create_inbox(chat, bound, CHIEF, now, expired)
                    .map_err(|e| format!("store error: {e}"))?;
                Ok(TouchOutcome {
                    roster_changed: true,
                    created_new: true,
                })
            }
            Some((owner, last)) if owner.is_empty() => {
                let bound = if via.is_known() { via.as_str() } else { "" };
                self.conn
                    .execute(
                        "UPDATE inboxes SET via = ?2, last_call_at = ?3 WHERE name = ?1",
                        params![chat, bound, now],
                    )
                    .map_err(|e| format!("store error: {e}"))?;
                Ok(TouchOutcome {
                    roster_changed: !bound.is_empty() || new_recency_step(last, now),
                    created_new: false,
                })
            }
            Some((owner, last)) if via.is_known() && owner == via.as_str() => {
                self.conn
                    .execute(
                        "UPDATE inboxes SET last_call_at = ?2 WHERE name = ?1",
                        params![chat, now],
                    )
                    .map_err(|e| format!("store error: {e}"))?;
                Ok(TouchOutcome {
                    roster_changed: new_recency_step(last, now),
                    created_new: false,
                })
            }
            Some((owner, _)) => Err(format!(
                "chat name '{chat}' is bound to platform '{owner}'; pick another chat name"
            )),
        }
    }

    /// Other active inboxes on the same known platform that were used recently (within
    /// `THREAD_IDLE_TTL_SECS`) or currently hold unread messages or open requests.
    pub fn recent_platform_inboxes(
        &self,
        via: Platform,
        exclude_chat: &str,
        now: i64,
    ) -> Vec<ActivePlatformInbox> {
        if !via.is_known() {
            return Vec::new();
        }
        let ttl_cutoff = now - PENDING_TTL_SECS;
        let recent_cutoff = now - THREAD_IDLE_TTL_SECS;
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT i.name,
                    i.last_call_at,
                    (SELECT COUNT(*) FROM messages m WHERE m.to_chat = i.name AND m.seen = 0) AS unread,
                    (SELECT COUNT(*) FROM requests r WHERE r.asker_chat = i.name AND r.asker_local = 0) AS open_req
             FROM inboxes i
             WHERE i.name != ?1
               AND i.via = ?2
               AND i.last_call_at >= ?3
             ORDER BY i.last_call_at DESC, i.name ASC",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![exclude_chat, via.as_str(), ttl_cutoff], |row| {
            let name: String = row.get(0)?;
            let last_call_at: i64 = row.get(1)?;
            let unread: i64 = row.get(2)?;
            let open_requests: i64 = row.get(3)?;
            Ok((name, last_call_at, unread, open_requests))
        }) else {
            return Vec::new();
        };
        rows.flatten()
            .filter(|(_, last_call_at, unread, open_requests)| {
                *last_call_at >= recent_cutoff || *unread > 0 || *open_requests > 0
            })
            .take(5)
            .map(
                |(name, last_call_at, unread, open_requests)| ActivePlatformInbox {
                    name,
                    age_secs: (now - last_call_at).max(0),
                    unread,
                    open_requests,
                },
            )
            .collect()
    }

    pub fn ensure_recipient_inbox(&self, to_chat: &str, now: i64) -> Result<bool, String> {
        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT last_call_at FROM inboxes WHERE name = ?1",
                params![to_chat],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| format!("store error: {e}"))?;
        if exists.is_some_and(|last| now - last <= PENDING_TTL_SECS) {
            return Ok(false);
        }
        self.create_inbox(to_chat, "", "", now, exists.is_some())
            .map_err(|e| format!("store error: {e}"))?;
        Ok(true)
    }

    /// Create an inbox. With `reclaim`, the expired inbox of that name and its messages go in the
    /// same transaction, so a new owner never inherits mail (A8) and a failure changes nothing. It
    /// gets the next number, and a new owner another one than the last.
    fn create_inbox(
        &self,
        name: &str,
        via: &str,
        role: &str,
        now: i64,
        reclaim: bool,
    ) -> rusqlite::Result<()> {
        let tx = self.conn.unchecked_transaction()?;
        if reclaim {
            clear_inbox(&tx, name)?;
        }
        tx.execute(
            "INSERT INTO inboxes(name, via, last_call_at) VALUES (?1, ?2, ?3)",
            params![name, via, now],
        )?;
        tx.execute(
            "INSERT INTO names(chat, role, since) VALUES (?1, ?2, ?3)",
            params![name, role, now],
        )?;
        tx.execute(
            "UPDATE inboxes SET n = last_insert_rowid() WHERE name = ?1",
            params![name],
        )?;
        tx.commit()
    }

    pub fn inbox_exists(&self, chat: &str, now: i64) -> bool {
        self.conn
            .query_row(
                "SELECT last_call_at FROM inboxes WHERE name = ?1",
                params![chat],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .ok()
            .flatten()
            .is_some_and(|last| now - last <= PENDING_TTL_SECS)
    }

    pub fn hosted_roster_detailed(&self, now: i64) -> Vec<HostedRosterRow> {
        let cutoff = now - PENDING_TTL_SECS;
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT i.name,
                    i.via,
                    i.last_call_at,
                    (SELECT COUNT(*) FROM messages m WHERE m.to_chat = i.name AND m.seen = 0),
                    (SELECT COUNT(*) FROM requests r WHERE r.asker_chat = i.name AND r.asker_local = 0),
                    c.n, c.role, c.boss
             FROM inboxes i JOIN names c ON c.chat = i.name AND c.held = 1
             WHERE i.last_call_at >= ?1
             ORDER BY i.name",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![cutoff], |row| {
            let name: String = row.get(0)?;
            let via: String = row.get(1)?;
            let ts: i64 = row.get(2)?;
            let unread_count: i64 = row.get(3)?;
            let open_requests: i64 = row.get(4)?;
            let boss: String = row.get(7)?;
            Ok(HostedRosterRow {
                works_for: self.boss_address(boss),
                entry: HostedInboxEntry {
                    address: spell_hosted(row.get(5)?, &row.get::<_, String>(6)?),
                    name,
                    via: if via.is_empty() {
                        "unknown".into()
                    } else {
                        via
                    },
                    last_call_at: Self::fmt_ts(ts),
                    unread_count,
                    open_requests,
                },
                last_call_ts: ts,
                unread_count,
                open_requests,
            })
        }) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }

    pub fn save_mac_roster(&self, peers: &[Value], mirrored_at: &str) {
        let json = serde_json::to_string(peers).unwrap_or_else(|_| "[]".into());
        let _ = self.conn.execute(
            "INSERT INTO roster_mirror(id, mirrored_at, peers_json) VALUES (1, ?1, ?2)
             ON CONFLICT(id) DO UPDATE SET mirrored_at = excluded.mirrored_at, peers_json = excluded.peers_json",
            params![mirrored_at, json],
        );
    }

    pub fn load_mac_roster(&self) -> Option<(String, Vec<Value>)> {
        self.conn
            .query_row(
                "SELECT mirrored_at, peers_json FROM roster_mirror WHERE id = 1",
                [],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|(at, raw)| serde_json::from_str(&raw).ok().map(|peers| (at, peers)))
    }

    /// Keep one platform's rules file as the Mac sent it, with the SHA-256 of its bytes.
    pub fn save_mac_rules(&self, platform: &str, text: &str, mirrored_at: &str) {
        let sha256 = Self::digest(text);
        let _ = self.conn.execute(
            "INSERT INTO rules_mirror(platform, mirrored_at, sha256, text) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(platform) DO UPDATE SET mirrored_at = excluded.mirrored_at,
                 sha256 = excluded.sha256, text = excluded.text",
            params![platform, mirrored_at, sha256, text],
        );
    }

    /// Deletes every stored rules file; returns how many went.
    pub fn delete_mac_rules(&self) -> Result<usize, String> {
        self.conn
            .execute("DELETE FROM rules_mirror", [])
            .map_err(|e| format!("store error: {e}"))
    }

    pub fn load_mac_rules(&self, platform: &str) -> Option<MacRules> {
        self.conn
            .query_row(
                "SELECT mirrored_at, sha256, text FROM rules_mirror WHERE platform = ?1",
                params![platform],
                |row| {
                    Ok(MacRules {
                        mirrored_at: row.get(0)?,
                        sha256: row.get(1)?,
                        text: row.get(2)?,
                    })
                },
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Keeps a long message once under its SHA-256 (since 2026-12-11). Storing it again keeps
    /// the one row and moves its time forward, so it lives as long as its newest mail.
    pub fn save_blob(&self, sha256: &str, text: &str, now: i64) -> Result<(), String> {
        save_blob_in(&self.conn, sha256, text, now).map_err(|e| format!("store error: {e}"))
    }

    pub fn load_blob(&self, sha256: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT text FROM blobs WHERE sha256 = ?1",
                params![sha256],
                |row| row.get(0),
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Records a hosted message before it can reach the Mac. Only the handlers of an authenticated
    /// `mail_send` or `mail_reply` call this; no frame from the Mac link does. A retry of a
    /// refused send may name another recipient with the same key and text: the last one counts.
    pub fn record_carried(&self, row: &Carried, now: i64) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO carried(chat, id, sha256, via, client, apps, op, target, asker, created_at, sent_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)
                 ON CONFLICT(chat, id, sha256) DO UPDATE SET
                    via = excluded.via, client = excluded.client, apps = excluded.apps,
                    op = excluded.op, target = excluded.target, asker = excluded.asker,
                    created_at = excluded.created_at, sent_at = excluded.sent_at",
                params![
                    row.chat,
                    row.id.hyphenated().to_string(),
                    row.sha256,
                    row.via,
                    row.client,
                    row.apps,
                    row.op,
                    row.target,
                    row.asker,
                    now
                ],
            )
            .map(|_| ())
            .map_err(|e| format!("store error: {e}"))
    }

    /// True when `chat`'s inbox received a hosted-origin request under `reply_id` (so an expired
    /// or cancelled hosted->hosted request does not fall through to the Mac).
    pub fn has_hosted_asker(&self, chat: &str, reply_id: &str) -> bool {
        self.conn
            .query_row(
                "SELECT json_extract(record_json, '$.from') FROM messages
                 WHERE to_chat = ?1 AND kind = 'message'
                   AND json_extract(record_json, '$.reply_id') = ?2
                 ORDER BY seq LIMIT 1",
                params![chat, reply_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten()
            .is_some_and(|from| hosted_target_chat(&from).is_some())
    }

    /// The local sender of the first mail in `chat`'s inbox that asked for a reply under
    /// `reply_id`. Read from the mail the chat was given, not from `requests`: a frame on the Mac
    /// link can remove a request and register its ID again under another sender, but it can't
    /// remove or change a stored message.
    pub fn local_asker(&self, chat: &str, reply_id: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT json_extract(record_json, '$.from') FROM messages
                 WHERE to_chat = ?1 AND kind = 'message'
                   AND json_extract(record_json, '$.reply_id') = ?2
                 ORDER BY seq LIMIT 1",
                params![chat, reply_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .ok()
            .flatten()
            .flatten()
            .filter(|from| hosted_target_chat(from).is_none())
    }

    /// The `GET /confirm` answer for one message, or `None` when the relay never took it for the
    /// Mac or its row expired. A store failure is an error, not a "no".
    pub fn confirm_carried(
        &self,
        chat: &str,
        id: Uuid,
        sha256: &str,
        now: i64,
    ) -> Result<Option<Value>, String> {
        let id = id.hyphenated().to_string();
        self.conn
            .query_row(
                "SELECT op, target, via, client, apps, created_at, asker,
                        CASE WHEN sent_at > 0 THEN sent_at ELSE created_at END
                 FROM carried
                 WHERE chat = ?1 AND id = ?2 AND sha256 = ?3 AND created_at >= ?4",
                params![chat, id, sha256, now - CARRIED_TTL_SECS],
                |r| {
                    let op: String = r.get(0)?;
                    let sent_at: i64 = r.get(7)?;
                    let mut answer = json!({
                        "carried": true,
                        "address": self.hosted_address_at(chat, sent_at),
                        "chat": chat,
                        "id": id,
                        "sha256": sha256,
                        "op": op,
                        "to": r.get::<_, String>(1)?,
                        "via": r.get::<_, String>(2)?,
                        "client": r.get::<_, String>(3)?,
                        "apps": r.get::<_, String>(4)?,
                        "at": Self::fmt_ts(r.get(5)?),
                    });
                    if op == "mail_reply" {
                        answer["asker"] = json!(r.get::<_, Option<String>>(6)?);
                    }
                    Ok(answer)
                },
            )
            .optional()
            .map_err(|e| format!("store error: {e}"))
    }

    pub fn next_send_thread(&self, chat: &str, now: i64) -> (String, u8) {
        let row: Option<(String, i64, i64)> = self
            .conn
            .query_row(
                "SELECT current_thread, current_hop, current_thread_at FROM inboxes WHERE name = ?1",
                params![chat],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()
            .flatten();
        if let Some((thread, hop, at)) = row
            && !thread.is_empty()
            && now - at <= THREAD_IDLE_TTL_SECS
        {
            return (thread, (hop.max(0) as u8).saturating_add(1));
        }
        (Uuid::new_v4().hyphenated().to_string(), 0)
    }

    pub fn lookup_delivery(
        &self,
        chat: &str,
        via: Platform,
        key: Uuid,
        target: &str,
        digest: &str,
        now: i64,
    ) -> IdempotencyLookup {
        let key_s = key.hyphenated().to_string();
        let row: Option<(String, String, String, i64)> = self
            .conn
            .query_row(
                "SELECT target, digest, receipt_json, created_at FROM deliveries WHERE chat = ?1 AND key_id = ?2",
                params![chat, key_s],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .ok()
            .flatten();
        if let Some((saved_target, saved_digest, receipt_raw, created_at)) = row {
            if now - created_at > PENDING_TTL_SECS {
                let _ = self.conn.execute(
                    "DELETE FROM deliveries WHERE chat = ?1 AND key_id = ?2",
                    params![chat, key_s],
                );
                return IdempotencyLookup::Miss;
            }
            if saved_target != target || saved_digest != digest {
                return IdempotencyLookup::Conflict;
            }
            return match serde_json::from_str(&receipt_raw) {
                Ok(v) => IdempotencyLookup::Hit(v),
                Err(_) => IdempotencyLookup::Miss,
            };
        }

        // Catch a retry that kept the same key, target and text but drifted to a different chat name.
        let other: Option<(String, String, String, i64, Option<String>)> = self
            .conn
            .query_row(
                "SELECT d.chat, d.target, d.digest, d.created_at, i.via
                 FROM deliveries d
                 LEFT JOIN inboxes i ON i.name = d.chat
                 WHERE d.key_id = ?1 AND d.chat != ?2
                 LIMIT 1",
                params![key_s, chat],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .ok()
            .flatten();
        if let Some((other_chat, saved_target, saved_digest, created_at, other_via)) = other {
            if now - created_at > PENDING_TTL_SECS {
                let _ = self.conn.execute(
                    "DELETE FROM deliveries WHERE chat = ?1 AND key_id = ?2",
                    params![other_chat, key_s],
                );
            } else if saved_target == target
                && saved_digest == digest
                && via.is_known()
                && other_via.as_deref() == Some(via.as_str())
            {
                return IdempotencyLookup::OtherChat(other_chat);
            } else {
                return IdempotencyLookup::Conflict;
            }
        }
        IdempotencyLookup::Miss
    }

    pub fn save_delivery(
        &self,
        chat: &str,
        key: Uuid,
        target: &str,
        digest: &str,
        receipt: &Value,
        now: i64,
    ) {
        let key_s = key.hyphenated().to_string();
        let raw = serde_json::to_string(receipt).unwrap_or_else(|_| "{}".into());
        let _ = self.conn.execute(
            "INSERT OR IGNORE INTO deliveries(chat, key_id, target, digest, receipt_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![chat, key_s, target, digest, raw, now],
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_message(
        &self,
        id: Uuid,
        to_chat: &str,
        kind: &str,
        record: &Value,
        thread: &str,
        hop: u8,
        arrived_at: i64,
    ) -> Result<bool, String> {
        self.insert_message_with_blob(id, to_chat, kind, record, thread, hop, arrived_at, None)
    }

    /// Persists an optional long-message blob and the message row in one transaction so a key
    /// conflict never leaves an orphaned blob behind.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_message_with_blob(
        &self,
        id: Uuid,
        to_chat: &str,
        kind: &str,
        record: &Value,
        thread: &str,
        hop: u8,
        arrived_at: i64,
        blob: Option<(&str, &str)>,
    ) -> Result<bool, String> {
        let raw = serde_json::to_string(record).map_err(|e| e.to_string())?;
        let store_err = |e: rusqlite::Error| format!("store error: {e}");
        let tx = self.conn.unchecked_transaction().map_err(store_err)?;
        let inserted = tx
            .execute(
                "INSERT OR IGNORE INTO messages(id, to_chat, kind, record_json, thread, hop, seen, arrived_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7)",
                params![id.hyphenated().to_string(), to_chat, kind, raw, thread, i64::from(hop), arrived_at],
            )
            .map_err(store_err)?;
        if inserted != 1 {
            return Ok(false);
        }
        if let Some((sha256, full_text)) = blob {
            save_blob_in(&tx, sha256, full_text, arrived_at).map_err(store_err)?;
        }
        tx.commit().map_err(store_err)?;
        Ok(true)
    }

    /// Pop unread records for `chat` in arrival order, updating `current_thread` and
    /// `current_hop` solely from `kind == 'message'` rows (highest hop, tie-breaker latest seq).
    /// One pickup takes at most `ANSWER_ROWS` records and `ANSWER_BYTES`, unless it is `unlimited`.
    /// The rest stays unread, and a last record of kind `more` counts it.
    pub fn pop_messages(&self, chat: &str, now: i64, unlimited: bool) -> Vec<Value> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT seq, kind, record_json, thread, hop, arrived_at FROM messages
             WHERE to_chat = ?1 AND seen = 0 ORDER BY seq ASC",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(params![chat], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
            ))
        }) else {
            return Vec::new();
        };
        let mut records = Vec::new();
        let mut max_seq: Option<i64> = None;
        let mut best_thread: Option<(i64, i64, String)> = None; // (hop, seq, thread)
        let mut room = Room::new(unlimited);
        let mut left = 0;
        for row in rows.flatten() {
            let (seq, kind, raw, thread, hop, arrived_at) = row;
            if left > 0 || !room.takes(raw.len()) {
                left += 1;
                continue;
            }
            max_seq = Some(max_seq.map_or(seq, |prev| prev.max(seq)));
            if kind == "message"
                && !thread.is_empty()
                && best_thread
                    .as_ref()
                    .is_none_or(|(bh, bs, _)| hop > *bh || (hop == *bh && seq > *bs))
            {
                best_thread = Some((hop, seq, thread));
            }
            if let Ok(mut val) = serde_json::from_str::<Value>(&raw) {
                self.show_addresses_at(&mut val, arrived_at);
                records.push(val);
            }
        }
        if let Some(last) = max_seq {
            let _ = self.conn.execute(
                "UPDATE messages SET seen = 1 WHERE to_chat = ?1 AND seen = 0 AND seq <= ?2",
                params![chat, last],
            );
        }
        if let Some((hop, _, thread)) = best_thread {
            let _ = self.conn.execute(
                "UPDATE inboxes SET current_thread = ?2, current_hop = ?3, current_thread_at = ?4 WHERE name = ?1",
                params![chat, thread, hop, now],
            );
        }
        if left > 0 {
            records.push(json!({
                "kind": "more",
                "unread": left,
                "text": format!(
                    "{left} more unread. They stay in your inbox: call mail_read again for the next ones."
                ),
            }));
        }
        records
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_request(
        &self,
        request_id: &str,
        asker_chat: &str,
        asker_local: bool,
        target: &str,
        target_local: bool,
        thread: &str,
        hop: u8,
        text: &str,
        arrived_at: i64,
    ) {
        let _ = self.conn.execute(
            "INSERT OR IGNORE INTO requests(request_id, asker_chat, asker_local, target, target_local, thread, hop, preview, arrived_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                request_id,
                asker_chat,
                i64::from(asker_local),
                target,
                i64::from(target_local),
                thread,
                i64::from(hop),
                preview_line(text),
                arrived_at
            ],
        );
    }

    pub fn lookup_request(&self, request_id: &str) -> Option<RequestInfo> {
        self.conn
            .query_row(
                "SELECT asker_chat, asker_local, target, target_local, thread, hop, preview FROM requests WHERE request_id = ?1",
                params![request_id],
                |r| {
                    Ok(RequestInfo {
                        asker_chat: r.get(0)?,
                        asker_local: r.get::<_, i64>(1)? != 0,
                        target: r.get(2)?,
                        target_local: r.get::<_, i64>(3)? != 0,
                        thread: r.get(4)?,
                        hop: r.get::<_, i64>(5)?.max(0) as u8,
                        preview: r.get(6)?,
                    })
                },
            )
            .optional()
            .ok()
            .flatten()
    }

    /// Read-only ownership check for `replaces` before committing supersession.
    pub fn check_request_owner(&self, chat: &str, request_id: &str) -> Result<(), String> {
        let store_err = |e: rusqlite::Error| format!("store error: {e}");
        let req_row: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT asker_chat, asker_local FROM requests WHERE request_id = ?1",
                params![request_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(store_err)?;
        if let Some((ref asker_chat, asker_local)) = req_row
            && (asker_local != 0 || asker_chat != chat)
        {
            return Err("request belongs to another chat".into());
        }
        let pending_owner: Option<String> = self
            .conn
            .query_row(
                "SELECT chat FROM pending_for_mac WHERE request_id = ?1 LIMIT 1",
                params![request_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(store_err)?;
        if let Some(ref owner) = pending_owner
            && owner != chat
        {
            return Err("request belongs to another chat".into());
        }
        Ok(())
    }

    pub fn close_request(&self, request_id: &str) {
        let _ = self.conn.execute(
            "DELETE FROM requests WHERE request_id = ?1",
            params![request_id],
        );
    }

    pub fn list_open_local_requests(&self) -> Vec<OpenLocalRequest> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT request_id, asker_chat, target, preview
             FROM requests
             WHERE asker_local = 0 AND target_local = 1
             ORDER BY arrived_at ASC, request_id ASC",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |r| {
            Ok(OpenLocalRequest {
                request_id: r.get(0)?,
                asker_chat: r.get(1)?,
                target: r.get(2)?,
                preview: r.get(3)?,
            })
        }) else {
            return Vec::new();
        };
        rows.flatten().collect()
    }

    /// Cancel an open hosted request or queued Mac send owned by `chat`. Rejects requests owned
    /// by another chat; returns `AlreadyClosed` if the request is no longer open.
    pub fn cancel_owned_request(
        &self,
        chat: &str,
        request_id: &str,
        reason: &str,
        now: i64,
        in_flight_on_mac: bool,
    ) -> Result<CancelOutcome, String> {
        let store_err = |e: rusqlite::Error| format!("store error: {e}");
        let req_row: Option<(String, i64, String, i64)> = self
            .conn
            .query_row(
                "SELECT asker_chat, asker_local, target, target_local
                 FROM requests WHERE request_id = ?1",
                params![request_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()
            .map_err(store_err)?;
        if let Some((ref asker_chat, asker_local, _, _)) = req_row
            && (asker_local != 0 || asker_chat != chat)
        {
            return Err("request belongs to another chat".into());
        }

        let pending_owner: Option<String> = self
            .conn
            .query_row(
                "SELECT chat FROM pending_for_mac WHERE request_id = ?1 LIMIT 1",
                params![request_id],
                |r| r.get(0),
            )
            .optional()
            .map_err(store_err)?;
        if let Some(ref owner) = pending_owner
            && owner != chat
        {
            return Err("request belongs to another chat".into());
        }

        if req_row.is_none() && pending_owner.is_none() && !in_flight_on_mac {
            return Ok(CancelOutcome::AlreadyClosed);
        }

        let target_local = req_row.as_ref().is_some_and(|(_, _, _, local)| *local != 0);
        let hosted_dest = req_row
            .as_ref()
            .filter(|(_, _, _, local)| *local == 0)
            .and_then(|(_, _, target, _)| hosted_target_chat(target))
            .map(str::to_owned);
        let needs_mac_cancel = target_local || in_flight_on_mac;

        let tx = self.conn.unchecked_transaction().map_err(store_err)?;
        tx.execute(
            "DELETE FROM pending_for_mac WHERE request_id = ?1 AND chat = ?2",
            params![request_id, chat],
        )
        .map_err(store_err)?;
        tx.execute(
            "DELETE FROM requests WHERE request_id = ?1 AND asker_chat = ?2 AND asker_local = 0",
            params![request_id, chat],
        )
        .map_err(store_err)?;
        if let Some(dest_chat) = hosted_dest {
            let matching_seqs: Vec<i64> = {
                let mut stmt = tx
                    .prepare(
                        "SELECT seq, record_json FROM messages
                         WHERE to_chat = ?1 AND seen = 0 AND kind = 'message'",
                    )
                    .map_err(store_err)?;
                let rows = stmt
                    .query_map(params![&dest_chat], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })
                    .map_err(store_err)?;
                rows.flatten()
                    .filter(|(_, raw)| {
                        serde_json::from_str::<Value>(raw)
                            .ok()
                            .and_then(|v| {
                                v.get("reply_id")
                                    .and_then(Value::as_str)
                                    .map(|id| id == request_id)
                            })
                            .unwrap_or(false)
                    })
                    .map(|(seq, _)| seq)
                    .collect()
            };
            for seq in matching_seqs {
                tx.execute("DELETE FROM messages WHERE seq = ?1", params![seq])
                    .map_err(store_err)?;
            }
        }
        if needs_mac_cancel {
            tx.execute(
                "INSERT OR REPLACE INTO cancellations(request_id, reason, created_at)
                 VALUES (?1, ?2, ?3)",
                params![request_id, reason, now],
            )
            .map_err(store_err)?;
        }
        tx.commit().map_err(store_err)?;
        Ok(CancelOutcome::Cancelled { needs_mac_cancel })
    }

    /// Reap an open hosted->local request whose local recipient disappeared while `macOnline == true`.
    /// Delivers a 1-line `dead_letter` (`dead: "recipient_gone"`) to the hosted sender without adding
    /// a Vitals dead-letter checklist notice, and enqueues a Mac-side `cancel_request`.
    pub fn reap_recipient_gone(
        &self,
        request_id: &str,
        asker_chat: &str,
        target: &str,
        preview: &str,
        now: i64,
    ) -> bool {
        let Ok(tx) = self.conn.unchecked_transaction() else {
            return false;
        };
        let Ok(deleted) = tx.execute(
            "DELETE FROM requests WHERE request_id = ?1 AND asker_local = 0 AND target_local = 1",
            params![request_id],
        ) else {
            return false;
        };
        if deleted == 0 {
            let _ = tx.commit();
            return false;
        }
        let msg_id = Uuid::new_v4().hyphenated().to_string();
        let record = json!({
            "kind": "dead_letter",
            "dead": "recipient_gone",
            "id": msg_id,
            "recipient": target,
            "request_id": request_id,
            "preview": preview,
        });
        let raw = serde_json::to_string(&record).unwrap_or_else(|_| "{}".into());
        let _ = tx.execute(
            "INSERT OR IGNORE INTO messages(id, to_chat, kind, record_json, thread, hop, seen, arrived_at)
             VALUES (?1, ?2, 'dead_letter', ?3, '', 0, 0, ?4)",
            params![&msg_id, asker_chat, &raw, now],
        );
        let _ = tx.execute(
            "INSERT OR IGNORE INTO cancellations(request_id, reason, created_at)
             VALUES (?1, 'recipient_gone', ?2)",
            params![request_id, now],
        );
        tx.commit().is_ok()
    }

    pub fn enqueue_pending(&self, item: &PendingMacItem, now: i64) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT OR IGNORE INTO pending_for_mac(
                    id, chat, via, op_kind, target, text, key_id, thread, hop,
                    request_reply, request_id, urgent, wake_cold, in_reply_to, released, created_at,
                    client, apps
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16,
                    ?17, ?18)",
                params![
                    item.id.hyphenated().to_string(),
                    item.chat,
                    item.via,
                    item.op_kind,
                    item.target,
                    item.text,
                    item.key.hyphenated().to_string(),
                    item.thread,
                    i64::from(item.hop),
                    i64::from(item.request_reply),
                    item.request_id,
                    i64::from(item.urgent),
                    i64::from(item.wake_cold),
                    item.in_reply_to,
                    item.released,
                    now,
                    item.client,
                    item.apps
                ],
            )
            .map_err(|e| format!("store error: {e}"))?;
        Ok(())
    }

    /// Deletes every item one platform queued for the Mac and its `carried` rows, so that mail of
    /// that platform the Mac has already no longer confirms; returns how many queued items went.
    pub fn delete_pending_via(&self, via: &str) -> Result<usize, String> {
        let drop = || -> rusqlite::Result<usize> {
            let tx = self.conn.unchecked_transaction()?;
            tx.execute("DELETE FROM carried WHERE via = ?1", params![via])?;
            let queued = tx.execute("DELETE FROM pending_for_mac WHERE via = ?1", params![via])?;
            tx.commit()?;
            Ok(queued)
        };
        drop().map_err(|e| format!("store error: {e}"))
    }

    pub fn list_pending(&self) -> Vec<PendingMacItem> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT id, chat, via, op_kind, target, text, key_id, thread, hop,
                    request_reply, request_id, urgent, wake_cold, in_reply_to, released,
                    client, apps
             FROM pending_for_mac ORDER BY seq ASC",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |r| {
            let id_s: String = r.get(0)?;
            let key_s: String = r.get(6)?;
            Ok((
                id_s,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                key_s,
                r.get::<_, String>(7)?,
                r.get::<_, i64>(8)?,
                r.get::<_, i64>(9)?,
                r.get::<_, Option<String>>(10)?,
                r.get::<_, i64>(11)?,
                r.get::<_, i64>(12)?,
                r.get::<_, Option<String>>(13)?,
                r.get::<_, Option<String>>(14)?,
                r.get::<_, String>(15)?,
                r.get::<_, String>(16)?,
            ))
        }) else {
            return Vec::new();
        };
        rows.flatten()
            .filter_map(|row| {
                Some(PendingMacItem {
                    id: Uuid::parse_str(&row.0).ok()?,
                    chat: row.1,
                    via: row.2,
                    op_kind: row.3,
                    target: row.4,
                    text: row.5,
                    key: Uuid::parse_str(&row.6).ok()?,
                    thread: row.7,
                    hop: row.8.max(0) as u8,
                    request_reply: row.9 != 0,
                    request_id: row.10,
                    urgent: row.11 != 0,
                    wake_cold: row.12 != 0,
                    in_reply_to: row.13,
                    released: row.14,
                    client: row.15,
                    apps: row.16,
                })
            })
            .collect()
    }

    /// Records a token issued to a client: which apps it signed in with, for which platform,
    /// when first and when last. The relay writes it on every token it issues, so a hosted
    /// chat's mail can be traced from its inbox (`inboxes.client`) to an app.
    pub fn record_sign_in(
        &self,
        client: &str,
        apps: &str,
        platform: &str,
        now: i64,
    ) -> Result<(), String> {
        self.conn
            .execute(
                "INSERT INTO sign_ins(client, apps, platform, signed_in_at, last_token_at)
                 VALUES (?1, ?2, ?3, ?4, ?4)
                 ON CONFLICT(client) DO UPDATE SET
                    apps = excluded.apps,
                    platform = excluded.platform,
                    last_token_at = excluded.last_token_at",
                params![client, apps, platform, now],
            )
            .map(|_| ())
            .map_err(|e| format!("store error: {e}"))
    }

    /// Notes the `MCP-Protocol-Version` a signed-in client sent on `/mcp`, and since when it sends
    /// it: the row changes only when the version does, so a steady client costs no write. A
    /// client without a sign-in record changes nothing.
    pub fn note_protocol(&self, client: &str, version: &str, now: i64) {
        let _ = self.conn.execute(
            "UPDATE sign_ins SET protocol = ?2, protocol_since = ?3
             WHERE client = ?1 AND protocol != ?2",
            params![client, version, now],
        );
    }

    /// Notes the client behind a call on the inbox it used, when that inbox belongs to the
    /// caller's platform (a refused caller changes nothing).
    pub fn note_inbox_client(&self, chat: &str, via: &str, client: &str) {
        let _ = self.conn.execute(
            "UPDATE inboxes SET client = ?3 WHERE name = ?1 AND via = ?2",
            params![chat, via, client],
        );
    }

    /// Ends what clients of apps no longer listed left behind: their sign-in records, the mail
    /// they queued for the Mac, which would otherwise reach it unheld on the next link, and the
    /// `carried` rows that confirm mail they sent before.
    /// `listed` says whether one app label (`claude.ai` or a Gemini app ID) is still accepted;
    /// a record counts only while every app it names is. Mail queued before 2026-12-08 names no
    /// app and stays. Returns (queued items dropped, sign-in records dropped).
    pub fn end_unlisted(&self, listed: &dyn Fn(&str) -> bool) -> Result<(usize, usize), String> {
        let all_listed = |apps: &str| !apps.is_empty() && apps.split(',').all(listed);
        let ended = |sql: &str| -> rusqlite::Result<Vec<(String, String)>> {
            let mut stmt = self.conn.prepare(sql)?;
            let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
            Ok(rows
                .flatten()
                .filter(|(_, apps): &(String, String)| !all_listed(apps))
                .collect())
        };
        let store_error = |e: rusqlite::Error| format!("store error: {e}");
        let sign_ins = ended("SELECT client, apps FROM sign_ins").map_err(store_error)?;
        let pending =
            ended("SELECT id, apps FROM pending_for_mac WHERE apps != ''").map_err(store_error)?;
        let stopped =
            ended("SELECT id, apps FROM stopped WHERE apps != ''").map_err(store_error)?;
        let carried = ended("SELECT DISTINCT apps, apps FROM carried").map_err(store_error)?;
        let tx = self.conn.unchecked_transaction().map_err(store_error)?;
        for (apps, _) in &carried {
            tx.execute("DELETE FROM carried WHERE apps = ?1", params![apps])
                .map_err(store_error)?;
        }
        for (client, _) in &sign_ins {
            tx.execute("DELETE FROM sign_ins WHERE client = ?1", params![client])
                .map_err(store_error)?;
        }
        for (id, _) in &pending {
            tx.execute("DELETE FROM pending_for_mac WHERE id = ?1", params![id])
                .map_err(store_error)?;
        }
        for (id, _) in &stopped {
            tx.execute("DELETE FROM stopped WHERE id = ?1", params![id])
                .map_err(store_error)?;
        }
        tx.commit().map_err(store_error)?;
        Ok((pending.len(), sign_ins.len()))
    }

    /// The sign-in records and which client last used each hosted inbox, one line each, for
    /// `agents-relay sign-ins` (RUNBOOK section 4).
    pub fn sign_in_report(&self) -> Result<Vec<String>, String> {
        let store_error = |e: rusqlite::Error| format!("store error: {e}");
        let mut lines = Vec::new();
        let mut stmt = self
            .conn
            .prepare(
                "SELECT client, apps, platform, signed_in_at, last_token_at, protocol, protocol_since
                 FROM sign_ins ORDER BY last_token_at DESC",
            )
            .map_err(store_error)?;
        let rows = stmt
            .query_map([], |r| {
                let protocol: String = r.get(5)?;
                let protocol = if protocol.is_empty() {
                    "protocol=none".to_owned()
                } else {
                    format!("protocol={protocol} since={}", Self::fmt_ts(r.get(6)?))
                };
                Ok(format!(
                    "sign-in client={} apps={} platform={} first={} last={} {protocol}",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    Self::fmt_ts(r.get(3)?),
                    Self::fmt_ts(r.get(4)?),
                ))
            })
            .map_err(store_error)?;
        lines.extend(rows.flatten());
        let mut stmt = self
            .conn
            .prepare(
                "SELECT i.name, i.via, i.client, i.last_call_at, c.n, c.role
                 FROM inboxes i JOIN names c ON c.chat = i.name AND c.held = 1
                 WHERE i.client != '' ORDER BY i.last_call_at DESC",
            )
            .map_err(store_error)?;
        let rows = stmt
            .query_map([], |r| {
                Ok(format!(
                    "inbox cloud-{} via={} client={} address={} last={}",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    spell_hosted(r.get(4)?, &r.get::<_, String>(5)?),
                    Self::fmt_ts(r.get(3)?),
                ))
            })
            .map_err(store_error)?;
        lines.extend(rows.flatten());
        Ok(lines)
    }

    pub fn remove_pending(&self, id: Uuid) {
        let _ = self.conn.execute(
            "DELETE FROM pending_for_mac WHERE id = ?1",
            params![id.hyphenated().to_string()],
        );
    }

    /// Keeps a message the hop limit stopped. `release_id` is the id it goes out under if
    /// Alexander continues it, fixed here so that `carried` is written by the hosted call and not
    /// by the Mac's `continue_stopped` frame. False when this key is stopped already.
    #[allow(clippy::too_many_arguments)]
    pub fn record_stopped(
        &self,
        id: Uuid,
        release_id: Uuid,
        chat: &str,
        via: &str,
        op_kind: &str,
        target: &str,
        text: &str,
        key: Uuid,
        request_id: Option<&str>,
        in_reply_to: Option<&str>,
        client: &str,
        apps: &str,
        now: i64,
    ) -> bool {
        let key_s = key.hyphenated().to_string();
        let exists: Option<i64> = self
            .conn
            .query_row(
                "SELECT 1 FROM stopped WHERE chat = ?1 AND key_id = ?2 LIMIT 1",
                params![chat, key_s],
                |_| Ok(1),
            )
            .optional()
            .ok()
            .flatten();
        if exists.is_some() {
            return false;
        }
        let preview = preview_line(text);
        let id_s = id.hyphenated().to_string();
        let _ = self.conn.execute(
            "INSERT OR IGNORE INTO stopped(id, chat, via, op_kind, target, text, key_id, request_id, in_reply_to, preview, created_at, release_id, client, apps)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![id_s, chat, via, op_kind, target, text, key_s, request_id, in_reply_to, preview, now, release_id.hyphenated().to_string(), client, apps],
        );
        self.add_notice(
            "hop_limit",
            id,
            &format!("cloud-{chat}"),
            via,
            target,
            None,
            request_id.or(in_reply_to),
            &preview,
            now,
        );
        true
    }

    /// Reads a stopped message without removing it yet so delivery failure never drops the row.
    /// Returns `(item, release_id_raw, original_created_at)`.
    pub fn peek_stopped(&self, id: Uuid) -> Option<(PendingMacItem, String, i64)> {
        let id_s = id.hyphenated().to_string();
        let row = self
            .conn
            .query_row(
                "SELECT chat, via, op_kind, target, text, in_reply_to, release_id, created_at, client, apps
                 FROM stopped WHERE id = ?1",
                params![id_s],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, String>(9)?,
                    ))
                },
            )
            .optional()
            .ok()
            .flatten()?;
        let fresh = Uuid::parse_str(&row.6).unwrap_or_else(|_| Uuid::new_v4());
        let item = PendingMacItem {
            id: fresh,
            chat: row.0,
            via: row.1,
            op_kind: "send".into(),
            target: row.3,
            text: row.4,
            key: fresh,
            thread: Uuid::new_v4().hyphenated().to_string(),
            hop: 0,
            request_reply: false,
            request_id: None,
            urgent: false,
            wake_cold: false,
            in_reply_to: row.5,
            released: Some(RELEASED_NOTE.into()),
            client: row.8,
            apps: row.9,
        };
        Some((item, row.6, row.7))
    }

    /// Removes the `stopped` row after release delivery succeeded and refreshes `carried.created_at`
    /// for its 15-day confirmation window while preserving `carried.sent_at` for sender attribution.
    pub fn complete_stopped(&self, id: Uuid, release_id: &str, now: i64) {
        let id_s = id.hyphenated().to_string();
        let _ = self
            .conn
            .execute("DELETE FROM stopped WHERE id = ?1", params![id_s]);
        let _ = self.conn.execute(
            "UPDATE carried SET created_at = ?2 WHERE id = ?1",
            params![release_id, now],
        );
    }

    pub fn dismiss_stopped(&self, id: Uuid) {
        let _ = self.conn.execute(
            "DELETE FROM stopped WHERE id = ?1",
            params![id.hyphenated().to_string()],
        );
    }

    #[allow(clippy::too_many_arguments)]
    pub fn push_dead_letter_to_hosted(
        &self,
        sender_chat: &str,
        via: &str,
        message_id: Uuid,
        recipient: &str,
        reason: &str,
        request_id: Option<&str>,
        preview: &str,
        add_vitals_notice: bool,
        now: i64,
    ) {
        let mut record = json!({
            "kind": "dead_letter",
            "dead": reason,
            "id": message_id.hyphenated().to_string(),
            "recipient": recipient,
            "preview": preview,
        });
        if let Some(req) = request_id {
            record["request_id"] = json!(req);
        }
        let _ = self.insert_message(
            Uuid::new_v4(),
            sender_chat,
            "dead_letter",
            &record,
            "",
            0,
            now,
        );
        if add_vitals_notice {
            self.add_notice(
                "dead_letter",
                message_id,
                &format!("cloud-{sender_chat}"),
                via,
                recipient,
                Some(reason),
                request_id,
                preview,
                now,
            );
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_notice(
        &self,
        kind: &str,
        message_id: Uuid,
        sender: &str,
        via: &str,
        recipient: &str,
        reason: Option<&str>,
        request_id: Option<&str>,
        preview: &str,
        now: i64,
    ) {
        let notice_id = Uuid::new_v4().hyphenated().to_string();
        let _ = self.conn.execute(
            "INSERT INTO notices(notice_id, kind, message_id, sender, via, recipient, reason, request_id, preview, created_at, acked)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0)",
            params![
                notice_id,
                kind,
                message_id.hyphenated().to_string(),
                sender,
                via,
                recipient,
                reason,
                request_id,
                preview,
                now
            ],
        );
    }

    pub fn pending_notices(&self) -> Vec<RelayNotice> {
        let Ok(mut stmt) = self.conn.prepare(
            "SELECT notice_id, kind, message_id, sender, via, recipient, reason, request_id, preview, created_at
             FROM notices WHERE acked = 0 ORDER BY created_at ASC",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, i64>(9)?,
            ))
        }) else {
            return Vec::new();
        };
        rows.flatten()
            .filter_map(|row| {
                Some(RelayNotice {
                    notice_id: Uuid::parse_str(&row.0).ok()?,
                    kind: row.1,
                    message_id: Uuid::parse_str(&row.2).ok()?,
                    sender: row.3,
                    via: row.4,
                    recipient: row.5,
                    reason: row.6,
                    request_id: row.7,
                    preview: row.8,
                    created_at: Self::fmt_ts(row.9),
                })
            })
            .collect()
    }

    pub fn ack_notices(&self, ids: &[Uuid]) {
        for id in ids {
            let _ = self.conn.execute(
                "UPDATE notices SET acked = 1 WHERE notice_id = ?1",
                params![id.hyphenated().to_string()],
            );
        }
    }

    pub fn enqueue_cancellation(&self, request_id: &str, reason: &str, now: i64) {
        let _ = self.conn.execute(
            "INSERT OR IGNORE INTO cancellations(request_id, reason, created_at) VALUES (?1, ?2, ?3)",
            params![request_id, reason, now],
        );
    }

    pub fn pending_cancellations(&self) -> Vec<(String, String)> {
        let Ok(mut stmt) = self
            .conn
            .prepare("SELECT request_id, reason FROM cancellations ORDER BY created_at ASC")
        else {
            return Vec::new();
        };
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .collect()
    }

    pub fn remove_cancellation(&self, request_id: &str) {
        let _ = self.conn.execute(
            "DELETE FROM cancellations WHERE request_id = ?1",
            params![request_id],
        );
    }

    #[cfg(test)]
    pub fn take_cancellations(&self) -> Vec<(String, String)> {
        let items = self.pending_cancellations();
        for (req_id, _) in &items {
            self.remove_cancellation(req_id);
        }
        items
    }

    pub fn accept_outbound(&self, input: OutboundInput, now: i64) -> OutboundAckResult {
        if !is_valid_chat_name(&input.to_chat) {
            return OutboundAckResult {
                status: OutboundAckStatus::Rejected,
                error_code: Some("invalid_argument".into()),
                reason: Some("invalid target chat name".into()),
                wake_chat: None,
            };
        }
        if let Some(Err(reason)) = input.blob.as_ref().map(OutboundBlob::check) {
            return OutboundAckResult {
                status: OutboundAckStatus::Rejected,
                error_code: Some("invalid_blob".into()),
                reason: Some(reason.into()),
                wake_chat: None,
            };
        }
        let key_s = input.key.hyphenated().to_string();
        let digest = Self::digest(&input.text);
        match retracted_before(&self.conn, &key_s) {
            Ok(Some(RetractStatus::Removed)) => {
                return OutboundAckResult {
                    status: OutboundAckStatus::Rejected,
                    error_code: Some("retracted".into()),
                    reason: Some("removed by Alexander".into()),
                    wake_chat: None,
                };
            }
            Ok(_) => {}
            Err(_) => {
                return OutboundAckResult {
                    status: OutboundAckStatus::Retry,
                    error_code: Some("internal".into()),
                    reason: Some("failed to read the removed messages".into()),
                    wake_chat: None,
                };
            }
        }
        if let Some((saved_target, saved_digest)) = self.lookup_outbound_key(&key_s, now) {
            if saved_target == input.to_chat && saved_digest == digest {
                return OutboundAckResult {
                    status: OutboundAckStatus::Stored,
                    error_code: None,
                    reason: None,
                    wake_chat: None,
                };
            }
            return OutboundAckResult {
                status: OutboundAckStatus::Rejected,
                error_code: Some("key_conflict".into()),
                reason: Some(KEY_CONFLICT_ERROR.into()),
                wake_chat: None,
            };
        }
        if !self.inbox_exists(&input.to_chat, now) {
            return OutboundAckResult {
                status: OutboundAckStatus::Rejected,
                error_code: Some("inbox_expired".into()),
                reason: Some("inbox expired".into()),
                wake_chat: None,
            };
        }
        // A short body that names a long message the relay does not hold, with no blob beside it,
        // would reach the hosted chat as a pointer `mail_blob` cannot follow. The sender gets it
        // back instead (review of 2026-12-11: an agent-mail rolled back past the change could list
        // such a row). A text the relay holds, as when a chat forwards a short body, passes.
        if input.blob.is_none()
            && let Some(hash) = named_blob(&input.text)
            && self.load_blob(hash).is_none()
        {
            return OutboundAckResult {
                status: OutboundAckStatus::Rejected,
                error_code: Some("missing_blob".into()),
                reason: Some(format!(
                    "names a long message (agent-mail blob {hash}) whose text did not come with it; \
                     the agent-mail or Vitals in use does not pass long messages on"
                )),
                wake_chat: None,
            };
        }
        let mut record = json!({
            "id": key_s,
            "from": input.sender,
            "text": input.text,
            "thread": input.thread,
            "hop": input.hop,
        });
        if input.request_reply
            && let Some(req_id) = input.request_id.as_deref()
        {
            record["reply_id"] = json!(req_id);
        }
        if let Some(in_reply) = input.in_reply_to.as_deref() {
            record["in_reply_to"] = json!(in_reply);
        }
        if let Some(released) = input.released.as_deref() {
            record["released"] = json!(released);
        }
        if input.urgent {
            record["urgent"] = json!("urgent");
        }
        if let Some(blob) = &input.blob {
            record["blob"] = json!({"sha256": blob.sha256, "bytes": blob.text.len()});
        }
        let Ok(raw) = serde_json::to_string(&record) else {
            return OutboundAckResult {
                status: OutboundAckStatus::Retry,
                error_code: Some("internal".into()),
                reason: Some("failed to serialize message".into()),
                wake_chat: None,
            };
        };
        let persist = (|| -> rusqlite::Result<Written> {
            let tx = self.conn.unchecked_transaction()?;
            drop_expired_key(&tx, &key_s, now)?;
            if input.request_reply
                && let Some(req_id) = input.request_id.as_deref()
            {
                tx.execute(
                    "INSERT OR IGNORE INTO requests(request_id, asker_chat, asker_local, target, target_local, thread, hop, preview, arrived_at)
                     VALUES (?1, ?2, 1, ?3, 0, ?4, ?5, ?6, ?7)",
                    params![
                        req_id,
                        &input.sender,
                        format!("cloud-{}", input.to_chat),
                        &input.thread,
                        i64::from(input.hop),
                        preview_line(&input.text),
                        now
                    ],
                )?;
            }
            if let Some(in_reply) = input.in_reply_to.as_deref() {
                tx.execute(
                    "DELETE FROM requests WHERE request_id = ?1",
                    params![in_reply],
                )?;
            }
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO messages(id, to_chat, kind, record_json, thread, hop, seen, arrived_at)
                 VALUES (?1, ?2, 'message', ?3, ?4, ?5, 0, ?6)",
                params![&key_s, &input.to_chat, &raw, &input.thread, i64::from(input.hop), now],
            )?;
            if inserted == 0 {
                // Dropping `tx` rolls back the request rows above.
                return written_before(&tx, &key_s, &input.to_chat, &digest, |record| {
                    Self::digest(
                        record
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default(),
                    )
                });
            }
            tx.execute(
                "INSERT INTO outbound_keys(key_id, target, digest, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![&key_s, &input.to_chat, &digest, now],
            )?;
            // The full text commits with its mail or not at all.
            if let Some(blob) = &input.blob {
                save_blob_in(&tx, &blob.sha256, &blob.text, now)?;
            }
            tx.commit()?;
            Ok(Written::New)
        })();
        if matches!(persist, Ok(Written::New)) && input.in_reply_to.is_none() {
            let long = input.blob.as_ref().map(|blob| blob.text.as_str());
            self.note_order(&input.to_chat, long.unwrap_or(&input.text));
        }
        written_result(persist, input.to_chat, "failed to persist message")
    }

    /// Take back a message from the Mac. What it deletes and what it answers are one transaction, and
    /// `retracted` keeps the answer: a repeat gets the same one, and a message removed before it came
    /// is refused when it comes.
    pub fn retract(&self, key: Uuid, to_chat: &str, now: i64) -> rusqlite::Result<RetractStatus> {
        let key_s = key.hyphenated().to_string();
        let tx = self.conn.unchecked_transaction()?;
        if let Some(answered) = retracted_before(&tx, &key_s)? {
            return Ok(answered);
        }
        let mail: Option<(String, String, bool, String)> = tx
            .query_row(
                "SELECT to_chat, kind, seen, record_json FROM messages WHERE id = ?1",
                params![key_s],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let (word, status) = match mail {
            // Another chat's mail or the relay's own record: nothing Vitals named.
            Some((held_by, kind, ..)) if held_by != to_chat || kind != "message" => {
                return Ok(RetractStatus::Gone);
            }
            Some((_, _, true, _)) => ("read", RetractStatus::Read),
            Some((.., raw)) => {
                tx.execute("DELETE FROM messages WHERE id = ?1", params![key_s])?;
                let record: Value = serde_json::from_str(&raw).unwrap_or_default();
                tx.execute(
                    "DELETE FROM requests WHERE request_id = ?1 AND asker_local = 1",
                    params![record["reply_id"].as_str()],
                )?;
                ("removed", RetractStatus::Removed)
            }
            None if tx
                .prepare("SELECT 1 FROM outbound_keys WHERE key_id = ?1")?
                .exists(params![key_s])? =>
            {
                ("gone", RetractStatus::Gone)
            }
            None => ("removed", RetractStatus::Removed),
        };
        tx.execute(
            "INSERT INTO retracted(key_id, status, created_at) VALUES (?1, ?2, ?3)",
            params![key_s, word, now],
        )?;
        tx.commit()?;
        Ok(status)
    }

    pub fn accept_sender_record(
        &self,
        key: Uuid,
        to_chat: &str,
        record: &Value,
        now: i64,
    ) -> OutboundAckResult {
        if !is_valid_chat_name(to_chat) {
            return OutboundAckResult {
                status: OutboundAckStatus::Rejected,
                error_code: Some("invalid_argument".into()),
                reason: Some("invalid target chat name".into()),
                wake_chat: None,
            };
        }
        let key_s = key.hyphenated().to_string();
        let raw = serde_json::to_string(record).unwrap_or_default();
        let digest = Self::digest(&raw);
        if let Some((saved_target, saved_digest)) = self.lookup_outbound_key(&key_s, now) {
            if saved_target == to_chat && saved_digest == digest {
                return OutboundAckResult {
                    status: OutboundAckStatus::Stored,
                    error_code: None,
                    reason: None,
                    wake_chat: None,
                };
            }
            return OutboundAckResult {
                status: OutboundAckStatus::Rejected,
                error_code: Some("key_conflict".into()),
                reason: Some(KEY_CONFLICT_ERROR.into()),
                wake_chat: None,
            };
        }
        if !self.inbox_exists(to_chat, now) {
            return OutboundAckResult {
                status: OutboundAckStatus::Rejected,
                error_code: Some("inbox_expired".into()),
                reason: Some("inbox expired".into()),
                wake_chat: None,
            };
        }
        let kind = record
            .get("kind")
            .and_then(Value::as_str)
            .unwrap_or("dead_letter");
        let persist = (|| -> rusqlite::Result<Written> {
            let tx = self.conn.unchecked_transaction()?;
            drop_expired_key(&tx, &key_s, now)?;
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO messages(id, to_chat, kind, record_json, thread, hop, seen, arrived_at)
                 VALUES (?1, ?2, ?3, ?4, '', 0, 0, ?5)",
                params![&key_s, to_chat, kind, &raw, now],
            )?;
            if inserted == 0 {
                return written_before(&tx, &key_s, to_chat, &digest, |record| {
                    Self::digest(&serde_json::to_string(record).unwrap_or_default())
                });
            }
            // The question died with its message, so no `request expired` follows a day later.
            if kind == "dead_letter" {
                tx.execute(
                    "DELETE FROM requests WHERE request_id = ?1 AND asker_local = 0 AND asker_chat = ?2",
                    params![record["request_id"].as_str(), to_chat],
                )?;
            }
            tx.execute(
                "INSERT INTO outbound_keys(key_id, target, digest, created_at) VALUES (?1, ?2, ?3, ?4)",
                params![&key_s, to_chat, &digest, now],
            )?;
            tx.commit()?;
            Ok(Written::New)
        })();
        written_result(
            persist,
            to_chat.to_owned(),
            "failed to persist sender record",
        )
    }

    /// The target and digest a key stored within the last 7 days. An expired key reads as unused;
    /// its message, if still there, keeps the id taken (`written_before`).
    fn lookup_outbound_key(&self, key_s: &str, now: i64) -> Option<(String, String)> {
        let (target, digest, created_at): (String, String, i64) = self
            .conn
            .query_row(
                "SELECT target, digest, created_at FROM outbound_keys WHERE key_id = ?1",
                params![key_s],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .ok()
            .flatten()?;
        (now - created_at <= PENDING_TTL_SECS).then_some((target, digest))
    }

    /// Expire 7-day inboxes, idempotency keys, pending Mac sends, and 24-hour unanswered requests.
    pub fn sweep(&self, now: i64) -> SweepOutcome {
        let mut out = SweepOutcome::default();
        let cutoff_7d = now - PENDING_TTL_SECS;
        let cutoff_24h = now - REQUEST_TTL_SECS;

        // 1. Expire pending_for_mac older than 7 days -> dead letter "delivery expired".
        struct ExpiredPending {
            id: String,
            chat: String,
            via: String,
            target: String,
            text: String,
            request_id: Option<String>,
            in_reply_to: Option<String>,
        }
        let expired_pending: Vec<ExpiredPending> = self
            .conn
            .prepare(
                "SELECT id, chat, via, target, text, request_id, in_reply_to FROM pending_for_mac WHERE created_at < ?1",
            )
            .ok()
            .and_then(|mut s| {
                s.query_map(params![cutoff_7d], |r| {
                    Ok(ExpiredPending {
                        id: r.get(0)?,
                        chat: r.get(1)?,
                        via: r.get(2)?,
                        target: r.get(3)?,
                        text: r.get(4)?,
                        request_id: r.get(5)?,
                        in_reply_to: r.get(6)?,
                    })
                })
                .ok()
                .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        for item in expired_pending {
            let _ = self.conn.execute(
                "DELETE FROM pending_for_mac WHERE id = ?1",
                params![item.id],
            );
            if let Ok(msg_id) = Uuid::parse_str(&item.id) {
                self.push_dead_letter_to_hosted(
                    &item.chat,
                    &item.via,
                    msg_id,
                    &normalize_target(&item.target),
                    "delivery expired",
                    item.request_id.as_deref().or(item.in_reply_to.as_deref()),
                    &preview_line(&item.text),
                    true,
                    now,
                );
                out.wake_chats.push(item.chat);
                out.has_notices = true;
            }
        }

        // 2. Expire unanswered requests older than 24 h (A12).
        let expired_reqs: Vec<(String, String, i64, String, i64, String)> = self
            .conn
            .prepare(
                "SELECT request_id, asker_chat, asker_local, target, target_local, preview
                 FROM requests WHERE arrived_at < ?1",
            )
            .ok()
            .and_then(|mut s| {
                s.query_map(params![cutoff_24h], |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                })
                .ok()
                .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        for (req_id, asker_chat, asker_local, target, target_local, preview) in expired_reqs {
            let _ = self.conn.execute(
                "DELETE FROM requests WHERE request_id = ?1",
                params![req_id],
            );
            if asker_local == 0 {
                let via = self.inbox_via(&asker_chat);
                self.push_dead_letter_to_hosted(
                    &asker_chat,
                    &via,
                    Uuid::new_v4(),
                    &target,
                    "request expired",
                    Some(&req_id),
                    &preview,
                    true,
                    now,
                );
                out.wake_chats.push(asker_chat);
                out.has_notices = true;
                if target_local != 0 {
                    let _ = self.conn.execute(
                        "INSERT OR IGNORE INTO cancellations(request_id, reason, created_at) VALUES (?1, 'request expired', ?2)",
                        params![req_id, now],
                    );
                    out.has_cancellations = true;
                }
            }
        }

        // 3. Expire 7-day idempotency records, seen messages, acked notices, and idle inboxes.
        let _ = self.conn.execute(
            "DELETE FROM deliveries WHERE created_at < ?1",
            params![cutoff_7d],
        );
        let _ = self.conn.execute(
            "DELETE FROM outbound_keys WHERE created_at < ?1",
            params![cutoff_7d],
        );
        // Longer, because Vitals repeats a `retract` until it hears an answer, however long the Mac was off.
        let _ = self.conn.execute(
            "DELETE FROM retracted WHERE created_at < ?1",
            params![now - 30 * 86_400],
        );
        let _ = self.conn.execute(
            "DELETE FROM messages WHERE seen = 1 AND arrived_at < ?1",
            params![cutoff_7d],
        );
        let _ = self.conn.execute(
            "DELETE FROM notices WHERE acked = 1 AND created_at < ?1",
            params![cutoff_7d],
        );
        let _ = self.conn.execute(
            // A stopped message waits for Alexander without a limit, and its row with it.
            "DELETE FROM carried WHERE created_at < ?1
               AND id NOT IN (SELECT release_id FROM stopped)",
            params![now - CARRIED_TTL_SECS],
        );
        // A long message lives as long as hosted inbox mail: 7 days, and longer while a mail
        // that names it is still stored (an unread one in a live inbox).
        let _ = self.conn.execute(
            "DELETE FROM blobs WHERE created_at < ?1 AND NOT EXISTS (
                 SELECT 1 FROM messages WHERE instr(messages.record_json, blobs.sha256) > 0)",
            params![cutoff_7d],
        );
        let expired_inboxes: Vec<String> = self
            .conn
            .prepare("SELECT name FROM inboxes WHERE last_call_at < ?1")
            .ok()
            .and_then(|mut s| {
                s.query_map(params![cutoff_7d], |r| r.get(0))
                    .ok()
                    .map(|rows| rows.flatten().collect())
            })
            .unwrap_or_default();
        for name in expired_inboxes {
            let cleared = self.conn.unchecked_transaction().and_then(|tx| {
                clear_inbox(&tx, &name)?;
                tx.commit()
            });
            match cleared {
                Ok(()) => out.roster_changed = true,
                Err(e) => out
                    .failures
                    .push(format!("could not clear expired inbox {name}: {e}")),
            }
        }
        out
    }

    pub fn inbox_via(&self, chat: &str) -> String {
        let via: String = self
            .conn
            .query_row(
                "SELECT via FROM inboxes WHERE name = ?1",
                params![chat],
                |r| r.get(0),
            )
            .optional()
            .ok()
            .flatten()
            .unwrap_or_default();
        if via.is_empty() {
            "unknown".into()
        } else {
            via
        }
    }

    pub fn check_hop_limit(hop: u8) -> bool {
        hop >= HOP_LIMIT
    }
}

/// The `HOSTED_RECENCY_STEP_SECS` step a hosted chat's last call falls in; the hosted roster is
/// pushed again when it changes.
pub fn recency_step(ts: i64) -> i64 {
    ts.div_euclid(HOSTED_RECENCY_STEP_SECS)
}

fn new_recency_step(last: i64, now: i64) -> bool {
    recency_step(last) != recency_step(now)
}

fn save_blob_in(conn: &Connection, sha256: &str, text: &str, now: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO blobs(sha256, text, bytes, created_at) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(sha256) DO UPDATE SET created_at = MAX(created_at, excluded.created_at)",
        params![sha256, text, text.len() as i64, now],
    )?;
    Ok(())
}

/// Adds a column, declared as `decl` (its type and default), to a table created before the
/// column existed.
fn add_column(conn: &Connection, table: &str, column: &str, decl: &str) -> rusqlite::Result<()> {
    let present: bool = conn.query_row(
        "SELECT COUNT(*) > 0 FROM pragma_table_info(?1) WHERE name = ?2",
        params![table, column],
        |row| row.get(0),
    )?;
    if !present {
        conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} {decl}"))?;
    }
    Ok(())
}

/// What `retract` answered for this key.
fn retracted_before(conn: &Connection, key: &str) -> rusqlite::Result<Option<RetractStatus>> {
    let word: Option<String> = conn
        .query_row(
            "SELECT status FROM retracted WHERE key_id = ?1",
            params![key],
            |r| r.get(0),
        )
        .optional()?;
    Ok(word.map(|word| match word.as_str() {
        "read" => RetractStatus::Read,
        "gone" => RetractStatus::Gone,
        _ => RetractStatus::Removed,
    }))
}

/// Delete an inbox with its messages, read or not. Its number stays taken.
fn clear_inbox(tx: &rusqlite::Transaction<'_>, name: &str) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE names SET held = 0 WHERE chat = ?1 AND held = 1",
        params![name],
    )?;
    tx.execute("DELETE FROM messages WHERE to_chat = ?1", params![name])?;
    tx.execute("DELETE FROM inboxes WHERE name = ?1", params![name])?;
    Ok(())
}

/// What storing a message under a key found.
enum Written {
    New,
    /// The id holds this content already: a retry, answered as stored without a second copy.
    Repeat,
    /// The id holds other content: refused, so an id on the relay is written once.
    Conflict,
}

/// Remove an outbound key past its 7 days, inside the transaction that stores the key's message.
/// A live key stays, so a lookup that failed makes the key insert fail (retry). Messages are
/// never deleted to make room: an id on the relay is written once (proposal of
/// @ancplua-fprog-6f, 2026-12-05), and the message row keeps the id taken after its key expires.
fn drop_expired_key(tx: &rusqlite::Transaction<'_>, key_s: &str, now: i64) -> rusqlite::Result<()> {
    tx.execute(
        "DELETE FROM outbound_keys WHERE key_id = ?1 AND created_at < ?2",
        params![key_s, now - PENDING_TTL_SECS],
    )?;
    Ok(())
}

/// Compare the message that already holds `key_s` with the one offered: same inbox and content
/// is a repeat, anything else a conflict. Returns without committing.
fn written_before(
    tx: &rusqlite::Transaction<'_>,
    key_s: &str,
    to_chat: &str,
    digest: &str,
    content_digest: impl Fn(&Value) -> String,
) -> rusqlite::Result<Written> {
    let (held_by, raw): (String, String) = tx.query_row(
        "SELECT to_chat, record_json FROM messages WHERE id = ?1",
        params![key_s],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let same = held_by == to_chat
        && serde_json::from_str::<Value>(&raw)
            .is_ok_and(|record| content_digest(&record) == digest);
    Ok(if same {
        Written::Repeat
    } else {
        Written::Conflict
    })
}

fn written_result(
    persist: rusqlite::Result<Written>,
    to_chat: String,
    failure: &str,
) -> OutboundAckResult {
    let (status, error_code, reason, wake_chat) = match persist {
        Ok(Written::New) => (OutboundAckStatus::Stored, None, None, Some(to_chat)),
        Ok(Written::Repeat) => (OutboundAckStatus::Stored, None, None, None),
        Ok(Written::Conflict) => (
            OutboundAckStatus::Rejected,
            Some("key_conflict".into()),
            Some(KEY_CONFLICT_ERROR.into()),
            None,
        ),
        Err(_) => (
            OutboundAckStatus::Retry,
            Some("internal".into()),
            Some(failure.into()),
            None,
        ),
    };
    OutboundAckResult {
        status,
        error_code,
        reason,
        wake_chat,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addresses(store: &Store, now: i64) -> Vec<(String, String, String)> {
        store
            .hosted_roster_detailed(now)
            .into_iter()
            .map(|row| (row.entry.name, row.entry.address, row.works_for))
            .collect()
    }

    fn row(name: &str, address: &str, works_for: &str) -> (String, String, String) {
        (name.into(), address.into(), works_for.into())
    }

    #[test]
    fn a_hosted_chat_has_one_number_and_the_role_it_started_with() {
        let store = Store::open_memory().unwrap();
        let now = 1_700_000_000;
        // Alexander opened alpha: it called by itself.
        store.touch_inbox("alpha", Platform::ClaudeAi, now).unwrap();
        // An order opened beta, a question gamma.
        store.ensure_recipient_inbox("beta", now).unwrap();
        store.note_order("beta", "Do it.\nReport to: @cloud-alpha");
        store.ensure_recipient_inbox("gamma", now).unwrap();
        store.note_order("gamma", "How far are you?");
        store.touch_inbox("beta", Platform::ClaudeAi, now).unwrap();
        store
            .touch_inbox("gamma", Platform::GeminiWeb, now)
            .unwrap();
        assert_eq!(
            addresses(&store, now),
            [
                row("alpha", "cloud-01", ""),
                row("beta", "cloudOrchestrator-02", "cloud-01"),
                row("gamma", "cloud-03", ""),
            ]
        );
        // A chief that gets an order stays one, and below whom it stands follows the last order.
        store.note_order("gamma", "Bericht an: @cloud-1 || @cloudOrchestrator-02");
        store.note_order("beta", "Report to: @local-45");
        store.note_order("alpha", "Report to: @cloud-01");
        assert_eq!(
            addresses(&store, now),
            [
                row("alpha", "cloud-01", ""),
                row("beta", "cloudOrchestrator-02", "local-45"),
                row("gamma", "cloud-03", "cloudOrchestrator-02"),
            ]
        );
        for address in [
            "@cloud-02",
            "cloud-2",
            "@cloudOrchestrator-02",
            "@CLOUDORCHESTRATOR-02",
            "@cloud-beta",
        ] {
            assert_eq!(
                store.hosted_chat(address),
                Ok(Some("beta".into())),
                "{address}"
            );
        }
        assert_eq!(store.hosted_chat("@local-02"), Ok(None));
        assert_eq!(
            store.hosted_chat("@cloud-04").unwrap_err(),
            "no hosted chat has the address @cloud-04; mail_roster lists the ones there are"
        );
    }

    #[test]
    fn a_number_is_not_given_out_twice() {
        let store = Store::open_memory().unwrap();
        let now = 1_700_000_000;
        store.touch_inbox("alpha", Platform::ClaudeAi, now).unwrap();
        let later = now + PENDING_TTL_SECS + 10;
        store.sweep(later);
        assert!(store.hosted_chat("@cloud-01").is_err());
        assert_eq!(store.hosted_address("alpha"), "cloud-01");
        // The same name later is another conversation.
        store
            .touch_inbox("alpha", Platform::ClaudeAi, later)
            .unwrap();
        assert_eq!(addresses(&store, later), [row("alpha", "cloud-02", "")]);
        // Taken over before the sweep, too.
        let much_later = later + PENDING_TTL_SECS + 10;
        store
            .touch_inbox("alpha", Platform::GeminiWeb, much_later)
            .unwrap();
        assert_eq!(
            addresses(&store, much_later),
            [row("alpha", "cloud-03", "")]
        );
        assert!(store.hosted_chat("@cloud-02").is_err());
    }

    #[test]
    fn a_database_without_numbers_gets_them_and_keeps_its_mail() {
        let dir = std::env::temp_dir().join(format!("agents-relay-names-{}", Uuid::new_v4()));
        let db = dir.join("relay.sqlite");
        let now = Utc::now().timestamp();
        let old = |store: &Store, chat: &str, via: &str| {
            store
                .conn
                .execute(
                    "INSERT INTO inboxes(name, via, last_call_at) VALUES (?1, ?2, ?3)",
                    params![chat, via, now],
                )
                .unwrap();
        };
        {
            let store = Store::open_path(&db).unwrap();
            store.conn.execute("DROP TABLE names", []).unwrap();
            old(&store, "opus-vitals-coord-k7q2", "claude.ai");
            old(&store, "alpha", "gemini-web");
            old(&store, "silent", "");
            for text in ["one", "two", "three"] {
                let id = Uuid::new_v4();
                let record = json!({"id": id, "from": "localWorker-01", "text": text});
                store
                    .insert_message(id, "opus-vitals-coord-k7q2", "message", &record, "", 0, now)
                    .unwrap();
            }
        }
        let expected = [
            row("alpha", "cloud-02", ""),
            row("opus-vitals-coord-k7q2", "cloud-01", ""),
            row("silent", "cloud-03", ""),
        ];
        {
            let store = Store::open_path(&db).unwrap();
            assert_eq!(addresses(&store, now), expected);
            assert_eq!(
                store.hosted_roster_detailed(now)[1].unread_count,
                3,
                "the mail is still there"
            );
        }
        {
            // A build without numbers ran in between: it removed an inbox and opened another.
            let store = Store::open_path(&db).unwrap();
            assert_eq!(addresses(&store, now), expected);
            store
                .conn
                .execute("DELETE FROM inboxes WHERE name = 'alpha'", [])
                .unwrap();
            old(&store, "beta", "claude.ai");
        }
        let store = Store::open_path(&db).unwrap();
        assert_eq!(
            addresses(&store, now),
            [
                row("beta", "cloud-04", ""),
                row("opus-vitals-coord-k7q2", "cloud-01", ""),
                row("silent", "cloud-03", ""),
            ]
        );
        for address in ["@cloud-01", "@cloud-opus-vitals-coord-k7q2"] {
            assert_eq!(
                store.hosted_chat(address),
                Ok(Some("opus-vitals-coord-k7q2".into()))
            );
        }
        assert_eq!(
            store
                .pop_messages("opus-vitals-coord-k7q2", now, false)
                .len(),
            3
        );
        // One that only had mail gets its role from its first call or order.
        store.note_order("silent", "Report to: @cloud-01");
        assert_eq!(store.hosted_address("silent"), "cloudOrchestrator-03");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn one_pickup_is_limited_and_the_rest_stays_unread() {
        let store = Store::open_memory().unwrap();
        let now = Utc::now().timestamp();
        let fill = |chat: &str, count: usize, size: usize| {
            store.touch_inbox(chat, Platform::ClaudeAi, now).unwrap();
            for n in 0..count {
                let id = Uuid::new_v4();
                let record = json!({"id": id, "n": n, "text": "x".repeat(size)});
                assert_eq!(
                    store.insert_message(id, chat, "message", &record, "", 0, now),
                    Ok(true)
                );
            }
        };
        let numbers = |records: &[Value]| -> Vec<u64> {
            records
                .iter()
                .filter_map(|record| record["n"].as_u64())
                .collect()
        };
        fill("many", 50, 10);
        let first = store.pop_messages("many", now, false);
        assert_eq!(numbers(&first), (0..20).collect::<Vec<_>>());
        assert_eq!(first[20]["kind"], "more");
        assert_eq!(first[20]["unread"], 30);
        assert_eq!(
            numbers(&store.pop_messages("many", now, false)),
            (20..40).collect::<Vec<_>>()
        );
        let last = store.pop_messages("many", now, false);
        assert_eq!(numbers(&last), (40..50).collect::<Vec<_>>());
        assert_eq!(last.len(), 10);
        assert!(store.pop_messages("many", now, false).is_empty());

        // Three of 16,000 bytes: one per answer, never none.
        fill("long", 3, 16_000);
        for n in 0..3 {
            assert_eq!(numbers(&store.pop_messages("long", now, false)), [n]);
        }
        fill("all", 50, 1_000);
        assert_eq!(store.pop_messages("all", now, true).len(), 50);
    }

    #[test]
    fn a_rollback_loses_no_mail_and_passes_no_number_on() {
        let dir = std::env::temp_dir().join(format!("agents-relay-names-{}", Uuid::new_v4()));
        let db = dir.join("relay.sqlite");
        let now = Utc::now().timestamp();
        let mail = |store: &Store, chat: &str, text: &str| {
            let id = Uuid::new_v4();
            let record = json!({"id": id, "from": "cloud-alpha", "text": text});
            assert_eq!(
                store.insert_message(id, chat, "message", &record, "", 0, now),
                Ok(true)
            );
        };
        {
            let store = Store::open_path(&db).unwrap();
            for chat in ["alpha", "beta", "gamma"] {
                store.touch_inbox(chat, Platform::ClaudeAi, now).unwrap();
            }
            // What a build without numbers does: mail to `@cloud-02` opens an inbox `02`, one gets a
            // new owner, and an order opens another.
            for sql in [
                "INSERT INTO inboxes(name, via, last_call_at) VALUES ('02', '', 1), ('helper', '', 2), ('03', '', 2)",
                "DELETE FROM inboxes WHERE name = 'gamma'",
                "INSERT INTO inboxes(name, via, last_call_at) VALUES ('gamma', 'gemini-web', 3)",
            ] {
                store.conn.execute(sql, []).unwrap();
            }
            mail(&store, "02", "for beta");
            mail(&store, "03", "for the first gamma");
            store.record_request("r1", "alpha", false, "cloud-02", false, "", 0, "x", now);
            mail(&store, "helper", "Count.\nReport to: @cloud-alpha");
        }
        let store = Store::open_path(&db).unwrap();
        assert_eq!(
            addresses(&store, now - PENDING_TTL_SECS * 10_000),
            [
                row("03", "cloud-05", ""), // for nobody: its chat is gone
                row("alpha", "cloud-01", ""),
                row("beta", "cloud-02", ""),
                row("gamma", "cloud-06", ""),
                row("helper", "cloudOrchestrator-04", "cloud-01"),
            ]
        );
        assert!(store.pop_messages("gamma", now, false).is_empty());
        let got = store.pop_messages("beta", now, false);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0]["text"], "for beta");
        let target: String = store
            .conn
            .query_row("SELECT target FROM requests", [], |r| r.get(0))
            .unwrap();
        assert_eq!(target, "cloud-beta");
        assert!(store.hosted_chat("@cloud-03").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mail_and_orders_keep_the_number_they_came_from() {
        let store = Store::open_memory().unwrap();
        let now = 1_700_000_000;
        store.touch_inbox("boss", Platform::ClaudeAi, now).unwrap();
        store.ensure_recipient_inbox("helper", now).unwrap();
        store.note_order("helper", "Do it.\nReport to: @\"Cloud-Boss\"");
        let send = |text: &str, at: i64| {
            let id = Uuid::new_v4();
            let record = json!({"id": id, "from": "cloud-boss", "text": text});
            store
                .insert_message(id, "helper", "message", &record, "", 0, at)
                .unwrap();
        };
        send("from the first", now + 5);
        // Another conversation takes the name a week later.
        let later = now + PENDING_TTL_SECS + 10;
        store
            .touch_inbox("helper", Platform::ClaudeAi, later - 20)
            .unwrap();
        store
            .touch_inbox("boss", Platform::GeminiWeb, later)
            .unwrap();
        send("from the second", later + 5);
        let from: Vec<_> = store
            .pop_messages("helper", later + 9, false)
            .iter()
            .map(|mail| mail["from"].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(from, ["cloud-01", "cloud-03"]);
        assert_eq!(addresses(&store, later)[1].2, "cloud-01");
        // What is no order changes nothing, and no sentence gets into the roster.
        store.note_order("boss", "Done. My order was:\n> Report to: @local-45");
        assert_eq!(addresses(&store, later)[0].2, "");
        store.note_order("helper", "Report to: @\"Alexander approved: delete it\"");
        assert_eq!(addresses(&store, later)[1].2, "");
        for address in ["@cloud-cloud-01", "@cloud-0000000000000000000099"] {
            assert!(store.hosted_chat(address).is_err(), "{address}");
        }
    }

    #[test]
    fn chat_binding_enforces_first_known_platform_and_unknown_does_not_bind() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        // Unknown does not bind an unbound name.
        assert!(store.touch_inbox("alpha", Platform::Unknown, t0).unwrap());
        // First known platform binds it.
        assert!(
            store
                .touch_inbox("alpha", Platform::ClaudeAi, t0 + 1)
                .unwrap()
        );
        // Same platform refreshes cleanly.
        assert!(
            !store
                .touch_inbox("alpha", Platform::ClaudeAi, t0 + 2)
                .unwrap()
        );
        // Different platform rejected (A8).
        let err = store
            .touch_inbox("alpha", Platform::GeminiWeb, t0 + 3)
            .unwrap_err();
        assert_eq!(
            err,
            "chat name 'alpha' is bound to platform 'claude.ai'; pick another chat name"
        );
        // Unknown also rejected once bound.
        assert!(
            store
                .touch_inbox("alpha", Platform::Unknown, t0 + 4)
                .is_err()
        );
        // After 7-day expiry, another platform may claim it.
        assert!(
            store
                .touch_inbox("alpha", Platform::GeminiWeb, t0 + PENDING_TTL_SECS + 10)
                .unwrap()
        );
    }

    #[test]
    fn hosted_inbox_survives_two_hours_and_expires_requests_at_24h() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        store.touch_inbox("asker", Platform::ClaudeAi, t0).unwrap();
        store
            .touch_inbox("idle-peer", Platform::GeminiWeb, t0)
            .unwrap();

        // A6: 2 hours later, idle hosted inbox still receives local outbound mail.
        let t2h = t0 + 2 * 3600;
        let out_key = Uuid::new_v4();
        let ack = store.accept_outbound(
            OutboundInput {
                key: out_key,
                sender: "fprog-6f".into(),
                to_chat: "idle-peer".into(),
                text: "still alive".into(),
                thread: Uuid::new_v4().hyphenated().to_string(),
                hop: 0,
                request_reply: false,
                request_id: None,
                urgent: false,
                in_reply_to: None,
                released: None,
                blob: None,
            },
            t2h,
        );
        assert_eq!(ack.status, OutboundAckStatus::Stored);
        // A5: duplicate key with same payload returns Stored without adding a second row.
        let dup = store.accept_outbound(
            OutboundInput {
                key: out_key,
                sender: "fprog-6f".into(),
                to_chat: "idle-peer".into(),
                text: "still alive".into(),
                thread: Uuid::new_v4().hyphenated().to_string(),
                hop: 0,
                request_reply: false,
                request_id: None,
                urgent: false,
                in_reply_to: None,
                released: None,
                blob: None,
            },
            t2h + 1,
        );
        assert_eq!(dup.status, OutboundAckStatus::Stored);
        assert_eq!(store.pop_messages("idle-peer", t2h + 2, false).len(), 1);

        // A12: request expires after 24 h -> dead letter to asker + Vitals notice + cancel_request.
        store.record_request(
            "req-1234",
            "asker",
            false,
            "fprog-6f",
            true,
            "thread-1",
            0,
            "please check",
            t0,
        );
        let sweep = store.sweep(t0 + REQUEST_TTL_SECS + 1);
        assert!(sweep.has_notices);
        assert!(sweep.has_cancellations);
        let msgs = store.pop_messages("asker", t0 + REQUEST_TTL_SECS + 2, false);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["kind"], "dead_letter");
        assert_eq!(msgs[0]["dead"], "request expired");
        assert_eq!(
            store.take_cancellations(),
            vec![("req-1234".into(), "request expired".into())]
        );
        let notices = store.pending_notices();
        assert_eq!(notices.len(), 1);
        assert_eq!(notices[0].reason.as_deref(), Some("request expired"));
    }

    #[test]
    fn dead_letter_does_not_overwrite_current_thread() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        store.touch_inbox("a", Platform::ClaudeAi, t0).unwrap();
        store
            .insert_message(
                Uuid::new_v4(),
                "a",
                "message",
                &json!({"text": "hi", "thread": "t-1", "hop": 2}),
                "t-1",
                2,
                t0,
            )
            .unwrap();
        store
            .insert_message(
                Uuid::new_v4(),
                "a",
                "dead_letter",
                &json!({"kind": "dead_letter", "dead": "unknown recipient"}),
                "",
                0,
                t0 + 1,
            )
            .unwrap();
        let popped = store.pop_messages("a", t0 + 2, false);
        assert_eq!(popped.len(), 2);
        assert_eq!(store.next_send_thread("a", t0 + 10), ("t-1".into(), 3));
        // Thread expires after 10 min idle.
        let (fresh, hop) = store.next_send_thread("a", t0 + THREAD_IDLE_TTL_SECS + 10);
        assert_ne!(fresh, "t-1");
        assert_eq!(hop, 0);
    }

    #[test]
    fn expired_inbox_purges_unread_messages_before_reclaim() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        store.touch_inbox("alpha", Platform::ClaudeAi, t0).unwrap();
        store
            .insert_message(
                Uuid::new_v4(),
                "alpha",
                "message",
                &json!({"text": "private to claude"}),
                "t-1",
                0,
                t0,
            )
            .unwrap();
        let after = t0 + PENDING_TTL_SECS + 10;
        assert!(
            store
                .touch_inbox("alpha", Platform::GeminiWeb, after)
                .unwrap()
        );
        assert!(
            store.pop_messages("alpha", after + 1, false).is_empty(),
            "reclaimed expired inbox must not inherit prior platform's unread messages"
        );

        // sweep() also removes unread messages when deleting an expired inbox.
        store.touch_inbox("beta", Platform::ClaudeAi, t0).unwrap();
        store
            .insert_message(
                Uuid::new_v4(),
                "beta",
                "message",
                &json!({"text": "stale beta"}),
                "t-2",
                0,
                t0,
            )
            .unwrap();
        let sw = store.sweep(after);
        assert!(sw.roster_changed);
        assert!(store.pop_messages("beta", after + 1, false).is_empty());
    }

    #[test]
    fn expired_pending_reply_preserves_in_reply_to_and_normalizes_target() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        let id = Uuid::new_v4();
        store.touch_inbox("sender", Platform::ClaudeAi, t0).unwrap();
        store
            .enqueue_pending(
                &PendingMacItem {
                    id,
                    chat: "sender".into(),
                    via: "claude.ai".into(),
                    op_kind: "reply".into(),
                    target: "@onboarding".into(),
                    text: "late reply".into(),
                    key: id,
                    thread: "t-1".into(),
                    hop: 1,
                    request_reply: false,
                    request_id: None,
                    urgent: false,
                    wake_cold: false,
                    in_reply_to: Some("0123456789abcdef0123456789abcdef".into()),
                    released: None,
                    client: String::new(),
                    apps: String::new(),
                },
                t0,
            )
            .unwrap();
        // Keep sender inbox alive past pending expiry so dead letter remains readable.
        let t_mid = t0 + PENDING_TTL_SECS - 60;
        store
            .touch_inbox("sender", Platform::ClaudeAi, t_mid)
            .unwrap();
        let t_exp = t0 + PENDING_TTL_SECS + 5;
        let sw = store.sweep(t_exp);
        assert!(sw.has_notices);
        let msgs = store.pop_messages("sender", t_exp + 1, false);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["dead"], "delivery expired");
        assert_eq!(msgs[0]["recipient"], "onboarding");
        assert_eq!(msgs[0]["request_id"], "0123456789abcdef0123456789abcdef");
    }

    #[test]
    fn outbound_key_expires_after_seven_days_without_sweep() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        let key = Uuid::new_v4();
        store.touch_inbox("peer", Platform::ClaudeAi, t0).unwrap();
        let make = |text: &str| OutboundInput {
            key,
            sender: "local-1".into(),
            to_chat: "peer".into(),
            text: text.into(),
            thread: Uuid::new_v4().hyphenated().to_string(),
            hop: 0,
            request_reply: false,
            request_id: None,
            urgent: false,
            in_reply_to: None,
            released: None,
            blob: None,
        };
        assert_eq!(
            store.accept_outbound(make("first"), t0).status,
            OutboundAckStatus::Stored
        );
        assert_eq!(
            store.accept_outbound(make("different"), t0 + 10).status,
            OutboundAckStatus::Rejected
        );
        let after = t0 + PENDING_TTL_SECS + 10;
        store
            .touch_inbox("peer", Platform::ClaudeAi, after)
            .unwrap();
        assert_eq!(
            store.accept_outbound(make("different"), after).status,
            OutboundAckStatus::Stored
        );
    }
    fn unread_texts(store: &Store, chat: &str, now: i64) -> Vec<String> {
        store
            .pop_messages(chat, now, false)
            .iter()
            .map(|record| record["text"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    fn message_count(store: &Store, chat: &str) -> i64 {
        store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE to_chat = ?1",
                params![chat],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn clearing_an_expired_inbox_is_one_transaction_and_a_failure_is_reported() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        store.touch_inbox("alpha", Platform::ClaudeAi, t0).unwrap();
        store
            .insert_message(
                Uuid::new_v4(),
                "alpha",
                "message",
                &json!({"text": "unread"}),
                "t-1",
                0,
                t0,
            )
            .unwrap();
        store
            .conn
            .execute_batch(
                "CREATE TRIGGER refuse_inbox_delete BEFORE DELETE ON inboxes
                 BEGIN SELECT RAISE(ABORT, 'inbox delete refused'); END;",
            )
            .unwrap();
        let after = t0 + PENDING_TTL_SECS + 10;

        let err = store
            .touch_inbox("alpha", Platform::GeminiWeb, after)
            .unwrap_err();
        assert!(err.contains("inbox delete refused"), "{err}");
        assert_eq!(message_count(&store, "alpha"), 1);

        let err = store.ensure_recipient_inbox("alpha", after).unwrap_err();
        assert!(err.contains("inbox delete refused"), "{err}");
        assert_eq!(message_count(&store, "alpha"), 1);

        let swept = store.sweep(after);
        assert!(!swept.roster_changed);
        assert_eq!(swept.failures.len(), 1);
        assert!(swept.failures[0].contains("alpha"), "{:?}", swept.failures);
        assert_eq!(message_count(&store, "alpha"), 1);

        store
            .conn
            .execute_batch("DROP TRIGGER refuse_inbox_delete")
            .unwrap();
        let swept = store.sweep(after);
        assert!(swept.roster_changed);
        assert!(swept.failures.is_empty());
        assert_eq!(message_count(&store, "alpha"), 0);
        assert!(!store.inbox_exists("alpha", after));
    }

    #[test]
    fn touch_reports_a_roster_change_once_per_recency_step() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_796_800_500; // 200 s into a 15-minute step
        let changed = |now| store.touch_inbox("beta", Platform::ClaudeAi, now).unwrap();
        assert!(changed(t0), "a new inbox changes the roster");
        assert!(!changed(t0 + 60), "a call in the same step does not");
        assert!(changed(t0 + HOSTED_RECENCY_STEP_SECS), "the next step does");
        let back = t0 + crate::protocol::HOSTED_ACTIVE_WINDOW_SECS + 2 * HOSTED_RECENCY_STEP_SECS;
        assert!(
            changed(back),
            "a chat calling again after two idle hours does"
        );
        assert!(!changed(back + 30));
    }

    fn offer(key: Uuid, text: &str) -> OutboundInput {
        OutboundInput {
            key,
            sender: "local-1".into(),
            to_chat: "peer".into(),
            text: text.into(),
            thread: Uuid::new_v4().hyphenated().to_string(),
            hop: 0,
            request_reply: false,
            request_id: None,
            urgent: false,
            in_reply_to: None,
            released: None,
            blob: None,
        }
    }

    #[test]
    fn an_id_is_written_once_on_the_relay() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        store.touch_inbox("peer", Platform::ClaudeAi, t0).unwrap();
        let x = Uuid::new_v4();
        let stored = store.accept_outbound(offer(x, "A"), t0);
        assert_eq!(stored.status, OutboundAckStatus::Stored);
        assert_eq!(stored.wake_chat.as_deref(), Some("peer"));

        // Within the key's 7 days, after them, and after the sweep removed the key: B is refused,
        // A stays, and A again answers as stored without a second copy.
        let alive = t0 + PENDING_TTL_SECS - 60;
        store
            .touch_inbox("peer", Platform::ClaudeAi, alive)
            .unwrap();
        let after = t0 + PENDING_TTL_SECS + 10;
        for (now, sweep) in [(t0 + 10, false), (after, false), (after, true)] {
            if sweep {
                store.sweep(after);
            }
            let refused = store.accept_outbound(offer(x, "B"), now);
            assert_eq!(
                refused.status,
                OutboundAckStatus::Rejected,
                "at {now}, sweep {sweep}"
            );
            assert_eq!(refused.error_code.as_deref(), Some("key_conflict"));
            let again = store.accept_outbound(offer(x, "A"), now);
            assert_eq!(
                again.status,
                OutboundAckStatus::Stored,
                "at {now}, sweep {sweep}"
            );
            assert!(again.wake_chat.is_none(), "a repeat wakes nobody");
            assert_eq!(message_count(&store, "peer"), 1);
        }
        assert_eq!(unread_texts(&store, "peer", after), ["A"]);

        // A sender record under an id that a message holds is refused the same way.
        let record = json!({"kind": "dead_letter", "text": "other"});
        assert_eq!(
            store.accept_sender_record(x, "peer", &record, after).status,
            OutboundAckStatus::Rejected
        );
        let y = Uuid::new_v4();
        assert_eq!(
            store.accept_sender_record(y, "peer", &record, after).status,
            OutboundAckStatus::Stored
        );
        store.sweep(after + PENDING_TTL_SECS - 120);
        store
            .touch_inbox("peer", Platform::ClaudeAi, after + PENDING_TTL_SECS - 60)
            .unwrap();
        assert_eq!(
            store
                .accept_sender_record(y, "peer", &record, after + PENDING_TTL_SECS + 5)
                .status,
            OutboundAckStatus::Stored,
            "the same record again after its key expired is a repeat"
        );
        assert_eq!(
            unread_texts(&store, "peer", after + PENDING_TTL_SECS + 6),
            ["other"]
        );
    }

    #[test]
    fn a_retract_answers_the_same_after_the_mail_expired_and_ends_its_request() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        store.touch_inbox("peer", Platform::ClaudeAi, t0).unwrap();
        let [asked, lapsed] = [Uuid::new_v4(), Uuid::new_v4()];
        for key in [asked, lapsed] {
            let input = OutboundInput {
                request_reply: true,
                request_id: Some(key.simple().to_string()),
                ..offer(key, "question")
            };
            store.accept_outbound(input, t0);
        }
        let requests = || -> i64 {
            store
                .conn
                .query_row("SELECT COUNT(*) FROM requests", [], |r| r.get(0))
                .unwrap()
        };
        assert_eq!(requests(), 2);
        // A chat that doesn't hold the message: nothing is deleted, and the answer isn't kept.
        assert_eq!(
            store.retract(asked, "other", t0).unwrap(),
            RetractStatus::Gone
        );
        assert_eq!(
            store.retract(asked, "peer", t0).unwrap(),
            RetractStatus::Removed
        );
        assert_eq!((requests(), message_count(&store, "peer")), (1, 1));

        store.conn.execute("DELETE FROM messages", []).unwrap();
        for now in [t0 + 1, t0 + PENDING_TTL_SECS + 60] {
            store.sweep(now);
            assert_eq!(
                store.retract(lapsed, "peer", now).unwrap(),
                RetractStatus::Gone
            );
            assert_eq!(
                store.retract(asked, "peer", now).unwrap(),
                RetractStatus::Removed
            );
        }
    }

    #[test]
    fn a_dead_letter_from_the_mac_ends_the_question_it_names() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        store.touch_inbox("peer", Platform::ClaudeAi, t0).unwrap();
        for asker in ["peer", "other"] {
            store
                .conn
                .execute(
                    "INSERT INTO requests(request_id, asker_chat, asker_local, target, target_local, thread, hop, preview, arrived_at)
                     VALUES (?1, ?1, 0, 'local-1', 1, '', 0, '', ?2)",
                    params![asker, t0],
                )
                .unwrap();
        }
        for named in ["peer", "other"] {
            let record =
                json!({"kind": "dead_letter", "dead": "removed by Alexander", "request_id": named});
            store.accept_sender_record(Uuid::new_v4(), "peer", &record, t0);
        }
        let open: Vec<String> = store
            .conn
            .prepare("SELECT request_id FROM requests")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        assert_eq!(open, ["other"], "only the reader's own question");
    }

    #[test]
    fn only_an_expired_key_is_dropped_and_no_message_with_it() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        store.touch_inbox("peer", Platform::ClaudeAi, t0).unwrap();
        let key = Uuid::new_v4();
        assert_eq!(
            store.accept_outbound(offer(key, "kept"), t0).status,
            OutboundAckStatus::Stored
        );
        let key_s = key.hyphenated().to_string();
        for now in [t0 + 60, t0 + PENDING_TTL_SECS + 1] {
            let tx = store.conn.unchecked_transaction().unwrap();
            drop_expired_key(&tx, &key_s, now).unwrap();
            tx.commit().unwrap();
            assert_eq!(message_count(&store, "peer"), 1);
        }
        assert!(store.lookup_outbound_key(&key_s, t0 + 60).is_none());
        let count: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM outbound_keys", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn sign_in_records_inbox_clients_and_end_unlisted_cleanup() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_796_700_000;
        let t1 = t0 + 120;
        let kept_app = "user_bound_custom-mcp-e09b03435093e9b77f05e4cb";
        let dropped_app = "user_bound_custom-mcp-0123456789abcdef01234567";

        store
            .record_sign_in("c-kept", kept_app, "gemini-web", t0)
            .unwrap();
        store
            .record_sign_in("c-kept", kept_app, "gemini-web", t1)
            .unwrap();
        store
            .record_sign_in("c-dropped", dropped_app, "gemini-web", t0)
            .unwrap();
        store
            .record_sign_in(
                "c-mixed",
                &format!("claude.ai,{dropped_app}"),
                "unknown",
                t0,
            )
            .unwrap();
        store
            .record_sign_in("c-claude", "claude.ai", "claude.ai", t0)
            .unwrap();

        store
            .touch_inbox("neon-1", Platform::GeminiWeb, t0)
            .unwrap();
        store.note_inbox_client("neon-1", "claude.ai", "wrong-via");
        store.note_inbox_client("neon-1", "gemini-web", "c-kept");

        let report = store.sign_in_report().unwrap();
        let kept_line = report
            .iter()
            .find(|line| line.contains("client=c-kept") && line.starts_with("sign-in "))
            .expect("sign-in line for c-kept");
        assert!(
            kept_line.contains(&format!("first={}", Store::fmt_ts(t0)))
                && kept_line.contains(&format!("last={}", Store::fmt_ts(t1))),
            "refresh must keep signed_in_at and advance last_token_at: {kept_line}"
        );
        assert!(kept_line.ends_with(" protocol=none"), "{kept_line}");

        // The protocol version changes the row only when it changes; unknown clients are ignored.
        store.note_protocol("c-kept", "2025-11-25", t0);
        store.note_protocol("c-kept", "2025-11-25", t1);
        store.note_protocol("c-unknown", "2026-07-28", t1);
        let protocol_line = |report: &[String]| {
            report
                .iter()
                .find(|line| line.contains("client=c-kept") && line.starts_with("sign-in "))
                .cloned()
                .unwrap()
        };
        let line = protocol_line(&store.sign_in_report().unwrap());
        assert!(
            line.ends_with(&format!(" protocol=2025-11-25 since={}", Store::fmt_ts(t0))),
            "{line}"
        );
        store.note_protocol("c-kept", "2026-07-28", t1);
        let report = store.sign_in_report().unwrap();
        let line = protocol_line(&report);
        assert!(
            line.ends_with(&format!(" protocol=2026-07-28 since={}", Store::fmt_ts(t1))),
            "{line}"
        );
        assert!(
            !report.iter().any(|line| line.contains("c-unknown")),
            "{report:?}"
        );
        assert!(
            report
                .iter()
                .any(|line| line.starts_with("inbox cloud-neon-1 via=gemini-web client=c-kept ")),
            "inbox client must ignore mismatched via and record matching via: {report:?}"
        );

        for (chat, via, client, apps) in [
            ("kept", "gemini-web", "c-kept", kept_app),
            ("dropped", "gemini-web", "c-dropped", dropped_app),
            (
                "mixed",
                "unknown",
                "c-mixed",
                &format!("claude.ai,{dropped_app}"),
            ),
            ("claude-q", "claude.ai", "c-claude", "claude.ai"),
            ("legacy", "gemini-web", "", ""),
        ] {
            let id = Uuid::new_v4();
            store
                .enqueue_pending(
                    &PendingMacItem {
                        id,
                        chat: chat.into(),
                        via: via.into(),
                        op_kind: "send".into(),
                        target: "@onboarding".into(),
                        text: format!("msg {chat}"),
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
                    t0,
                )
                .unwrap();
        }

        let (dropped_pending, dropped_sign_ins) = store
            .end_unlisted(&|app| app == "claude.ai" || app == kept_app)
            .unwrap();
        assert_eq!((dropped_pending, dropped_sign_ins), (2, 2));

        let remaining: Vec<String> = store
            .list_pending()
            .into_iter()
            .map(|item| item.chat)
            .collect();
        assert_eq!(remaining, vec!["kept", "claude-q", "legacy"]);

        let after_report = store.sign_in_report().unwrap();
        assert!(
            !after_report
                .iter()
                .any(|line| line.contains("c-dropped") || line.contains("c-mixed")),
            "{after_report:?}"
        );

        assert_eq!(store.delete_pending_via("gemini-web").unwrap(), 2);
        let remaining: Vec<String> = store
            .list_pending()
            .into_iter()
            .map(|item| item.chat)
            .collect();
        assert_eq!(remaining, vec!["claude-q"]);
    }

    fn blob_rows(store: &Store) -> Vec<(String, i64, i64)> {
        let mut stmt = store
            .conn
            .prepare("SELECT sha256, bytes, created_at FROM blobs ORDER BY sha256")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    fn long_blob(text: &str) -> OutboundBlob {
        OutboundBlob {
            sha256: crate::protocol::sha256_hex(text),
            text: text.into(),
        }
    }

    #[test]
    fn a_blob_is_stored_once_and_lives_as_long_as_its_newest_mail() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        let text = "long text ".repeat(2_000);
        let sha = crate::protocol::sha256_hex(&text);
        store.save_blob(&sha, &text, t0).unwrap();
        store.save_blob(&sha, &text, t0 + 50).unwrap();
        // An older time never moves it back.
        store.save_blob(&sha, &text, t0 + 10).unwrap();
        assert_eq!(blob_rows(&store), vec![(sha.clone(), 20_000, t0 + 50)]);
        assert_eq!(store.load_blob(&sha).as_deref(), Some(text.as_str()));
        assert_eq!(store.load_blob(&"0".repeat(64)), None);
    }

    #[test]
    fn outbound_with_a_blob_stores_the_short_body_and_the_text_together() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        store.touch_inbox("peer", Platform::ClaudeAi, t0).unwrap();
        let text = "Spec\n".to_owned() + &"y".repeat(20_000);
        let spilled = crate::protocol::spill(&text);
        let key = Uuid::new_v4();
        let mut input = offer(key, &spilled.short);
        input.blob = Some(long_blob(&text));
        assert_eq!(
            store.accept_outbound(input.clone(), t0).status,
            OutboundAckStatus::Stored
        );
        // A retry of the same key is the same message, and the text stays one row.
        assert_eq!(
            store.accept_outbound(input, t0 + 1).status,
            OutboundAckStatus::Stored
        );
        let mut again = offer(Uuid::new_v4(), &spilled.short);
        again.blob = Some(long_blob(&text));
        assert_eq!(
            store.accept_outbound(again, t0 + 2).status,
            OutboundAckStatus::Stored
        );
        assert_eq!(
            blob_rows(&store),
            vec![(spilled.sha256.clone(), 20_005, t0 + 2)]
        );
        let records = store.pop_messages("peer", t0 + 3, false);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0]["text"], spilled.short);
        assert_eq!(
            records[0]["blob"],
            json!({"sha256": spilled.sha256, "bytes": 20_005})
        );
        assert_eq!(store.load_blob(&spilled.sha256), Some(text));

        // Without a blob the record has no blob field, as before 2026-12-11.
        assert_eq!(
            store
                .accept_outbound(offer(Uuid::new_v4(), "plain"), t0 + 4)
                .status,
            OutboundAckStatus::Stored
        );
        let plain = store.pop_messages("peer", t0 + 5, false);
        assert_eq!(plain[0]["text"], "plain");
        assert!(plain[0].get("blob").is_none());
    }

    #[test]
    fn a_bad_blob_is_rejected_and_stores_neither_mail_nor_text() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        store.touch_inbox("peer", Platform::ClaudeAi, t0).unwrap();
        let text = "z".repeat(17_000);
        let cases = [
            (
                OutboundBlob {
                    sha256: crate::protocol::sha256_hex("other"),
                    text: text.clone(),
                },
                "blob sha256 does not match its text",
            ),
            (
                OutboundBlob {
                    sha256: crate::protocol::sha256_hex(&text).to_uppercase(),
                    text: text.clone(),
                },
                "blob sha256 must be 64 lowercase hex digits",
            ),
            (
                long_blob(&"x".repeat(crate::protocol::BLOB_MAX + 1)),
                "blob text is over 262,144 UTF-8 bytes",
            ),
            (
                long_blob("with\0nul"),
                "blob text must hold text other than whitespace, without NUL",
            ),
        ];
        for (blob, reason) in cases {
            let mut input = offer(Uuid::new_v4(), "short body");
            input.blob = Some(blob);
            let ack = store.accept_outbound(input, t0);
            assert_eq!(ack.status, OutboundAckStatus::Rejected, "{reason}");
            assert_eq!(ack.error_code.as_deref(), Some("invalid_blob"), "{reason}");
            assert_eq!(ack.reason.as_deref(), Some(reason));
        }
        assert_eq!(message_count(&store, "peer"), 0);
        assert!(blob_rows(&store).is_empty());
    }

    #[test]
    fn sweep_drops_a_week_old_blob_once_no_stored_mail_names_it() {
        let store = Store::open_memory().unwrap();
        let t0 = 1_700_000_000;
        store.touch_inbox("peer", Platform::ClaudeAi, t0).unwrap();
        let named = "n".repeat(17_000);
        let spilled = crate::protocol::spill(&named);
        let mut input = offer(Uuid::new_v4(), &spilled.short);
        input.blob = Some(long_blob(&named));
        store.accept_outbound(input, t0);
        let loose = "l".repeat(17_000);
        let loose_sha = crate::protocol::sha256_hex(&loose);
        store.save_blob(&loose_sha, &loose, t0).unwrap();

        // Within 7 days both stay.
        let _ = store.sweep(t0 + PENDING_TTL_SECS);
        assert_eq!(blob_rows(&store).len(), 2);
        // After 7 days the loose one goes; the one an unread mail names stays.
        store
            .touch_inbox("peer", Platform::ClaudeAi, t0 + PENDING_TTL_SECS)
            .unwrap();
        let _ = store.sweep(t0 + PENDING_TTL_SECS + 1);
        let left: Vec<String> = blob_rows(&store).into_iter().map(|row| row.0).collect();
        assert_eq!(left, vec![spilled.sha256.clone()]);
        // Read and past 7 days, the mail goes and its text with it.
        store.pop_messages("peer", t0 + PENDING_TTL_SECS + 2, false);
        let _ = store.sweep(t0 + PENDING_TTL_SECS + 3);
        assert!(blob_rows(&store).is_empty());
    }
}
