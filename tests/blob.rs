//! Long messages as blobs (2026-12-11): the short body, the blob checks and the link fields an
//! older peer leaves out.

use agents_relay::protocol::{
    BLOB_MAX, FromMac, MAX_TEXT, Operation, OutboundBlob, ToMac, is_valid_mail_text, named_blob,
    normalize_sha256, sha256_hex, spill,
};
use serde_json::{Value, json};

/// Cases generated from agent-mail's `spill()` (dotfiles `src/skills/agent-messaging/mail.py`
/// at 008855e). The dotfiles hold the same file as `tests/agent_mail_spill_cases.json`; when the
/// format changes in `mail.py`, both files and `protocol::spill` change together.
const SPILL_CASES: &str = include_str!("spill_cases.json");

#[test]
fn the_short_body_is_byte_for_byte_the_one_agent_mail_writes() {
    let cases: Vec<Value> = serde_json::from_str(SPILL_CASES).unwrap();
    assert_eq!(cases.len(), 8);
    for case in cases {
        let name = case["name"].as_str().unwrap();
        let fill = case["fill"].as_str().unwrap();
        let count = usize::try_from(case["count"].as_u64().unwrap()).unwrap();
        let text = format!("{}{}", case["head"].as_str().unwrap(), fill.repeat(count));
        let spilled = spill(&text);
        assert_eq!(
            spilled.bytes as u64,
            case["bytes"].as_u64().unwrap(),
            "{name}"
        );
        assert_eq!(spilled.sha256, case["sha256"].as_str().unwrap(), "{name}");
        assert_eq!(spilled.short, case["short"].as_str().unwrap(), "{name}");
        assert!(spilled.short.len() <= MAX_TEXT, "{name}");
    }
}

fn blob(text: &str) -> OutboundBlob {
    OutboundBlob {
        sha256: sha256_hex(text),
        text: text.into(),
    }
}

#[test]
fn a_blob_needs_a_lowercase_hash_of_its_own_text_and_fits_blob_max() {
    let text = "long ".repeat(4_000);
    assert_eq!(blob(&text).check(), Ok(()));
    assert_eq!(blob(&"x".repeat(BLOB_MAX)).check(), Ok(()));

    let upper = OutboundBlob {
        sha256: sha256_hex(&text).to_uppercase(),
        text: text.clone(),
    };
    assert_eq!(
        upper.check(),
        Err("blob sha256 must be 64 lowercase hex digits")
    );
    for bad in ["", "abc", &"g".repeat(64), &"0".repeat(65)] {
        let wrong = OutboundBlob {
            sha256: bad.to_owned(),
            text: text.clone(),
        };
        assert_eq!(
            wrong.check(),
            Err("blob sha256 must be 64 lowercase hex digits"),
            "{bad}"
        );
    }
    let mismatch = OutboundBlob {
        sha256: sha256_hex("another text"),
        text: text.clone(),
    };
    assert_eq!(mismatch.check(), Err("blob sha256 does not match its text"));
    assert_eq!(
        blob(&"x".repeat(BLOB_MAX + 1)).check(),
        Err("blob text is over 262,144 UTF-8 bytes")
    );
    assert_eq!(
        blob("before\0after").check(),
        Err("blob text must hold text other than whitespace, without NUL")
    );
    assert_eq!(
        blob(" \n\t ").check(),
        Err("blob text must hold text other than whitespace, without NUL")
    );
}

#[test]
fn a_hash_is_read_case_insensitively_and_nothing_else_passes() {
    let hash = sha256_hex("text");
    assert_eq!(normalize_sha256(&hash), Some(hash.clone()));
    assert_eq!(
        normalize_sha256(&format!("  {}\n", hash.to_uppercase())),
        Some(hash.clone())
    );
    assert_eq!(normalize_sha256(&hash[..63]), None);
    assert_eq!(normalize_sha256(&format!("{hash}0")), None);
    assert_eq!(normalize_sha256(&"z".repeat(64)), None);
}

fn operation(name: &str, arguments: Value) -> Operation {
    serde_json::from_value(json!({"name": name, "arguments": arguments})).unwrap()
}

#[test]
fn hosted_mail_takes_up_to_blob_max_and_checklist_items_keep_the_mail_limit() {
    assert!(is_valid_mail_text(&"x".repeat(BLOB_MAX)));
    assert!(!is_valid_mail_text(&"x".repeat(BLOB_MAX + 1)));
    let send = |text: String| {
        operation(
            "mail_send",
            json!({"chat": "alpha", "to": "@onboarding", "text": text}),
        )
        .validate()
    };
    assert_eq!(send("ä".repeat(BLOB_MAX / 2)), Ok(()));
    assert_eq!(
        send("x".repeat(BLOB_MAX + 1)),
        Err("invalid mail address or message")
    );
    let answer = |text: String| {
        operation(
            "mail_reply",
            json!({"chat": "alpha", "reply_id": "0123456789abcdef0123456789abcdef", "text": text}),
        )
        .validate()
    };
    assert_eq!(answer("x".repeat(BLOB_MAX)), Ok(()));
    assert_eq!(
        answer("x".repeat(BLOB_MAX + 1)),
        Err("invalid reply ID or message")
    );
    let item = operation(
        "checklist_update",
        json!({
            "chat": "alpha",
            "list": "0d0a2e9c-5f0b-4d53-9a35-8a1c1b0a7e11",
            "action": "add",
            "item": "x".repeat(MAX_TEXT + 1),
        }),
    );
    assert_eq!(item.validate(), Err("invalid checklist item text"));
}

#[test]
fn frames_from_an_older_vitals_parse_without_the_new_fields() {
    let snapshot: FromMac = serde_json::from_value(json!({
        "type": "snapshot", "version": 2, "checklists": [], "roster": []
    }))
    .unwrap();
    assert!(matches!(snapshot, FromMac::Snapshot { blob_max: None, .. }));
    let snapshot: FromMac = serde_json::from_value(json!({
        "type": "snapshot", "version": 2, "checklists": [], "roster": [], "blob_max": 262_144
    }))
    .unwrap();
    assert!(matches!(
        snapshot,
        FromMac::Snapshot {
            blob_max: Some(262_144),
            ..
        }
    ));

    let deliver = json!({
        "type": "outbound_deliver",
        "key": "7f2b6a51-3c1e-4d2a-9b77-2d1f0c9e4a10",
        "sender": "local-1",
        "to_chat": "alpha",
        "text": "short",
        "thread": "0d0a2e9c-5f0b-4d53-9a35-8a1c1b0a7e11",
        "hop": 0
    });
    let old: FromMac = serde_json::from_value(deliver.clone()).unwrap();
    assert!(matches!(old, FromMac::OutboundDeliver { blob: None, .. }));
    let mut with_blob = deliver;
    with_blob["blob"] = json!({"sha256": sha256_hex("full"), "text": "full"});
    let new: FromMac = serde_json::from_value(with_blob).unwrap();
    let FromMac::OutboundDeliver {
        blob: Some(blob), ..
    } = new
    else {
        panic!("blob missing");
    };
    assert_eq!(blob.text, "full");

    // The relay names its blob limit in every hosted roster; an older Vitals ignores the key.
    let roster = serde_json::to_value(ToMac::HostedRoster {
        inboxes: Vec::new(),
        blob_max: BLOB_MAX,
        retract: true,
        checklist_changes: true,
    })
    .unwrap();
    assert_eq!(
        roster,
        json!({"type": "hosted_roster", "inboxes": [], "blob_max": 262_144, "retract": true, "checklist_changes": true})
    );
}

#[test]
fn a_short_body_names_its_blob_in_its_last_line_and_other_text_names_none() {
    let text = "Spec\n".to_owned() + &"y".repeat(20_000);
    let spilled = spill(&text);
    assert_eq!(named_blob(&spilled.short), Some(spilled.sha256.as_str()));
    assert_eq!(
        named_blob(&format!("{}\n", spilled.short)),
        Some(spilled.sha256.as_str())
    );
    for other in [
        "a plain mail",
        "Read all of it with: agent-mail blob abc",
        &format!("Read all of it with: agent-mail blob {}", "A".repeat(64)),
        &format!("{} and more", spilled.short),
    ] {
        assert_eq!(named_blob(other), None, "{other}");
    }
}
