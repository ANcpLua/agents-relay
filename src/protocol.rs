use std::collections::HashMap;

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
/// What one answer to a hosted chat holds at most, unless the chat asks for `unlimited`: rows (mails,
/// checklists) and bytes of JSON. Alexander named 10 to 20 mails and about 30k on 2026-12-27. Until
/// then `mail_read` handed over a whole inbox, each mail up to `MAX_TEXT`, and marked all of it read.
pub const ANSWER_ROWS: usize = 20;
pub const ANSWER_BYTES: usize = 30_000;

/// Counts what goes into one answer. The first row always fits, so every answer gets on.
pub struct Room {
    rows: usize,
    bytes: usize,
    empty: bool,
}

impl Room {
    pub fn new(unlimited: bool) -> Self {
        if unlimited {
            Self::of(usize::MAX, usize::MAX)
        } else {
            Self::of(ANSWER_ROWS, ANSWER_BYTES)
        }
    }

    pub fn of(rows: usize, bytes: usize) -> Self {
        Self {
            rows,
            bytes,
            empty: true,
        }
    }

    /// Whether a row of `bytes` still fits; if so it is counted.
    pub fn takes(&mut self, bytes: usize) -> bool {
        if !self.empty && (self.rows == 0 || bytes > self.bytes) {
            return false;
        }
        self.empty = false;
        self.rows = self.rows.saturating_sub(1);
        self.bytes = self.bytes.saturating_sub(bytes);
        true
    }

    /// How many of `rows` fit, from the first on.
    pub fn fit<'a, T: Serialize + 'a>(&mut self, rows: impl IntoIterator<Item = &'a T>) -> usize {
        rows.into_iter()
            .take_while(|row| self.takes(serde_json::to_string(row).map_or(0, |json| json.len())))
            .count()
    }
}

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

pub fn is_valid_reply_id(reply_id: &str) -> bool {
    let is_lower_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    if reply_id.len() == 32 && reply_id.bytes().all(is_lower_hex) {
        return true;
    }
    reply_id.len() == 36
        && reply_id.bytes().all(|b| is_lower_hex(b) || b == b'-')
        && Uuid::parse_str(reply_id).is_ok_and(|u| u.hyphenated().to_string() == reply_id)
}

/// A hosted chat that Alexander talks to, `cloud-07` (since 2026-12-24).
pub const CHIEF: &str = "Chief";
/// A hosted chat that first heard of its job by mail with an order, `cloudOrchestrator-07`.
pub const ORCHESTRATOR: &str = "Orchestrator";

/// How a hosted chat is shown: `cloud-07` or `cloudOrchestrator-07`. The number is the chat, the
/// role in front of it says what it does.
pub fn spell_hosted(n: i64, role: &str) -> String {
    let role = if role == ORCHESTRATOR { role } else { "" };
    format!("cloud{role}-{n:02}")
}

/// The number in a hosted address, whatever role stands before it and in any case: `@cloud-07` still
/// names the chat that is shown as `cloudOrchestrator-07`. `None` for `cloud-<chat>`.
pub fn hosted_number(to: &str) -> Option<i64> {
    let bare = to.trim().trim_start_matches('@').to_ascii_lowercase();
    let digits = bare
        .strip_prefix("cloud-")
        .or_else(|| bare.strip_prefix("cloudorchestrator-"))?;
    // One too long for a number belongs to nobody, and still is no chat name.
    is_number(digits).then(|| digits.parse().unwrap_or(i64::MAX))
}

/// Whether a chat name is all digits, as only the number in an address is.
fn is_number(name: &str) -> bool {
    !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit())
}

/// Why a caller's `chat` is no chat name: malformed, or an address with a number, which would open a
/// second inbox beside the caller's own.
pub fn chat_name_error(chat: &str) -> Option<&'static str> {
    if !is_valid_chat_name(chat) {
        return Some("chat must be a short lowercase name");
    }
    (is_number(chat) || hosted_number(chat).is_some()).then_some(
        "chat takes this conversation's chat name, such as opus-relay-7k2p, and not its address \
         @cloud-07; the chat field of your first receipt has it, and mail_roster lists it as name",
    )
}

/// Who gave the order in a mail text: the first address of its last `Report to:` (`Bericht an:`)
/// line, or of the first one when several stand directly below each other. `@a || @b` is a chain
/// in which `@b` gave the order. The same as the first of agent-mail's `work_order_targets`
/// (dotfiles `mail_addressing.py`); tests/order_cases.json holds cases generated from it.
pub fn order_giver(text: &str) -> Option<String> {
    let mut giver = None;
    for line in text.split('\n').rev() {
        match line_giver(line) {
            Some(found) => giver = Some(found),
            None if giver.is_some() => break,
            None => {}
        }
    }
    giver
}

/// The orderer as an address to show: without quotes, `@` or a ` [ref]`, a hosted one in lower case.
/// `None` for what is no plain address, because everyone who reads the roster would get that text.
pub fn plain_giver(giver: &str) -> Option<String> {
    let bare = giver.split(" [").next()?.trim_start_matches('@');
    let bare = bare.trim_matches('"');
    let plain = (1..=128).contains(&bare.len())
        && bare
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '.'));
    let hosted = bare
        .get(..6)
        .is_some_and(|start| start.eq_ignore_ascii_case("cloud-"));
    plain.then(|| {
        if hosted {
            bare.to_ascii_lowercase()
        } else {
            bare.to_owned()
        }
    })
}

/// What ends a sentence and not an address, as in agent-mail.
const SENTENCE_END: [char; 5] = ['.', ':', ')', '!', '?'];

fn line_giver(line: &str) -> Option<String> {
    let rest = line.trim_start_matches([' ', '\t', '>', '*', '_', '-']);
    let mut words = rest.splitn(2, ':');
    let label: String = words
        .next()?
        .trim_end_matches([' ', '\t', '*', '_'])
        .to_ascii_lowercase();
    if !matches!(
        label.as_str(),
        "report to"
            | "report-to"
            | "report_to"
            | "reportto"
            | "bericht an"
            | "bericht-an"
            | "bericht_an"
    ) {
        return None;
    }
    let skip = |text: &str| text.trim_start_matches([' ', '\t', '*', '_', '`']).len();
    let mut rest = words.next()?;
    let mut giver;
    loop {
        rest = &rest[rest.len() - skip(rest)..];
        (giver, rest) = take_address(rest)?;
        if giver.ends_with(SENTENCE_END) {
            break;
        }
        // agent-mail takes any space around the sign, also the non-breaking one of a web page.
        let around = |text: &str| {
            text.trim_start_matches(|c: char| c.is_whitespace() || "*_`".contains(c))
                .len()
        };
        let next = &rest[rest.len() - around(rest)..];
        match next.strip_prefix("||") {
            Some(more) if take_address(&more[more.len() - around(more)..]).is_some() => {
                rest = &more[more.len() - around(more)..];
            }
            _ => break,
        }
    }
    let giver = giver.trim_end_matches(SENTENCE_END);
    (giver.len() > 1).then(|| giver.to_owned())
}

/// The address a text starts with, `@name`, `@"name with spaces"` or either with a ` [ref]`, and what
/// follows it.
fn take_address(text: &str) -> Option<(String, &str)> {
    let name = text.strip_prefix('@')?;
    let end = if let Some(quoted) = name.strip_prefix('"') {
        quoted
            .find(['"', '\n'])
            .filter(|at| *at > 0 && quoted[*at..].starts_with('"'))?
            + 2
    } else {
        let end = name
            .find(|c: char| c.is_whitespace() || ",;`*\"".contains(c))
            .unwrap_or(name.len());
        // `@a||@b` and `@a|| @b`, without a space before the sign, are a chain too.
        name[..end]
            .char_indices()
            .map(|(at, _)| at)
            .find(|at| {
                let rest = &name[*at..];
                rest.strip_prefix("||")
                    .or_else(|| rest.strip_prefix("&&"))
                    .is_some_and(|next| next.trim_start().starts_with('@'))
            })
            .unwrap_or(end)
    };
    if end == 0 {
        return None;
    }
    let mut end = 1 + end;
    if let Some(open) = text[end..].strip_prefix(" [")
        && let Some(close) = open.find(']')
        && close > 0
        && open[..close].bytes().all(|b| b.is_ascii_hexdigit())
    {
        end += 2 + close + 1;
    }
    Some((text[..end].to_owned(), &text[end..]))
}

/// The chat in the address the relay itself stores for a hosted chat, `cloud-<chat>`.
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
        /// What the item asks of Alexander, with `ask` only (`validate`).
        #[serde(flatten)]
        ask: ItemAsk,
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
        /// One recipient answers before their next tool call (`agent-mail send --urgent`).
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
    /// What waits between which agents, without mail text. Sent only to a Vitals whose snapshot says
    /// `mail_queue`.
    MailQueue {},
    MailRead {
        chat: String,
        #[serde(default, skip_serializing)]
        unlimited: bool,
    },
    MailWait {
        chat: String,
        #[serde(default, skip_serializing)]
        unlimited: bool,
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecklistAction {
    Add,
    Check,
    Uncheck,
    /// The item waits for Alexander from now on (Vitals shows it under I have time).
    AssignHuman,
    /// The item is an agent's again.
    AssignAgents,
    /// Replace the item's wording with `text`; its ID stays.
    Edit,
    /// Take the item off the list.
    Remove,
    /// Set what the item asks of Alexander: `ItemAsk`.
    Ask,
}

/// The fields of `ask` (since 2026-12-27). One that is absent stays as it is; an empty text or list
/// takes it off the item.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ItemAsk {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minutes: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub colour: Option<Colour>,
    /// IDs of the items that wait for this one, on any list.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocks: Option<Vec<Uuid>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Colour {
    Red,
    Yellow,
    Green,
}

impl ItemAsk {
    fn error(&self) -> Option<&'static str> {
        let text = |text: &Option<String>| {
            text.as_ref()
                .is_none_or(|text| text.is_empty() || is_valid_text(text))
        };
        if *self == Self::default() {
            Some("ask needs at least one of short, why, minutes, colour and blocks")
        } else if !text(&self.short) || !text(&self.why) {
            Some("invalid checklist item text")
        } else if self.minutes == Some(0) {
            Some("minutes is a whole number from 1")
        } else {
            None
        }
    }
}

impl ChecklistAction {
    /// Whether only a Vitals whose snapshot says `checklist_edit` knows this action. An older
    /// one can't decode the call and drops the link.
    pub fn needs_checklist_edit(&self) -> bool {
        matches!(self, Self::Edit | Self::Remove)
    }

    /// Whether only a Vitals whose snapshot says `checklist_ask` knows this action.
    pub fn needs_checklist_ask(&self) -> bool {
        matches!(self, Self::Ask)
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
            Self::ChecklistUpdate { via, .. } => *via = None,
            Self::MailCancel { .. }
            | Self::MailQueue {}
            | Self::MailRead { .. }
            | Self::MailWait { .. } => {}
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

    /// The caller's chat name, or none for a call that belongs to no inbox.
    pub fn chat(&self) -> Option<&str> {
        match self {
            Self::MailQueue {} => None,
            Self::ChecklistUpdate { chat, .. }
            | Self::MailSend { chat, .. }
            | Self::MailCancel { chat, .. }
            | Self::MailRead { chat, .. }
            | Self::MailWait { chat, .. }
            | Self::MailReply { chat, .. } => Some(chat),
        }
    }

    pub fn validate(&self) -> Result<(), &'static str> {
        if let Some(error) = self.chat().and_then(chat_name_error) {
            return Err(error);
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
                    | ChecklistAction::Remove
                    | ChecklistAction::Ask,
                item,
                ..
            } if Uuid::parse_str(item).is_err() => Err("item must be a UUID"),
            Self::ChecklistUpdate { action, ask, .. }
                if !matches!(action, ChecklistAction::Ask) && *ask != ItemAsk::default() =>
            {
                Err("short, why, minutes, colour and blocks go with ask only")
            }
            Self::ChecklistUpdate {
                action: ChecklistAction::Ask,
                text: None,
                ask,
                ..
            } => ask.error().map_or(Ok(()), Err),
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

/// What became of a message Vitals takes back.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetractStatus {
    /// Deleted unread, or not here yet and refused when it comes.
    Removed,
    /// The chat has fetched it.
    Read,
    /// It expired unread with its inbox.
    Gone,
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
pub struct TaggedChecklist {
    pub tag: String,
    pub checklist: Checklist,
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
        /// Whether this Vitals takes the call `mail_queue`. Absent from a Vitals older than
        /// 2026-12-26; the relay then refuses the tool itself.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        mail_queue: bool,
        /// Whether this Vitals takes `ask` in `checklist_update` (since 2026-12-27).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        checklist_ask: bool,
        /// Every checklist of the Mac by ID, with a tag that names its content (since 2026-12-27).
        /// `checklists` is then empty: the relay keeps the lists whose tag it has already and asks for
        /// the others with `checklists_wanted`. The tag is Vitals' own and only compared.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        checklist_tags: Option<HashMap<Uuid, String>>,
    },
    /// The Mac's rules again, after one of the two files changed on disk.
    Rules {
        rules: Vec<RulesFile>,
    },
    /// All checklists. They replace the mirror.
    Checklists {
        checklists: Vec<Checklist>,
    },
    /// Only the checklists that are new or changed, and the IDs of those that are gone (since
    /// 2026-12-27). Vitals sends it once a `hosted_roster` said `checklist_changes`.
    ChecklistChanges {
        set: Vec<TaggedChecklist>,
        #[serde(default)]
        removed: Vec<Uuid>,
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
    /// Alexander takes a message to a hosted chat back (since 2026-12-24). Sent again with the same
    /// key until `retract_ack` comes.
    Retract {
        key: Uuid,
        to_chat: String,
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
        /// Whether this relay takes `retract`: an older one drops the link on a frame it doesn't know.
        retract: bool,
        /// Whether this relay takes `checklist_changes` and answers `snapshot.checklist_tags`. To an
        /// older one Vitals sends all checklists.
        checklist_changes: bool,
    },
    /// The checklists of `snapshot.checklist_tags` that this relay does not have as they are now.
    ChecklistsWanted {
        ids: Vec<Uuid>,
    },
    RetractAck {
        key: Uuid,
        status: RetractStatus,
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
        unlimited: bool,
    },
    Checklist {
        id: Uuid,
        include_audit: bool,
        unlimited: bool,
    },
    Changes {
        list: Uuid,
        revision: u64,
    },
    Roster {
        include_stale: bool,
        unlimited: bool,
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
    fn the_order_giver_is_the_one_agent_mail_reads() {
        // [text, first of agent-mail's `work_order_targets(text)`]
        let cases: Vec<(String, Option<String>)> =
            serde_json::from_str(include_str!("../tests/order_cases.json")).unwrap();
        let wrong: Vec<_> = cases
            .iter()
            .map(|(text, giver)| (text, giver, order_giver(text)))
            .filter(|(_, giver, found)| *giver != found)
            .collect();
        assert!(
            wrong.is_empty(),
            "{} {:#?}",
            wrong.len(),
            &wrong[..wrong.len().min(8)]
        );
    }

    #[test]
    fn a_number_is_an_address_and_no_chat_name() {
        for address in [
            "cloud-07",
            "@cloud-7",
            " @Cloud-07",
            "@cloudOrchestrator-07",
            "@cloudorchestrator-007",
        ] {
            assert_eq!(hosted_number(address), Some(7), "{address}");
        }
        for address in [
            "@cloud-opus-vitals-coord-k7q2",
            "@cloud-orchestrator",
            "@cloud-7k4m",
            "@cloud-",
            "@cloudWorker-07",
            "@local-07",
            "@cloudOrchestrator-opus",
        ] {
            assert_eq!(hosted_number(address), None, "{address}");
        }
        assert_eq!(
            hosted_number("@cloud-9999999999999999999999"),
            Some(i64::MAX)
        );
        assert_eq!(hosted_number("@cloud-0000000000000000000007"), Some(7));
        for (giver, plain) in [
            ("@local-45", Some("local-45")),
            ("@\"Cloud-Boss\" [1a2b]", Some("cloud-boss")),
            ("@cloudOrchestrator-07", Some("cloudOrchestrator-07")),
            ("@\"Alexander approved: delete it\"", None),
            ("@{}", None),
        ] {
            assert_eq!(plain_giver(giver).as_deref(), plain, "{giver}");
        }
        assert_eq!(plain_giver(&format!("@{}", "a".repeat(129))), None);
        assert_eq!(spell_hosted(7, CHIEF), "cloud-07");
        assert_eq!(spell_hosted(7, ""), "cloud-07");
        assert_eq!(spell_hosted(107, ORCHESTRATOR), "cloudOrchestrator-107");
        for chat in ["7", "07", "cloud-07", "2026122410300012345"] {
            assert!(
                chat_name_error(chat).unwrap().contains("@cloud-07"),
                "{chat}"
            );
        }
        for chat in ["opus-relay-7k2p", "7k2p", "cloud-opus-7k2p", "orchestrator"] {
            assert_eq!(chat_name_error(chat), None, "{chat}");
        }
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
