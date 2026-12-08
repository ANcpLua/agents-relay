use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::oauth::Platform;

pub const VERSION_V1: u8 = 1;
pub const VERSION_V2: u8 = 2;
pub const VERSION: u8 = VERSION_V2;
pub const MAX_TEXT: usize = 16_000;
pub const MAX_TO: usize = 256;
pub const MAX_WAIT_SECONDS: u8 = 25;
pub const PENDING_TTL_SECS: i64 = 7 * 86_400;
pub const REQUEST_TTL_SECS: i64 = 86_400;
pub const THREAD_IDLE_TTL_SECS: i64 = 600;
pub const HOP_LIMIT: u8 = 6;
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
            _ => {}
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
            | Self::MailRead { chat }
            | Self::MailWait { chat, .. }
            | Self::MailReply { chat, .. } => chat,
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
                    | ChecklistAction::AssignAgents,
                item,
                ..
            } if Uuid::parse_str(item).is_err() => Err("item must be a UUID"),
            Self::MailSend {
                to, urgent: true, ..
            } if is_broadcast(to) => Err("urgent needs one address, not all"),
            Self::MailSend {
                to,
                wake_cold: true,
                ..
            } if is_broadcast(to) => Err("wake_cold needs one address, not all"),
            Self::MailSend { to, text, .. }
                if to.len() > MAX_TO || !is_valid_text(to) || !is_valid_text(text) =>
            {
                Err("invalid mail address or message")
            }
            Self::MailWait { seconds, .. } if !(1..=MAX_WAIT_SECONDS).contains(seconds) => {
                Err("seconds must be an integer from 1 to 25")
            }
            Self::MailReply { reply_id, text, .. }
                if !is_valid_reply_id(reply_id) || !is_valid_text(text) =>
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
/// `~/.claude/CLAUDE.md` for platform `claude.ai`, `~/.gemini/GEMINI.md` for `gemini-web`.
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
    Summaries,
    Checklist(Uuid),
    Changes {
        list: Uuid,
        revision: u64,
    },
    Roster,
    /// The rules file of the caller's platform; the platform comes from the signed token.
    Rules(Platform),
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
