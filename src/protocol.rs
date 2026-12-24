use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::oauth::{ClientTag, Platform};

pub const VERSION_V1: u8 = 1;
pub const VERSION_V2: u8 = 2;
pub const VERSION: u8 = VERSION_V2;
pub const MAX_TEXT: usize = 16_000;
/// The longest message that crosses the relay, in UTF-8 bytes (since 2026-12-11). A mail body
/// stays within `MAX_TEXT`: a longer text travels as a blob, stored once under its SHA-256, and
/// the mail carries the short body `spill` makes. agent-mail on the Mac does the same with its
/// own `LIMIT` (dotfiles `mail.py`, 008855e).
pub const BLOB_MAX: usize = 262_144;
/// How much of a blob one `mail_blob` call returns, in UTF-8 bytes, cut back to a character
/// boundary: two mail bodies, so a slice fits a tool result as a mail does.
pub const BLOB_SLICE: usize = 32_000;
/// The short body keeps the first non-empty line, cut to this many characters (`mail.py`).
pub const BLOB_FIRST_LINE: usize = 1_000;
pub const MAX_TO: usize = 256;
pub const MAX_WAIT_SECONDS: u8 = 25;
pub const PENDING_TTL_SECS: i64 = 7 * 86_400;
/// How long the relay can confirm a hosted message (`carried`, `GET /confirm`): up to 7 days
/// queued here, up to 7 held on the Mac, and a day to spare.
pub const CARRIED_TTL_SECS: i64 = 15 * 86_400;
pub const REQUEST_TTL_SECS: i64 = 86_400;
pub const THREAD_IDLE_TTL_SECS: i64 = 600;
/// Default recency window for `mail_roster`'s `hosted` list when an inbox has no unread mail and
/// no open requests (7-day SQLite retention and platform binding stay unchanged).
pub const HOSTED_ACTIVE_WINDOW_SECS: i64 = 2 * 3600;
/// Step in which a hosted chat's `last_call_at` reaches the Mac: a touch that moves it into a new
/// step pushes `hosted_roster`, so a chat that calls again after `HOSTED_ACTIVE_WINDOW_SECS` with no
/// unread mail and no open requests shows in Vitals at once, and an active chat costs at most four
/// pushes an hour. Vitals' copy is at most one step behind (2026-12-21).
pub const HOSTED_RECENCY_STEP_SECS: i64 = 15 * 60;
/// Continuous `macOnline == true` absence from the mirrored local roster before an open hosted
/// request to a vanished local peer is reaped with `recipient_gone`.
pub const RECIPIENT_GONE_GRACE_SECS: i64 = 60;
/// Post-reconnect settle window before liveness reaping may fire, so a fresh Vitals connect never
/// reaps on its initial snapshot.
pub const RECONNECT_LIVENESS_SETTLE_SECS: i64 = 15;
pub const LIVENESS_TICK_SECS: u64 = 15;
pub const MAX_CANCEL_REASON: usize = 200;
/// The largest picture `mac_look` passes on, in base64 characters (105,000 bytes of JPEG). claude.ai
/// takes a tool result of about 150,000 characters (claude.com/docs/connectors/building, read
/// 2026-12-24) and does not say that a picture counts less than text; `/link` takes 32 MiB. Vitals
/// lowers the quality until a picture fits (`LookRules.maxBytes`).
pub const LOOK_MAX_BASE64: usize = 140_000;
/// The one line beside a picture, or the sentence in place of it.
const LOOK_MAX_LINE: usize = 1_000;
/// Hops `0..HOP_LIMIT` deliver; `mail.py`'s `HOP_LIMIT` must match.
pub const HOP_LIMIT: u8 = 12;
pub const RETRY_INTERVAL_SECS: u64 = 60;

pub const KEY_REQUIRED_ERROR: &str =
    "key required: add key, a new UUID for this message, and repeat the same key if you retry";
pub const KEY_WARNING: &str = "key will be required in a future update";
pub const KEY_CONFLICT_ERROR: &str = "delivery key already used for a different target or message";
pub const HOP_LIMIT_ERROR: &str = "hop limit: Alexander was told";
pub const UNVERIFIED_BROADCAST_ERROR: &str =
    "unverified platform cannot broadcast; send to one address";
pub const RELEASED_NOTE: &str = "released by Alexander";

fn default_wait_seconds() -> u8 {
    MAX_WAIT_SECONDS
}

pub fn is_valid_chat_name(chat: &str) -> bool {
    let lower_or_digit = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    !chat.is_empty()
        && chat.len() <= 32
        && lower_or_digit(chat.as_bytes()[0])
        && chat
            .bytes()
            .all(|byte| lower_or_digit(byte) || byte == b'-')
}

pub fn is_valid_text(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= MAX_TEXT && !text.contains('\0')
}

/// A mail text a hosted chat may send: like `is_valid_text`, up to `BLOB_MAX` bytes.
pub fn is_valid_mail_text(text: &str) -> bool {
    !text.trim().is_empty() && text.len() <= BLOB_MAX && !text.contains('\0')
}

/// Lowercase hex of the SHA-256 of the text's UTF-8 bytes, as `shasum -a 256` prints it.
pub fn sha256_hex(text: &str) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(64);
    for byte in Sha256::digest(text.as_bytes()) {
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// The 64 hex digits of a SHA-256 as a caller wrote them, trimmed and lowercased; `None` for
/// anything else.
pub fn normalize_sha256(raw: &str) -> Option<String> {
    let key = raw.trim().to_ascii_lowercase();
    (key.len() == 64 && key.bytes().all(|b| b.is_ascii_hexdigit())).then_some(key)
}

/// A long message: its SHA-256, its size and the short body a mail carries instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Spilled {
    pub sha256: String,
    pub bytes: usize,
    pub short: String,
}

/// The short body of a long text, byte for byte as agent-mail's `spill()` writes it (dotfiles
/// `src/skills/agent-messaging/mail.py`, 008855e): the first non-empty line, cut to
/// `BLOB_FIRST_LINE` characters, then the size and the command that prints the rest. Hosted
/// chats read that command as `mail_blob` (its tool description says so). tests/spill_cases.json
/// holds cases generated from `mail.py`; the two change together.
pub fn spill(text: &str) -> Spilled {
    let sha256 = sha256_hex(text);
    let short = format!(
        "{}\nLong message: {} UTF-8 bytes, over the {}-byte mail limit. Read all of it with: agent-mail blob {sha256}",
        first_line_preview(text, BLOB_FIRST_LINE),
        thousands(text.len()),
        thousands(MAX_TEXT),
    );
    Spilled {
        sha256,
        bytes: text.len(),
        short,
    }
}

/// Python's `str.isspace()`: Rust's `char::is_whitespace` plus U+001C to U+001F.
fn py_space(c: char) -> bool {
    c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c)
}

/// The characters Python's `str.splitlines()` ends a line at. `\r\n` splits twice here, which
/// only adds an empty line, and empty lines are skipped.
fn py_line_break(c: char) -> bool {
    matches!(
        c,
        '\n' | '\r'
            | '\u{0b}'
            | '\u{0c}'
            | '\u{1c}'
            | '\u{1d}'
            | '\u{1e}'
            | '\u{85}'
            | '\u{2028}'
            | '\u{2029}'
    )
}

/// `mail.py`'s `first_line_preview`: the first line that is not empty after `strip()`, cut to
/// `max_len` characters (code points) with `...`.
fn first_line_preview(text: &str, max_len: usize) -> String {
    let line = text
        .split(py_line_break)
        .map(|line| line.trim_matches(py_space))
        .find(|line| !line.is_empty())
        .unwrap_or_else(|| text.trim_matches(py_space));
    if line.chars().count() <= max_len {
        return line.to_owned();
    }
    let cut: String = line.chars().take(max_len - 3).collect();
    format!("{}...", cut.trim_end_matches(py_space))
}

/// A count with commas between thousands, as Python's `{n:,}`.
pub fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, ch) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// The hash a short body names in its last line (`Read all of it with: agent-mail blob <sha256>`),
/// or `None` for any other text.
pub fn named_blob(text: &str) -> Option<&str> {
    let (_, hash) = text
        .trim_end()
        .rsplit_once("Read all of it with: agent-mail blob ")?;
    (hash.len() == 64
        && hash
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
    .then_some(hash)
}

/// The full text of a long message from the Mac, next to its short body in `outbound_deliver`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OutboundBlob {
    pub sha256: String,
    pub text: String,
}

impl OutboundBlob {
    /// A blob the relay stores: a lowercase SHA-256 that matches the text, which holds
    /// something besides whitespace, no NUL and at most `BLOB_MAX` bytes.
    pub fn check(&self) -> Result<(), &'static str> {
        if self.sha256.len() != 64
            || !self
                .sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Err("blob sha256 must be 64 lowercase hex digits");
        }
        if self.text.trim().is_empty() || self.text.contains('\0') {
            return Err("blob text must hold text other than whitespace, without NUL");
        }
        if self.text.len() > BLOB_MAX {
            return Err("blob text is over 262,144 UTF-8 bytes");
        }
        if sha256_hex(&self.text) != self.sha256 {
            return Err("blob sha256 does not match its text");
        }
        Ok(())
    }
}

/// What Vitals answers to `mac_look`: a sentence, and the picture when there is one. It lives in
/// memory from the link's frame to the tool result and nowhere else, so it has no `Debug`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LookAnswer {
    pub text: String,
    #[serde(default)]
    pub image: Option<LookImage>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LookImage {
    pub mime_type: String,
    pub data: String,
}

pub const LOOK_BAD_ANSWER: &str = "The Mac answered with something other than a JPEG that fits a tool \
    result, so there is no picture. Tell Alexander that.";

impl LookAnswer {
    /// The Mac's answer when it is one line of text and at most one JPEG within the limit.
    pub fn read(data: Value) -> Result<Self, &'static str> {
        let answer: Self = serde_json::from_value(data).map_err(|_| LOOK_BAD_ANSWER)?;
        let text = &answer.text;
        // Base64 of the bytes FF D8 FF, with which every JPEG starts.
        let fits = |image: &LookImage| {
            image.mime_type == "image/jpeg"
                && image.data.len() <= LOOK_MAX_BASE64
                && image.data.starts_with("/9j/")
        };
        if text.trim().is_empty()
            || text.len() > LOOK_MAX_LINE
            || text.contains(['\n', '\0'])
            || !answer.image.as_ref().is_none_or(fits)
        {
            return Err(LOOK_BAD_ANSWER);
        }
        Ok(answer)
    }
}

pub fn is_valid_reply_id(reply_id: &str) -> bool {
    let is_lower_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    if reply_id.len() == 32 && reply_id.bytes().all(is_lower_hex) {
        return true;
    }
    reply_id.len() == 36
        && reply_id.bytes().all(|b| is_lower_hex(b) || b == b'-')
        && Uuid::parse_str(reply_id).is_ok_and(|u| u.hyphenated().to_string() == reply_id)
}

pub fn hosted_target_chat(to: &str) -> Option<&str> {
    let bare = to.trim().trim_start_matches('@');
    let name = bare.strip_prefix("cloud-")?;
    is_valid_chat_name(name).then_some(name)
}

pub fn normalize_target(to: &str) -> String {
    to.trim().trim_start_matches('@').to_owned()
}

pub fn is_broadcast(to: &str) -> bool {
    matches!(to.trim(), "all" | "@all")
}

pub fn preview_line(text: &str) -> String {
    let first = text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("");
    let mut out = String::new();
    for ch in first.chars().take(120) {
        out.push(ch);
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "name", content = "arguments", rename_all = "snake_case")]
pub enum Operation {
    ChecklistUpdate {
        chat: String,
        list: Uuid,
        action: ChecklistAction,
        item: String,
        /// The new wording, with `edit` only (`validate`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        /// The platform of the caller's token, stamped by the relay as for mail. Vitals counts a
        /// write from `claude.ai` or `gemini-web` as Alexander's own (since 2026-12-21).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<String>,
        /// Relay-only projection flag: when false (default), return a compact receipt matching
        /// `vitals checklist` CLI defaults while still merging the full checklist into the mirror.
        #[serde(default, skip_serializing)]
        full: bool,
    },
    MailSend {
        chat: String,
        to: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hop: Option<u8>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        queued: bool,
        #[serde(default)]
        request_reply: bool,
        /// One recipient answers before its next tool call (`agent-mail send --urgent`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        urgent: bool,
        /// Wake one idle recipient although its prompt cache is cold. Without it the Mac
        /// refuses such a send and names the idle time and who is live instead.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        wake_cold: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        in_reply_to: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        released: Option<String>,
        /// The relay's ID for this request (32 hex, agent-mail's tag form), so the receipt a
        /// hosted asker gets before the Mac sees the mail names the ID the answer will carry.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<String>,
        /// Relay-only: optional open request ID owned by `chat` that this send supersedes.
        #[serde(default, skip_serializing)]
        replaces: Option<String>,
    },
    MailCancel {
        chat: String,
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    MailRead {
        chat: String,
    },
    MailWait {
        chat: String,
        #[serde(default = "default_wait_seconds")]
        seconds: u8,
    },
    MailReply {
        chat: String,
        reply_id: String,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<Uuid>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        hop: Option<u8>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        queued: bool,
    },
    /// A picture of the Mac's screen for a claude.ai chat that Alexander asked to look
    /// (2026-12-24). Only a Vitals whose snapshot says `mac_look` knows it.
    MacLook {
        chat: String,
        /// All displays in place of the window in front.
        #[serde(default)]
        all_displays: bool,
        /// The platform of the caller's token, stamped by the relay; Vitals checks it again.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        via: Option<String>,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecklistAction {
    Add,
    Check,
    Uncheck,
    /// The item waits for Alexander from now on (Vitals shows it under Waiting for you).
    AssignHuman,
    /// The item is an agent's again.
    AssignAgents,
    /// Replace the item's wording with `text`; its ID stays.
    Edit,
    /// Take the item off the list.
    Remove,
}

impl ChecklistAction {
    /// Whether only a Vitals whose snapshot says `checklist_edit` knows this action. An older
    /// one can't decode the call and drops the link.
    pub fn needs_checklist_edit(&self) -> bool {
        matches!(self, Self::Edit | Self::Remove)
    }
}

impl Operation {
    /// Erase any server-owned provenance or routing fields before processing MCP caller input.
    pub fn clear_caller_provenance(&mut self) {
        match self {
            Self::MailSend {
                via,
                thread,
                hop,
                queued,
                in_reply_to,
                released,
                request_id,
                ..
            } => {
                *via = None;
                *thread = None;
                *hop = None;
                *queued = false;
                *in_reply_to = None;
                *released = None;
                *request_id = None;
            }
            Self::MailReply {
                via,
                thread,
                hop,
                queued,
                ..
            } => {
                *via = None;
                *thread = None;
                *hop = None;
                *queued = false;
            }
            Self::ChecklistUpdate { via, .. } | Self::MacLook { via, .. } => *via = None,
            Self::MailCancel { .. } | Self::MailRead { .. } | Self::MailWait { .. } => {}
        }
    }

    /// Return a copy stripped of v2-only fields for a legacy v1 Vitals link.
    pub fn for_v1_link(&self) -> Self {
        let mut copy = self.clone();
        copy.clear_caller_provenance();
        match &mut copy {
            Self::MailSend { key, .. } | Self::MailReply { key, .. } => *key = None,
            _ => {}
        }
        copy
    }

    pub fn chat(&self) -> &str {
        match self {
            Self::ChecklistUpdate { chat, .. }
            | Self::MailSend { chat, .. }
            | Self::MailCancel { chat, .. }
            | Self::MailRead { chat }
            | Self::MailWait { chat, .. }
            | Self::MailReply { chat, .. }
            | Self::MacLook { chat, .. } => chat,
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if !is_valid_chat_name(self.chat()) {
            return Err("chat must be a short lowercase name");
        }

        match self {
            Self::ChecklistUpdate {
                action: ChecklistAction::Add,
                item,
                ..
            } if !is_valid_text(item) => Err("invalid checklist item text"),
            Self::ChecklistUpdate {
                action:
                    ChecklistAction::Check
                    | ChecklistAction::Uncheck
                    | ChecklistAction::AssignHuman
                    | ChecklistAction::AssignAgents
                    | ChecklistAction::Edit
                    | ChecklistAction::Remove,
                item,
                ..
            } if Uuid::parse_str(item).is_err() => Err("item must be a UUID"),
            Self::ChecklistUpdate {
                action: ChecklistAction::Edit,
                text,
                ..
            } => match text {
                None => Err("edit needs text, the item's new wording"),
                Some(text) if !is_valid_text(text) => Err("invalid checklist item text"),
                Some(_) => Ok(()),
            },
            Self::ChecklistUpdate { text: Some(_), .. } => {
                Err("text goes with edit only; add takes the wording in item")
            }
            Self::MailSend {
                to, urgent: true, ..
            } if is_broadcast(to) => Err("urgent needs one address, not all"),
            Self::MailSend {
                to,
                wake_cold: true,
                ..
            } if is_broadcast(to) => Err("wake_cold needs one address, not all"),
            Self::MailSend {
                replaces: Some(req_id),
                ..
            } if !is_valid_reply_id(req_id) => Err("replaces must be a valid request ID"),
            Self::MailSend { to, text, .. }
                if to.len() > MAX_TO || !is_valid_text(to) || !is_valid_mail_text(text) =>
            {
                Err("invalid mail address or message")
            }
            Self::MailCancel { request_id, .. } if !is_valid_reply_id(request_id) => {
                Err("invalid request ID")
            }
            Self::MailCancel {
                reason: Some(reason),
                ..
            } if reason.trim().is_empty()
                || reason.len() > MAX_CANCEL_REASON
                || reason.contains('\0') =>
            {
                Err("invalid cancel reason")
            }
            Self::MailWait { seconds, .. } if !(1..=MAX_WAIT_SECONDS).contains(seconds) => {
                Err("seconds must be an integer from 1 to 25")
            }
            Self::MailReply { reply_id, text, .. }
                if !is_valid_reply_id(reply_id) || !is_valid_mail_text(text) =>
            {
                Err("invalid reply ID or message")
            }
            _ => Ok(()),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostedInboxEntry {
    pub name: String,
    pub address: String,
    pub via: String,
    pub last_call_at: String,
    #[serde(default)]
    pub unread_count: i64,
    #[serde(default)]
    pub open_requests: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutboundAckStatus {
    Stored,
    Rejected,
    Retry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StoppedAction {
    Continue,
    Dismiss,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RelayNotice {
    pub notice_id: Uuid,
    pub kind: String,
    pub message_id: Uuid,
    pub sender: String,
    pub via: String,
    pub recipient: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_id: Option<String>,
    pub preview: String,
    pub created_at: String,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Checklist {
    pub id: Uuid,
    pub title: String,
    pub workspace: String,
    pub revision: u64,
    #[serde(rename = "updatedAt")]
    pub updated_at: String,
    #[serde(rename = "finishedAt")]
    pub finished_at: Option<String>,
    pub items: Vec<ChecklistItem>,
    pub audit: Vec<ChecklistEvent>,
    #[serde(flatten)]
    pub other: serde_json::Map<String, Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ChecklistItem {
    pub done: bool,
    #[serde(flatten)]
    pub other: serde_json::Map<String, Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ChecklistEvent {
    pub revision: u64,
    pub actor: ChecklistActor,
    #[serde(flatten)]
    pub other: serde_json::Map<String, Value>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct ChecklistActor {
    pub human: bool,
    #[serde(flatten)]
    pub other: serde_json::Map<String, Value>,
}

/// One of the Mac's two instruction files as Vitals read it from its installed path:
/// `~/.claude/CLAUDE.md` for platform `claude.ai`, `~/.config/hosted-rules/gemini-web.md` for
/// `gemini-web` (since Vitals 2d8de40, 2026-12-16; agy's `~/.gemini/GEMINI.md` before).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RulesFile {
    pub platform: String,
    pub text: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromMac {
    Snapshot {
        version: u8,
        checklists: Vec<Checklist>,
        roster: Vec<Value>,
        /// Absent from a Vitals older than 2026-12-08, which leaves the stored rules as they are.
        #[serde(default)]
        rules: Vec<RulesFile>,
        /// The longest mail text this Vitals takes in a `mail_send` or `mail_reply` call. Absent
        /// from a Vitals older than 2026-12-11, which takes `MAX_TEXT`; the relay then refuses a
        /// longer hosted send itself instead of passing it on.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blob_max: Option<usize>,
        /// Whether this Vitals takes `edit` and `remove` in `checklist_update`. Absent from a
        /// Vitals older than 2026-12-21; the relay then refuses both itself.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        checklist_edit: bool,
        /// Whether this Vitals knows the call `mac_look`. Absent from a Vitals older than
        /// 2026-12-24, which can't decode the call and drops the link; the relay then answers
        /// itself. It does not say whether Alexander has the camera on.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mac_look: bool,
    },
    /// The Mac's rules again, after one of the two files changed on disk.
    Rules {
        rules: Vec<RulesFile>,
    },
    Checklists {
        checklists: Vec<Checklist>,
    },
    Roster {
        roster: Vec<Value>,
    },
    Result {
        id: Uuid,
        result: Outcome,
        #[serde(default)]
        checklist: Option<Checklist>,
    },
    OutboundDeliver {
        key: Uuid,
        sender: String,
        to_chat: String,
        text: String,
        thread: String,
        hop: u8,
        #[serde(default)]
        request_reply: bool,
        #[serde(default)]
        request_id: Option<String>,
        #[serde(default)]
        urgent: bool,
        #[serde(default)]
        in_reply_to: Option<String>,
        #[serde(default)]
        released: Option<String>,
        /// The full text when `text` is the short body of a long message (Vitals since
        /// 2026-12-11, which sends it only after a `hosted_roster` named `blob_max`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blob: Option<OutboundBlob>,
    },
    SenderRecord {
        key: Uuid,
        to_chat: String,
        record: Value,
    },
    NoticesAck {
        notice_ids: Vec<Uuid>,
    },
    ContinueStopped {
        message_id: Uuid,
        action: StoppedAction,
    },
    CancelRequest {
        request_id: String,
        reason: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ToMac {
    Call {
        id: Uuid,
        deadline_ms: i64,
        operation: Operation,
    },
    Heartbeat,
    HostedRoster {
        inboxes: Vec<HostedInboxEntry>,
        /// The longest blob text `outbound_deliver` may carry (`BLOB_MAX`, since 2026-12-11).
        /// A Vitals sends a long message to a hosted inbox only after a roster that names it,
        /// so a relay without blobs never gets one.
        blob_max: usize,
    },
    OutboundAck {
        key: Uuid,
        status: OutboundAckStatus,
        error_code: Option<String>,
        reason: Option<String>,
    },
    Notices {
        items: Vec<RelayNotice>,
    },
    CancelRequest {
        request_id: String,
        reason: String,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    Ok {
        data: Value,
    },
    Error {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        code: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        retryable: Option<bool>,
    },
}

pub enum Read {
    Summaries {
        include_finished: bool,
    },
    Checklist {
        id: Uuid,
        include_audit: bool,
    },
    Changes {
        list: Uuid,
        revision: u64,
    },
    Roster {
        include_stale: bool,
    },
    /// The rules file of the caller's platform; the platform comes from the signed token.
    Rules(Platform),
    /// A slice of a long message the relay stores, from `offset` (UTF-8 bytes), for the
    /// caller's own inbox `chat`; `client` is recorded as for other calls on that inbox.
    Blob {
        chat: String,
        via: Platform,
        client: ClientTag,
        sha256: String,
        offset: usize,
    },
    /// Whether the relay took this message from a signed-in hosted chat for a local inbox
    /// (`GET /confirm`). Answers JSON null when it did not.
    Confirm {
        chat: String,
        id: Uuid,
        sha256: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_look_answer_is_one_line_and_at_most_one_jpeg_within_the_limit() {
        let image = |mime: &str, data: String| json!({"text": "Safari", "image": {"mimeType": mime, "data": data}});
        let jpeg = |len: usize| format!("/9j/{}", "A".repeat(len - 4));
        let read = |data: Value| LookAnswer::read(data).map(|answer| answer.image.is_some());

        assert_eq!(read(json!({"text": "The camera is off."})), Ok(false));
        assert_eq!(read(image("image/jpeg", jpeg(LOOK_MAX_BASE64))), Ok(true));
        for refused in [
            image("image/jpeg", jpeg(LOOK_MAX_BASE64 + 1)),
            image("image/png", jpeg(400)),
            image("image/jpeg", "iVBORw0KGgo=".into()),
            image("image/jpeg", String::new()),
            json!({"text": ""}),
            json!({"text": "two\nlines"}),
            json!({"text": "x".repeat(LOOK_MAX_LINE + 1)}),
            json!({"text": "Safari", "path": "/tmp/look.jpg"}),
            json!({"image": {"mimeType": "image/jpeg", "data": jpeg(400)}}),
            json!("a string"),
        ] {
            assert_eq!(read(refused), Err(LOOK_BAD_ANSWER));
        }
    }

    fn update(action: &str, item: &str) -> Result<Operation, serde_json::Error> {
        serde_json::from_value(json!({
            "name": "checklist_update",
            "arguments": {
                "chat": "fixture",
                "list": "0d0a2e9c-5f0b-4d53-9a35-8a1c1b0a7e11",
                "action": action,
                "item": item,
            }
        }))
    }

    #[test]
    fn assigning_names_the_item_by_its_id() {
        let id = "7f2b6a51-3c1e-4d2a-9b77-2d1f0c9e4a10";
        for action in ["assign_human", "assign_agents", "check", "uncheck"] {
            assert_eq!(update(action, id).unwrap().validate(), Ok(()), "{action}");
            assert_eq!(
                update(action, "Human: choose the day").unwrap().validate(),
                Err("item must be a UUID"),
                "{action}"
            );
        }
        assert_eq!(
            update("add", "Human: choose the day").unwrap().validate(),
            Ok(())
        );
        assert!(update("assign", id).is_err());

        let sent = serde_json::to_value(update("assign_human", id).unwrap()).unwrap();
        assert_eq!(sent["arguments"]["action"], "assign_human");
    }

    #[test]
    fn reply_id_accepts_32_hex_and_canonical_uuid() {
        assert!(is_valid_reply_id("0123456789abcdef0123456789abcdef"));
        assert!(is_valid_reply_id("550e8400-e29b-41d4-a716-446655440000"));
        assert!(!is_valid_reply_id("550E8400-E29B-41D4-A716-446655440000"));
        assert!(!is_valid_reply_id("not-a-valid-id"));
    }
}
