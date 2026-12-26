//! The mail queue of Vitals, as a hosted chat may see it: who waits for whom, and no word of the mail.

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// What `mail_queue` answers when the connected Vitals never said it knows the call.
pub const VITALS_WITHOUT_QUEUE: &str = "the Mac's Vitals is too old to list the mail queue; \
    mail_roster shows how much unread mail each hosted chat has";

/// Exactly these fields go out. Whatever else the Mac sends ends here, so a later Vitals can't send
/// mail text by accident. Two fields of `vitals mail-queue` are left out on purpose: `note`, because an
/// agent writes the reason in it (`agent-mail close --reason`), and `inbox`, a session's ID.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    test_queue: bool,
    summary: String,
    unread: u64,
    unanswered: u64,
    held_for_you: u64,
    older_mail_left_out: bool,
    groups: Vec<Group>,
    at_relay_only: Vec<Elsewhere>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Group {
    id: String,
    title: String,
    count: u64,
    mails: Vec<Mail>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Mail {
    id: String,
    from: Chat,
    to: Chat,
    sent_at: String,
    age: String,
    tags: Vec<String>,
    state: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Elsewhere {
    to: Chat,
    count: u64,
    state: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct Chat {
    address: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    also: Option<String>,
}

/// The queue the Mac sent, without what doesn't belong in a hosted chat.
pub fn for_hosted_chat(from_mac: Value) -> Result<Value, String> {
    serde_json::from_value::<Report>(from_mac)
        .and_then(serde_json::to_value)
        // The error could quote what the Mac sent.
        .map_err(|_| "the Mac's Vitals sent a mail queue this relay can't read".into())
}
