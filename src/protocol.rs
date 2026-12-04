use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub const VERSION: u8 = 1;
pub const MAX_TEXT: usize = 16_000;
const MAX_WAIT_SECONDS: u8 = 25;

fn default_wait_seconds() -> u8 {
    MAX_WAIT_SECONDS
}

#[derive(Debug, Serialize, Deserialize)]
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
        #[serde(default)]
        request_reply: bool,
        /// One recipient answers before its next tool call (`agent-mail send --urgent`).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        urgent: bool,
        /// Wake one idle recipient although its prompt cache is cold. Without it the Mac
        /// refuses such a send and names the idle time and who is live instead.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        wake_cold: bool,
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
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChecklistAction {
    Add,
    Check,
    Uncheck,
    /// The item waits for the person from now on (Vitals shows it under Waiting for you).
    AssignHuman,
    /// The item is an agent's again.
    AssignAgents,
}

impl Operation {
    pub fn validate(&self) -> Result<(), &'static str> {
        let chat = match self {
            Self::ChecklistUpdate { chat, .. }
            | Self::MailSend { chat, .. }
            | Self::MailRead { chat }
            | Self::MailWait { chat, .. }
            | Self::MailReply { chat, .. } => chat,
        };
        let lower_or_digit = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
        if chat.is_empty()
            || chat.len() > 32
            || !lower_or_digit(chat.as_bytes()[0])
            || !chat
                .bytes()
                .all(|byte| lower_or_digit(byte) || byte == b'-')
        {
            return Err("chat must be a short lowercase name");
        }

        let valid_text =
            |text: &str| !text.trim().is_empty() && text.len() <= MAX_TEXT && !text.contains('\0');
        match self {
            Self::ChecklistUpdate {
                action: ChecklistAction::Add,
                item,
                ..
            } if !valid_text(item) => Err("invalid checklist item text"),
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
            } if matches!(to.as_str(), "all" | "@all") => Err("urgent needs one address, not all"),
            Self::MailSend {
                to,
                wake_cold: true,
                ..
            } if matches!(to.as_str(), "all" | "@all") => {
                Err("wake_cold needs one address, not all")
            }
            Self::MailSend { to, text, .. }
                if to.len() > 256 || !valid_text(to) || !valid_text(text) =>
            {
                Err("invalid mail address or message")
            }
            Self::MailWait { seconds, .. } if !(1..=MAX_WAIT_SECONDS).contains(seconds) => {
                Err("seconds must be an integer from 1 to 25")
            }
            Self::MailReply { reply_id, text, .. }
                if reply_id.len() != 32
                    || !reply_id
                        .bytes()
                        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
                    || !valid_text(text) =>
            {
                Err("invalid reply ID or message")
            }
            _ => Ok(()),
        }
    }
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

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FromMac {
    Snapshot {
        version: u8,
        checklists: Vec<Checklist>,
        roster: Vec<Value>,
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
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Outcome {
    Ok { data: Value },
    Error { message: String },
}

pub enum Read {
    Summaries,
    Checklist(Uuid),
    Changes { list: Uuid, revision: u64 },
    Roster,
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
}
