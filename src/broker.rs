use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use chrono::{DateTime, SecondsFormat, Utc};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, interval_at, timeout_at},
};
use uuid::Uuid;

use crate::{
    mail_queue::VITALS_WITHOUT_QUEUE,
    oauth::{ClientTag, Platform},
    protocol::{
        ANSWER_BYTES, BLOB_MAX, BLOB_SLICE, Checklist, ChecklistAction, FromMac, HOP_LIMIT_ERROR,
        HOSTED_ACTIVE_WINDOW_SECS, KEY_CONFLICT_ERROR, KEY_REQUIRED_ERROR, KEY_WARNING,
        LIVENESS_TICK_SECS, MAX_TEXT, Operation, Outcome, RECIPIENT_GONE_GRACE_SECS,
        RECONNECT_LIVENESS_SETTLE_SECS, RETRY_INTERVAL_SECS, Read, Room, RulesFile, Spilled,
        StoppedAction, TaggedChecklist, ToMac, UNVERIFIED_BROADCAST_ERROR, VERSION_V1, VERSION_V2,
        hosted_target_chat, is_broadcast, is_valid_text, normalize_sha256, normalize_target,
        preview_line, spill, thousands,
    },
    store::{
        ActivePlatformInbox, CancelOutcome, Carried, IdempotencyLookup, OutboundInput,
        PendingMacItem, Store,
    },
};

const OFFLINE: &str = "the Mac is offline";
/// How long the checklists of a link that ended wait for the next one.
const KEPT_LISTS_SECS: i64 = 600;
/// A part of the lists would look like all of them.
const LOADING: &str = "the Mac is still sending its checklists; try again in a few seconds";
pub const RULES_UNKNOWN_PLATFORM: &str = "This sign-in names no platform the relay knows (claude.ai or \
    gemini-web), so the relay has no rules file for it. Go on with the rules in this connector's \
    instructions and say that you could not read the Mac's rules.";
pub const RULES_NOT_MIRRORED: &str = "The Mac has not sent its rules to the relay yet, so there is \
    nothing to read. Go on with the rules in this connector's instructions, say that you could not \
    read the Mac's rules, and call mac_rules again before your next job.";
const TIMEOUT: &str = "the Mac did not answer before the deadline";
/// The answer to a checklist write that was on its way when the link ended: unlike with
/// `OFFLINE`, the Mac may have made it.
const LINK_LOST_DURING_WRITE: &str = "the link to the Mac ended before it answered, so the change \
    may have been made; look at the list before you repeat it";
/// The answer to `edit` and `remove` while the connected Vitals doesn't know them.
pub const VITALS_WITHOUT_EDIT: &str = "the Mac's Vitals is too old to edit or remove a checklist \
    item, so nothing was changed; add, check, uncheck and assign work";
pub const VITALS_WITHOUT_ASK: &str = "the Mac's Vitals is too old for ask, so nothing was changed; \
    put the question into the item's text with edit";
/// Why a long message queued for the Mac went back to its sender: the Vitals that connected takes
/// at most `max` bytes in a call, as its snapshot said (`MAX_TEXT` when it said nothing).
fn too_long_for_vitals(max: usize) -> String {
    format!(
        "too long for the Mac's Vitals, which takes {} UTF-8 bytes per mail",
        thousands(max)
    )
}

/// The reason a hosted chat gets when the Mac's agent-mail refused its long text. agent-mail at
/// dotfiles 008855e and older advises mailing a file path, which a hosted chat cannot do; the
/// relay says what happened instead. `None` keeps the Mac's own reason.
fn hosted_refusal_reason(data: &Value) -> Option<String> {
    let reason = data.get("reason").and_then(Value::as_str)?;
    if !reason.contains("mail its path") {
        return None;
    }
    let limit = data
        .get("limit")
        .and_then(Value::as_u64)
        .unwrap_or(MAX_TEXT as u64);
    let bytes = data.get("bytes").and_then(Value::as_u64);
    Some(match bytes {
        Some(bytes) => format!(
            "too long for the Mac's agent-mail, which takes {limit} UTF-8 bytes per mail ({bytes} sent)"
        ),
        None => {
            format!("too long for the Mac's agent-mail, which takes {limit} UTF-8 bytes per mail")
        }
    })
}

pub const BLOB_HASH_ERROR: &str =
    "sha256 must be the 64 hex digits that a long message names after `agent-mail blob`";
const BUSY: &str = "the relay is busy";
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const CODE_LIFETIME: Duration = Duration::from_secs(120);
/// How long an answer that arrived after its caller's deadline waits for that caller's Cancel.
/// `call_as` sends Cancel within one second of giving up.
const SETTLED_LIFETIME: Duration = Duration::from_secs(10);
/// Answers given this close to the deadline are kept too: the caller's timer can fire between
/// its last look at the answer and the answer's arrival.
const SETTLE_MARGIN: Duration = Duration::from_secs(1);
const MAX_CALLS: usize = 16;
const MAX_CODES: usize = 32;
/// Passphrase attempts per rolling minute, from everyone together: the budget is global, so
/// anyone can spend it (RUNBOOK section 3). The passphrase page says when it is spent.
pub const LOGIN_ATTEMPTS_PER_MINUTE: usize = 12;

type Reply<T> = oneshot::Sender<T>;
type ToolResult = Result<Value, String>;

enum WaitCheck {
    Messages(Vec<Value>),
    Wait(oneshot::Receiver<()>),
    ForwardV1,
    Err(String),
}

enum Event {
    Connect {
        link: Connection,
        lists: Lists,
        roster: Vec<Value>,
    },
    Disconnect(Uuid),
    Receive(Uuid, Box<FromMac>),
    Read(Read, Reply<ToolResult>),
    Call {
        id: Uuid,
        deadline: Instant,
        via: Platform,
        client: ClientTag,
        operation: Box<Operation>,
        reply: Reply<ToolResult>,
    },
    WaitStart {
        chat: String,
        unlimited: bool,
        via: Platform,
        client: ClientTag,
        reply: Reply<WaitCheck>,
    },
    SignIn {
        client: Uuid,
        apps: String,
        platform: Platform,
        reply: Reply<bool>,
    },
    Protocol {
        client: Uuid,
        version: String,
    },
    PopHosted {
        chat: String,
        unlimited: bool,
        reply: Reply<Vec<Value>>,
    },
    Cancel(Uuid, Reply<Option<Value>>),
    LoginAttempt(Reply<bool>),
    IssueCode(Uuid, Reply<bool>),
    ConsumeCode(Uuid, Reply<bool>),
}

/// What a snapshot says about the Vitals that sent it. An older Vitals leaves out what it
/// doesn't know.
#[derive(Default)]
pub struct VitalsBuild {
    pub version: u8,
    /// The longest mail text it takes in a call; without it (before 2026-12-11) `MAX_TEXT`.
    pub blob_max: Option<usize>,
    /// It takes the checklist actions `edit` and `remove` (since 2026-12-21).
    pub checklist_edit: bool,
    pub checklist_ask: bool,
    /// It takes the call `mail_queue` (since 2026-12-26).
    pub mail_queue: bool,
}

#[derive(Clone)]
pub struct Broker(mpsc::Sender<Event>);

impl Broker {
    #[cfg(test)]
    pub fn start() -> Self {
        Self::start_with_store(Store::open_memory().expect("in-memory sqlite"), false)
    }

    pub fn start_with_store(store: Store, require_key: bool) -> Self {
        let (sender, mut receiver) = mpsc::channel(64);
        tokio::spawn(async move {
            let mut state = State::new(store, require_key);
            let period = Duration::from_secs(RETRY_INTERVAL_SECS);
            let mut ticker = interval_at(Instant::now() + period, period);
            let liveness_period = Duration::from_secs(LIVENESS_TICK_SECS);
            let mut liveness_ticker =
                interval_at(Instant::now() + liveness_period, liveness_period);
            loop {
                tokio::select! {
                    event = receiver.recv() => {
                        let Some(event) = event else { break };
                        state.apply(event);
                    }
                    _ = ticker.tick() => {
                        state.sweep_and_flush(Utc::now().timestamp());
                    }
                    _ = liveness_ticker.tick() => {
                        let now_ts = Utc::now().timestamp();
                        state.check_recipient_liveness(now_ts, true);
                        state.forget_kept(now_ts);
                    }
                }
            }
        });
        Self(sender)
    }

    async fn ask<T>(&self, build: impl FnOnce(Reply<T>) -> Event) -> Option<T> {
        let (reply, answer) = oneshot::channel();
        self.0.send(build(reply)).await.ok()?;
        answer.await.ok()
    }

    pub async fn connect(
        &self,
        id: Uuid,
        vitals: VitalsBuild,
        output: mpsc::Sender<ToMac>,
        lists: Lists,
        roster: Vec<Value>,
    ) -> Option<oneshot::Receiver<()>> {
        let (replaced, cancel) = oneshot::channel();
        let link = Connection {
            id,
            version: vitals.version,
            text_max: vitals
                .blob_max
                .unwrap_or(MAX_TEXT)
                .clamp(MAX_TEXT, BLOB_MAX),
            checklist_edit: vitals.checklist_edit,
            checklist_ask: vitals.checklist_ask,
            mail_queue: vitals.mail_queue,
            output,
            _replaced: replaced,
        };
        self.0
            .send(Event::Connect {
                link,
                lists,
                roster,
            })
            .await
            .ok()?;
        Some(cancel)
    }

    pub async fn disconnect(&self, id: Uuid) {
        let _ = self.0.send(Event::Disconnect(id)).await;
    }

    pub async fn receive(&self, id: Uuid, message: FromMac) -> bool {
        self.0
            .send(Event::Receive(id, Box::new(message)))
            .await
            .is_ok()
    }

    pub async fn read(&self, read: Read) -> ToolResult {
        self.ask(|reply| Event::Read(read, reply))
            .await
            .unwrap_or_else(|| Err(OFFLINE.into()))
    }

    #[cfg(test)]
    pub async fn call(&self, operation: Operation) -> ToolResult {
        self.call_as(Platform::Unknown, operation).await
    }

    #[cfg(test)]
    pub async fn call_as(&self, via: Platform, operation: Operation) -> ToolResult {
        self.call_from(via, ClientTag::default(), operation).await
    }

    /// A hosted call from a signed-in client: `via` from its token, `client` for the record of
    /// which client used which inbox and queued which mail.
    pub async fn call_from(
        &self,
        via: Platform,
        client: ClientTag,
        operation: Operation,
    ) -> ToolResult {
        if let Operation::MailWait {
            ref chat,
            unlimited,
            seconds,
        } = operation
        {
            let check = self
                .ask(|reply| Event::WaitStart {
                    chat: chat.clone(),
                    unlimited,
                    via,
                    client: client.clone(),
                    reply,
                })
                .await
                .unwrap_or_else(|| WaitCheck::Err(OFFLINE.into()));
            match check {
                WaitCheck::Messages(msgs) => return Ok(Value::Array(msgs)),
                WaitCheck::Err(err) => return Err(err),
                WaitCheck::Wait(rx) => {
                    let deadline = Instant::now() + Duration::from_secs(u64::from(seconds));
                    let _ = timeout_at(deadline, rx).await;
                    let msgs = self
                        .ask(|reply| Event::PopHosted {
                            chat: chat.clone(),
                            unlimited,
                            reply,
                        })
                        .await
                        .unwrap_or_default();
                    return Ok(Value::Array(msgs));
                }
                WaitCheck::ForwardV1 => {}
            }
        }

        let id = Uuid::new_v4();
        let timeout = match &operation {
            Operation::MailWait { seconds, .. } => {
                CALL_TIMEOUT.max(Duration::from_secs(u64::from(*seconds) + 8))
            }
            _ => CALL_TIMEOUT,
        };
        let deadline = Instant::now() + timeout;
        let result = timeout_at(
            deadline,
            self.ask(|reply| Event::Call {
                id,
                deadline,
                via,
                client,
                operation: Box::new(operation),
                reply,
            }),
        )
        .await;
        match result {
            Ok(Some(result)) => result,
            Ok(None) => Err(OFFLINE.into()),
            Err(_) => {
                match timeout_at(
                    Instant::now() + Duration::from_secs(1),
                    self.ask(|reply| Event::Cancel(id, reply)),
                )
                .await
                {
                    Ok(Some(Some(receipt))) => Ok(receipt),
                    _ => Err(TIMEOUT.into()),
                }
            }
        }
    }

    /// Stores the sign-in record of a token the relay issued (`Store::record_sign_in`).
    pub async fn record_sign_in(&self, client: Uuid, apps: String, platform: Platform) -> bool {
        self.ask(|reply| Event::SignIn {
            client,
            apps,
            platform,
            reply,
        })
        .await
        .unwrap_or(false)
    }

    /// Notes the `MCP-Protocol-Version` a signed-in client sent (`Store::note_protocol`). It
    /// waits for nothing and is dropped while the queue is full: a `/mcp` request never waits
    /// for this record.
    pub fn note_protocol(&self, client: Uuid, version: &str) {
        let _ = self.0.try_send(Event::Protocol {
            client,
            version: version.to_owned(),
        });
    }

    pub async fn allow_login_attempt(&self) -> bool {
        self.ask(Event::LoginAttempt).await.unwrap_or(false)
    }

    pub async fn issue_code(&self, id: Uuid) -> bool {
        self.ask(|reply| Event::IssueCode(id, reply))
            .await
            .unwrap_or(false)
    }

    pub async fn consume_code(&self, id: Uuid) -> bool {
        self.ask(|reply| Event::ConsumeCode(id, reply))
            .await
            .unwrap_or(false)
    }
}

struct LiveMailMeta {
    chat: String,
    key: Uuid,
    target: String,
    digest: String,
    missing_key: bool,
    drift_note: Option<String>,
    replaced: Option<String>,
    replace_already_closed: bool,
    pending_fallback: Option<PendingMacItem>,
}

struct ChecklistUpdateMeta {
    chat: String,
    via: Platform,
    client: ClientTag,
    action: ChecklistAction,
    item: String,
    full: bool,
}

enum InFlight {
    Direct {
        deadline: Instant,
        reply: Reply<ToolResult>,
        mail: Option<LiveMailMeta>,
        checklist: Option<Box<ChecklistUpdateMeta>>,
    },
    PendingDrain {
        deadline: Instant,
        item: PendingMacItem,
    },
}

impl InFlight {
    fn deadline(&self) -> Instant {
        match self {
            Self::Direct { deadline, .. } | Self::PendingDrain { deadline, .. } => *deadline,
        }
    }

    fn is_closed(&self) -> bool {
        match self {
            Self::Direct { reply, .. } => reply.is_closed(),
            Self::PendingDrain { .. } => false,
        }
    }
}

struct State {
    store: Store,
    require_key: bool,
    connection: Option<Connection>,
    connected_at: Option<i64>,
    last_liveness_ts: Option<i64>,
    recipient_absent_secs: HashMap<String, i64>,
    cancelled_in_flight: HashMap<String, String>,
    hosted_roster_pushed: bool,
    last_hosted_roster_sig: Vec<HostedRosterSig>,
    checklists: Option<Mirror<Vec<Mirror<Checklist>>>>,
    /// The mirror of the last link and when that ended. Nobody reads it; the next link says which of it
    /// still holds.
    kept: Vec<Mirror<Checklist>>,
    kept_since: i64,
    /// The tag Vitals gave the content of a mirrored list.
    tags: HashMap<Uuid, String>,
    /// Lists this link has and the mirror lacks. Until they are here, no list is served.
    wanted: HashSet<Uuid>,
    calls: HashMap<Uuid, InFlight>,
    /// Ok answers of calls that ended at or after their deadline, kept for the caller's Cancel.
    settled: HashMap<Uuid, (Instant, Value)>,
    in_flight_pending: HashSet<Uuid>,
    waiters: HashMap<String, Vec<oneshot::Sender<()>>>,
    codes: HashMap<Uuid, Instant>,
    login_attempts: Vec<Instant>,
}

struct Connection {
    id: Uuid,
    version: u8,
    /// The longest mail text this Vitals takes in a call (`MAX_TEXT` before 2026-12-11).
    text_max: usize,
    /// It knows `edit` and `remove`; the relay sends them to no other.
    checklist_edit: bool,
    /// It knows `ask`.
    checklist_ask: bool,
    mail_queue: bool,
    output: mpsc::Sender<ToMac>,
    _replaced: oneshot::Sender<()>,
}

/// The checklists of a snapshot: all of them, or since 2026-12-27 a tag for each.
#[derive(Default)]
pub struct Lists {
    pub checklists: Vec<Checklist>,
    pub tags: Option<HashMap<Uuid, String>>,
}

struct Mirror<T> {
    pushed_at: DateTime<Utc>,
    data: T,
}

impl<T> Mirror<T> {
    fn new(data: T) -> Self {
        Self {
            pushed_at: Utc::now(),
            data,
        }
    }

    fn answer(&self, data: impl serde::Serialize) -> Value {
        json!({"mirroredAt": self.pushed_at, "data": data})
    }
}

impl State {
    fn new(store: Store, require_key: bool) -> Self {
        Self {
            store,
            require_key,
            connection: None,
            connected_at: None,
            last_liveness_ts: None,
            recipient_absent_secs: HashMap::new(),
            cancelled_in_flight: HashMap::new(),
            hosted_roster_pushed: false,
            last_hosted_roster_sig: Vec::new(),
            checklists: None,
            kept: Vec::new(),
            kept_since: 0,
            tags: HashMap::new(),
            wanted: HashSet::new(),
            calls: HashMap::new(),
            settled: HashMap::new(),
            in_flight_pending: HashSet::new(),
            waiters: HashMap::new(),
            codes: HashMap::new(),
            login_attempts: Vec::new(),
        }
    }

    fn now_secs() -> i64 {
        Utc::now().timestamp()
    }

    fn apply(&mut self, event: Event) {
        let now_inst = Instant::now();
        let now_ts = Self::now_secs();
        match event {
            Event::Connect {
                link,
                lists,
                roster,
            } => {
                self.drop_connection(now_ts);
                let mirrored_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
                self.store.save_mac_roster(&roster, &mirrored_at);
                let asks = link.version == VERSION_V2;
                self.connection = Some(link);
                self.connected_at = Some(now_ts);
                self.last_liveness_ts = Some(now_ts);
                match lists.tags {
                    Some(tags) if asks => self.adopt_checklists(tags),
                    _ => self.replace_checklists(lists.checklists),
                }
                self.on_link_ready(now_ts);
            }
            Event::Disconnect(id) if self.is_current(id) => self.drop_connection(now_ts),
            Event::Disconnect(_) => {}
            Event::Receive(id, message) if self.is_current(id) => self.receive(*message, now_ts),
            Event::Receive(_, _) => {}
            Event::Read(read, reply) => {
                let answer = match read {
                    Read::Blob {
                        chat,
                        via,
                        client,
                        sha256,
                        offset,
                    } => self.read_blob(&chat, via, &client, &sha256, offset, now_ts),
                    other => self.read(other, now_ts),
                };
                let _ = reply.send(answer);
            }
            Event::WaitStart {
                chat,
                unlimited,
                via,
                client,
                reply,
            } => {
                let check = self.handle_wait_start(&chat, via, unlimited, now_ts);
                self.note_client(&chat, via, &client);
                let _ = reply.send(check);
            }
            Event::SignIn {
                client,
                apps,
                platform,
                reply,
            } => {
                let recorded = self.store.record_sign_in(
                    &client.to_string(),
                    &apps,
                    platform.as_str(),
                    now_ts,
                );
                let _ = reply.send(recorded.is_ok());
            }
            Event::Protocol { client, version } => {
                self.store
                    .note_protocol(&client.to_string(), &version, now_ts);
            }
            Event::PopHosted {
                chat,
                unlimited,
                reply,
            } => {
                self.prune_waiters();
                let msgs = self.store.pop_messages(&chat, now_ts, unlimited);
                if !msgs.is_empty() {
                    self.maybe_push_hosted_roster(now_ts);
                }
                let _ = reply.send(msgs);
            }
            Event::Call {
                id,
                deadline,
                via,
                client,
                operation,
                reply,
            } => {
                self.prune_calls(now_inst, now_ts);
                if deadline > now_inst && !reply.is_closed() {
                    let chat = operation.chat().map(str::to_owned);
                    self.handle_call(id, deadline, via, &client, *operation, reply, now_ts);
                    if let Some(chat) = chat {
                        self.note_client(&chat, via, &client);
                    }
                }
            }
            Event::Cancel(id, reply) => {
                let queued = match self.calls.remove(&id) {
                    Some(InFlight::Direct {
                        mail: Some(meta), ..
                    }) => meta.pending_fallback.as_ref().and_then(|pending| {
                        self.enqueue_pending_fallback(&meta, pending, now_ts)
                            .and_then(Result::ok)
                            .map(|mut receipt| {
                                self.store.show_addresses(&mut receipt);
                                receipt
                            })
                    }),
                    Some(_) => None,
                    // A sweep, a late answer or a dropped link ended the call first.
                    None => self.settled.remove(&id).map(|(_, answer)| answer),
                };
                let _ = reply.send(queued);
            }
            Event::LoginAttempt(reply) => {
                self.login_attempts
                    .retain(|previous| now_inst - *previous < Duration::from_secs(60));
                let allowed = self.login_attempts.len() < LOGIN_ATTEMPTS_PER_MINUTE;
                if allowed {
                    self.login_attempts.push(now_inst);
                }
                let _ = reply.send(allowed);
            }
            Event::IssueCode(id, reply) => {
                self.codes.retain(|_, expires| *expires > now_inst);
                let allowed = self.codes.len() < MAX_CODES;
                if allowed {
                    self.codes.insert(id, now_inst + CODE_LIFETIME);
                }
                let _ = reply.send(allowed);
            }
            Event::ConsumeCode(id, reply) => {
                let _ = reply.send(
                    self.codes
                        .remove(&id)
                        .is_some_and(|expires| expires > now_inst),
                );
            }
        }
    }

    fn prune_calls(&mut self, now_inst: Instant, now_ts: i64) {
        self.prune_waiters();
        self.settled.retain(|_, (expires, _)| *expires > now_inst);
        let expired: Vec<Uuid> = self
            .calls
            .iter()
            .filter(|(_, entry)| entry.deadline() <= now_inst || entry.is_closed())
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            if let Some(entry) = self.calls.remove(&id) {
                match entry {
                    InFlight::PendingDrain { item, .. } => {
                        self.in_flight_pending.remove(&item.id);
                    }
                    InFlight::Direct {
                        deadline,
                        reply,
                        mail: Some(meta),
                        ..
                    } => {
                        if let Some(ref pending) = meta.pending_fallback {
                            match self.enqueue_pending_fallback(&meta, pending, now_ts) {
                                Some(Ok(receipt)) => self.settle(id, deadline, reply, Ok(receipt)),
                                Some(Err(err)) => {
                                    let _ = reply.send(Err(err));
                                }
                                None => {
                                    let _ = reply
                                        .send(Err("request was cancelled while in flight".into()));
                                }
                            }
                        }
                    }
                    InFlight::Direct { .. } => {}
                }
            }
        }
    }

    /// Removes closed `mail_wait` oneshot senders so timed-out or aborted waits never accumulate.
    fn prune_waiters(&mut self) {
        self.waiters.retain(|_, list| {
            list.retain(|tx| !tx.is_closed());
            !list.is_empty()
        });
    }

    /// Enqueues a fallback `pending_for_mac` item unless the in-flight request was already
    /// cancelled, and surfaces SQLite errors instead of fabricating a `queuedForMac` receipt.
    /// Returns `None` if the request was cancelled while in flight (re-enqueuing the cancellation
    /// so a racing commit on the Mac is still cancelled after reconnect or deadline expiry).
    fn enqueue_pending_fallback(
        &mut self,
        meta: &LiveMailMeta,
        pending: &PendingMacItem,
        now_ts: i64,
    ) -> Option<Result<Value, String>> {
        if let Some(ref req_id) = pending.request_id
            && let Some(reason) = self.cancelled_in_flight.remove(req_id)
        {
            self.store.enqueue_cancellation(req_id, &reason, now_ts);
            self.push_cancellations();
            return None;
        }
        if let Err(err) = self.store.enqueue_pending(pending, now_ts) {
            eprintln!("agents-relay enqueue_pending fallback failed: {err}");
            return Some(Err(err));
        }
        let mut receipt = queued_receipt(pending, meta.missing_key);
        annotate_receipt(&mut receipt, &meta.chat, meta.drift_note.as_deref());
        annotate_replace(
            &mut receipt,
            meta.replaced.as_deref(),
            meta.replace_already_closed,
        );
        self.store.save_delivery(
            &meta.chat,
            meta.key,
            &meta.target,
            &meta.digest,
            &receipt,
            now_ts,
        );
        Some(Ok(receipt))
    }

    /// Answer a call. A caller whose deadline has passed may have given up already: its answer
    /// can be lost even when the send succeeds, because `call_as` drops the receiver right after
    /// its timeout fires. Keep an Ok answer then, so the caller's Cancel returns the stored
    /// receipt instead of a timeout. Every Ok answer to a call goes through here.
    fn settle(
        &mut self,
        id: Uuid,
        deadline: Instant,
        reply: Reply<ToolResult>,
        mut answer: ToolResult,
    ) {
        if let Ok(value) = &mut answer {
            self.store.show_addresses(value);
        }
        let kept = answer.as_ref().ok().cloned();
        let sent = reply.send(answer).is_ok();
        let now = Instant::now();
        if let Some(value) = kept
            && (!sent || now + SETTLE_MARGIN >= deadline)
        {
            self.settled.insert(id, (now + SETTLED_LIFETIME, value));
        }
    }

    fn is_current(&self, id: Uuid) -> bool {
        self.connection.as_ref().is_some_and(|link| link.id == id)
    }

    fn is_v2_connected(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|link| link.version >= VERSION_V2)
    }

    fn is_v1_connected(&self) -> bool {
        self.connection
            .as_ref()
            .is_some_and(|link| link.version == VERSION_V1)
    }

    fn wake_chat(&mut self, chat: &str) {
        if let Some(waiters) = self.waiters.remove(chat) {
            for tx in waiters {
                let _ = tx.send(());
            }
        }
    }

    fn send_v2_frame(&mut self, frame: ToMac) -> bool {
        let Some(link) = self.connection.as_ref() else {
            return false;
        };
        if link.version < VERSION_V2 {
            return false;
        }
        link.output.try_send(frame).is_ok()
    }

    fn push_hosted_roster(&mut self, now_ts: i64) {
        if !self.is_v2_connected() {
            return;
        }
        let rows = self.store.hosted_roster_detailed(now_ts);
        let sig = hosted_roster_sig(&rows);
        let inboxes = rows.into_iter().map(|row| row.entry).collect();
        if self.send_v2_frame(ToMac::HostedRoster {
            inboxes,
            blob_max: BLOB_MAX,
            retract: true,
            checklist_changes: true,
        }) {
            self.hosted_roster_pushed = true;
            self.last_hosted_roster_sig = sig;
        }
    }

    fn maybe_push_hosted_roster(&mut self, now_ts: i64) {
        if !self.is_v2_connected() || !self.hosted_roster_pushed {
            return;
        }
        let rows = self.store.hosted_roster_detailed(now_ts);
        let sig = hosted_roster_sig(&rows);
        if sig == self.last_hosted_roster_sig {
            return;
        }
        let inboxes = rows.into_iter().map(|row| row.entry).collect();
        if self.send_v2_frame(ToMac::HostedRoster {
            inboxes,
            blob_max: BLOB_MAX,
            retract: true,
            checklist_changes: true,
        }) {
            self.last_hosted_roster_sig = sig;
        }
    }

    fn has_in_flight_request(&self, chat: &str, request_id: &str) -> bool {
        self.calls.values().any(|entry| match entry {
            InFlight::Direct {
                mail: Some(meta), ..
            } => {
                meta.chat == chat
                    && meta
                        .pending_fallback
                        .as_ref()
                        .and_then(|p| p.request_id.as_deref())
                        == Some(request_id)
            }
            InFlight::PendingDrain { item, .. } => {
                item.chat == chat && item.request_id.as_deref() == Some(request_id)
            }
            _ => false,
        })
    }

    /// Reap open hosted->local requests whose local recipient disappeared from the mirrored
    /// reachable roster for at least `RECIPIENT_GONE_GRACE_SECS` while `macOnline == true`.
    /// Freezes automatically while offline and observes a post-connect settle window.
    /// Checklists stay for a link that breaks and comes back, not for a Mac that is gone.
    fn forget_kept(&mut self, now_ts: i64) {
        if self.connection.is_none() && now_ts - self.kept_since >= KEPT_LISTS_SECS {
            self.kept = Vec::new();
        }
    }

    fn check_recipient_liveness(&mut self, now_ts: i64, advance_time: bool) {
        if self.connection.is_none() {
            return;
        }
        let dt = if advance_time {
            self.last_liveness_ts.map_or(0, |prev| {
                (now_ts - prev).clamp(0, RECIPIENT_GONE_GRACE_SECS)
            })
        } else {
            0
        };
        self.last_liveness_ts = Some(now_ts);

        let open = self.store.list_open_local_requests();
        if open.is_empty() {
            self.recipient_absent_secs.clear();
            return;
        }
        let live_peers = self
            .store
            .load_mac_roster()
            .map(|(_, peers)| live_local_peer_names(&peers))
            .unwrap_or_default();
        let settled = self
            .connected_at
            .is_some_and(|at| now_ts - at >= RECONNECT_LIVENESS_SETTLE_SECS);

        let mut open_ids = HashSet::with_capacity(open.len());
        let mut reaped_any = false;
        for req in open {
            open_ids.insert(req.request_id.clone());
            let target_key = canonical_peer_key(&req.target);
            if target_key.is_empty() || target_key == "human" || live_peers.contains(&target_key) {
                self.recipient_absent_secs.remove(&req.request_id);
                continue;
            }
            let absent = self
                .recipient_absent_secs
                .entry(req.request_id.clone())
                .or_insert(0);
            *absent = absent.saturating_add(dt);
            if settled
                && *absent >= RECIPIENT_GONE_GRACE_SECS
                && self.store.reap_recipient_gone(
                    &req.request_id,
                    &req.asker_chat,
                    &req.target,
                    &req.preview,
                    now_ts,
                )
            {
                self.recipient_absent_secs.remove(&req.request_id);
                self.wake_chat(&req.asker_chat);
                reaped_any = true;
            }
        }
        self.recipient_absent_secs
            .retain(|id, _| open_ids.contains(id));
        if reaped_any {
            self.push_cancellations();
            self.maybe_push_hosted_roster(now_ts);
        }
    }

    fn push_cancellations(&mut self) {
        if !self.is_v2_connected() {
            return;
        }
        for (request_id, reason) in self.store.pending_cancellations() {
            if self.send_v2_frame(ToMac::CancelRequest {
                request_id: request_id.clone(),
                reason,
            }) {
                self.store.remove_cancellation(&request_id);
            } else {
                break;
            }
        }
    }

    fn push_notices_and_cancellations(&mut self) {
        if !self.is_v2_connected() {
            return;
        }
        let items = self.store.pending_notices();
        if !items.is_empty() {
            let _ = self.send_v2_frame(ToMac::Notices { items });
        }
        self.push_cancellations();
    }

    fn on_link_ready(&mut self, now_ts: i64) {
        self.sweep_and_flush(now_ts);
        self.check_recipient_liveness(now_ts, false);
        self.push_hosted_roster(now_ts);
        self.push_notices_and_cancellations();
        self.drain_pending();
    }

    fn sweep_and_flush(&mut self, now_ts: i64) {
        self.prune_calls(Instant::now(), now_ts);
        let outcome = self.store.sweep(now_ts);
        for failure in &outcome.failures {
            eprintln!("agents-relay sweep: {failure}");
        }
        for chat in outcome.wake_chats {
            self.wake_chat(&chat);
        }
        if outcome.has_notices {
            self.push_notices_and_cancellations();
        } else {
            self.push_cancellations();
        }
        if outcome.roster_changed {
            self.push_hosted_roster(now_ts);
        } else {
            self.maybe_push_hosted_roster(now_ts);
        }
        self.drain_pending();
    }

    fn drain_pending(&mut self) {
        let Some(link) = self.connection.as_ref() else {
            return;
        };
        let version = link.version;
        let text_max = link.text_max;
        let items = self.store.list_pending();
        let mut returned = false;
        for item in items {
            if self.calls.len() >= MAX_CALLS {
                break;
            }
            if self.in_flight_pending.contains(&item.id) {
                continue;
            }
            if item.text.len() > text_max {
                // Queued while the Mac was away, for a Vitals that takes longer text; this one
                // would refuse it. The sender gets it back as a dead letter, as for any refusal.
                self.store.remove_pending(item.id);
                self.store.push_dead_letter_to_hosted(
                    &item.chat,
                    &item.via,
                    item.id,
                    &normalize_target(&item.target),
                    &too_long_for_vitals(text_max),
                    item.request_id.as_deref().or(item.in_reply_to.as_deref()),
                    &preview_line(&item.text),
                    true,
                    Utc::now().timestamp(),
                );
                self.wake_chat(&item.chat);
                returned = true;
                continue;
            }
            let op = pending_to_operation(&item);
            let wire_op = if version == VERSION_V1 {
                op.for_v1_link()
            } else {
                op
            };
            let call_id = Uuid::new_v4();
            let deadline = Instant::now() + CALL_TIMEOUT;
            let deadline_ms = Utc::now().timestamp_millis() + CALL_TIMEOUT.as_millis() as i64;
            let Some(link) = self.connection.as_ref() else {
                break;
            };
            match link.output.try_send(ToMac::Call {
                id: call_id,
                deadline_ms,
                operation: wire_op,
            }) {
                Ok(()) => {
                    self.in_flight_pending.insert(item.id);
                    self.calls
                        .insert(call_id, InFlight::PendingDrain { deadline, item });
                }
                Err(_) => break,
            }
        }
        if returned {
            self.push_notices_and_cancellations();
        }
    }

    fn drop_connection(&mut self, now_ts: i64) {
        self.connection = None;
        self.connected_at = None;
        self.last_liveness_ts = None;
        self.hosted_roster_pushed = false;
        self.last_hosted_roster_sig.clear();
        if let Some(section) = self.checklists.take() {
            self.kept = section.data;
            self.kept_since = now_ts;
        }
        self.wanted.clear();
        self.in_flight_pending.clear();
        let calls: Vec<_> = self.calls.drain().collect();
        for (id, entry) in calls {
            match entry {
                InFlight::PendingDrain { item, .. } => {
                    if let Some(ref req_id) = item.request_id {
                        self.cancelled_in_flight.remove(req_id);
                    }
                }
                InFlight::Direct {
                    deadline,
                    reply,
                    mail,
                    checklist,
                } => {
                    if let Some(meta) = mail
                        && let Some(ref pending) = meta.pending_fallback
                    {
                        match self.enqueue_pending_fallback(&meta, pending, now_ts) {
                            Some(Ok(receipt)) => self.settle(id, deadline, reply, Ok(receipt)),
                            Some(Err(err)) => {
                                let _ = reply.send(Err(err));
                            }
                            None => {
                                let _ =
                                    reply.send(Err("request was cancelled while in flight".into()));
                            }
                        }
                    } else {
                        let error = match checklist {
                            Some(_) => LINK_LOST_DURING_WRITE,
                            None => OFFLINE,
                        };
                        let _ = reply.send(Err(error.into()));
                    }
                }
            }
        }
    }

    fn handle_wait_start(
        &mut self,
        chat: &str,
        via: Platform,
        unlimited: bool,
        now_ts: i64,
    ) -> WaitCheck {
        self.prune_waiters();
        if !self.is_v1_connected() && via.is_known() && !self.store.inbox_exists(chat, now_ts) {
            let recent = self.store.recent_platform_inboxes(via, chat, now_ts);
            if !recent.is_empty() {
                return WaitCheck::Err(format_unknown_wait_error(chat, via, &recent));
            }
        }
        let changed = match self.store.touch_inbox(chat, via, now_ts) {
            Ok(changed) => changed,
            Err(err) => return WaitCheck::Err(err),
        };
        if changed {
            self.push_hosted_roster(now_ts);
        }
        let msgs = self.store.pop_messages(chat, now_ts, unlimited);
        if !msgs.is_empty() {
            self.maybe_push_hosted_roster(now_ts);
            return WaitCheck::Messages(msgs);
        }
        if self.is_v1_connected() {
            return WaitCheck::ForwardV1;
        }
        let (tx, rx) = oneshot::channel();
        self.waiters.entry(chat.to_owned()).or_default().push(tx);
        WaitCheck::Wait(rx)
    }

    /// Notes on a hosted inbox which signed-in client used it last, so a suspicious mail from
    /// `@cloud-<chat>` can be traced to a client and its sign-in record.
    fn note_client(&self, chat: &str, via: Platform, client: &ClientTag) {
        if let (Some(id), true) = (client.id, via.is_known()) {
            self.store
                .note_inbox_client(chat, via.as_str(), &id.to_string());
        }
    }

    /// A hosted chat's text over `MAX_TEXT` is kept as a blob, so `mail_blob` reads it: for a
    /// hosted recipient, whose mail carries the short body, and for the sender's own chat when
    /// the text goes to the Mac. `None` for a text that fits a mail body.
    fn keep_long_text(&self, text: &str, now_ts: i64) -> Result<Option<Spilled>, String> {
        if text.len() <= MAX_TEXT {
            return Ok(None);
        }
        let spilled = spill(text);
        self.store.save_blob(&spilled.sha256, text, now_ts)?;
        Ok(Some(spilled))
    }

    /// The refusal for a text the connected Vitals would refuse itself, over the `text_max` its
    /// snapshot named. Without a link the text is queued and checked at drain.
    fn refuse_too_long_for_link(&self, text: &str) -> Option<String> {
        let max = self.connection.as_ref()?.text_max;
        (text.len() > max).then(|| {
            format!(
                "message is {} UTF-8 bytes; the Mac's Vitals takes at most {max} per mail. Send a \
                 shorter message or split it.",
                text.len()
            )
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_call(
        &mut self,
        id: Uuid,
        deadline: Instant,
        via: Platform,
        client: &ClientTag,
        operation: Operation,
        reply: Reply<ToolResult>,
        now_ts: i64,
    ) {
        match operation {
            Operation::ChecklistUpdate {
                chat,
                list,
                action,
                item,
                text,
                ask,
                full,
                ..
            } => {
                if let Err(err) = self.admit_checklist_update(&chat, via, &action, now_ts) {
                    let _ = reply.send(Err(err));
                    return;
                }
                let meta = Box::new(ChecklistUpdateMeta {
                    chat: chat.clone(),
                    via,
                    client: client.clone(),
                    action: action.clone(),
                    item: item.clone(),
                    full,
                });
                let wire_op = Operation::ChecklistUpdate {
                    chat,
                    list,
                    action,
                    item,
                    text,
                    ask,
                    via: Some(via.as_str().into()),
                    full: false,
                };
                self.forward_direct(id, deadline, wire_op, None, Some(meta), reply, now_ts);
            }
            Operation::MailQueue {} => {
                let refusal = match self.connection.as_ref() {
                    None => Some(OFFLINE),
                    Some(link) if !link.mail_queue => Some(VITALS_WITHOUT_QUEUE),
                    Some(_) => None,
                };
                if let Some(refusal) = refusal {
                    let _ = reply.send(Err(refusal.into()));
                    return;
                }
                self.forward_direct(id, deadline, operation, None, None, reply, now_ts);
            }
            Operation::MailRead {
                ref chat,
                unlimited,
            } => {
                let changed = match self.store.touch_inbox(chat, via, now_ts) {
                    Ok(c) => c,
                    Err(err) => {
                        let _ = reply.send(Err(err));
                        return;
                    }
                };
                if changed {
                    self.push_hosted_roster(now_ts);
                }
                let msgs = self.store.pop_messages(chat, now_ts, unlimited);
                if !msgs.is_empty() {
                    self.maybe_push_hosted_roster(now_ts);
                }
                if !msgs.is_empty() || !self.is_v1_connected() {
                    self.settle(id, deadline, reply, Ok(Value::Array(msgs)));
                } else {
                    self.forward_direct(id, deadline, operation, None, None, reply, now_ts);
                }
            }
            Operation::MailWait { .. } => {
                // Only reached when a v1 link is connected and hosted mailbox is empty.
                self.forward_direct(id, deadline, operation, None, None, reply, now_ts);
            }
            Operation::MailCancel {
                chat,
                request_id,
                reason,
            } => {
                self.handle_mail_cancel(id, deadline, via, chat, request_id, reason, reply, now_ts);
            }
            Operation::MailSend {
                chat,
                to,
                text,
                key,
                request_reply,
                urgent,
                wake_cold,
                replaces,
                ..
            } => {
                self.handle_mail_send(
                    id,
                    deadline,
                    via,
                    client,
                    chat,
                    to,
                    text,
                    key,
                    request_reply || urgent,
                    urgent,
                    wake_cold,
                    replaces,
                    reply,
                    now_ts,
                );
            }
            Operation::MailReply {
                chat,
                reply_id,
                text,
                key,
                ..
            } => {
                self.handle_mail_reply(
                    id, deadline, via, client, chat, reply_id, text, key, reply, now_ts,
                );
            }
        }
    }

    /// Opens or refreshes the hosted inbox `chat` for a write from `via`, which binds the name to
    /// that platform, and tells the Mac when its roster changed. The note names other active inboxes
    /// of the platform when this one is new: one conversation may have switched names.
    fn use_inbox(
        &mut self,
        chat: &str,
        via: Platform,
        now_ts: i64,
    ) -> Result<Option<String>, String> {
        let recent = if via.is_known() && !self.store.inbox_exists(chat, now_ts) {
            self.store.recent_platform_inboxes(via, chat, now_ts)
        } else {
            Vec::new()
        };
        let touch = self.store.touch_inbox_status(chat, via, now_ts)?;
        if touch.roster_changed {
            self.push_hosted_roster(now_ts);
        }
        Ok(
            (touch.created_new && !recent.is_empty())
                .then(|| format_drift_note(chat, via, &recent)),
        )
    }

    /// Whether a checklist write may go to the Mac: no other platform uses the chat name, as for
    /// mail, because Vitals records the write under that name as Alexander's own, and the connected
    /// Vitals knows the action. The write takes the name only once the Mac made it
    /// (`finalize_direct_result`): a failed one must not open an inbox, or `mail_wait` would no
    /// longer warn a chat that switched names.
    fn admit_checklist_update(
        &self,
        chat: &str,
        via: Platform,
        action: &ChecklistAction,
        now_ts: i64,
    ) -> Result<(), String> {
        self.store.check_inbox_access(chat, via, now_ts)?;
        let link = self.connection.as_ref().ok_or(OFFLINE)?;
        if action.needs_checklist_edit() && !link.checklist_edit {
            return Err(VITALS_WITHOUT_EDIT.into());
        }
        if action.needs_checklist_ask() && !link.checklist_ask {
            return Err(VITALS_WITHOUT_ASK.into());
        }
        Ok(())
    }

    /// Records a hosted message for `GET /confirm` before it can reach the Mac. A caller that gets
    /// an error does not pass the message on.
    #[allow(clippy::too_many_arguments)]
    fn carry(
        &self,
        client: &ClientTag,
        chat: &str,
        id: Uuid,
        text: &str,
        via: &str,
        op: &'static str,
        target: &str,
        asker: Option<&str>,
        now_ts: i64,
    ) -> Result<(), String> {
        self.store.record_carried(
            &Carried {
                chat: chat.to_owned(),
                id,
                sha256: Store::digest(text),
                via: via.to_owned(),
                client: client.label(),
                apps: client.apps.clone(),
                op,
                target: target.to_owned(),
                asker: asker.map(str::to_owned),
            },
            now_ts,
        )
    }

    /// Keeps a message at the hop limit until Alexander continues or dismisses it. One for a local
    /// inbox is carried now, under the id it goes out with when continued. A `reply` goes out as
    /// plain mail then, but the chat addressed the request, so its row names the reply ID.
    #[allow(clippy::too_many_arguments)]
    fn stop_at_hop_limit(
        &self,
        client: &ClientTag,
        key: Uuid,
        chat: &str,
        via: &str,
        op_kind: &str,
        target: &str,
        text: &str,
        in_reply_to: Option<&str>,
        now_ts: i64,
    ) {
        let release_id = Uuid::new_v4();
        let stopped = self.store.record_stopped(
            key,
            release_id,
            chat,
            via,
            op_kind,
            target,
            text,
            key,
            None,
            in_reply_to,
            &client.label(),
            &client.apps,
            now_ts,
        );
        if !stopped || hosted_target_chat(target).is_some() {
            return;
        }
        let (op, addressed) = match in_reply_to {
            Some(reply_id) => ("mail_reply", reply_id),
            None => ("mail_send", target),
        };
        let asker = in_reply_to.and_then(|reply_id| self.store.local_asker(chat, reply_id));
        if let Err(err) = self.carry(
            client,
            chat,
            release_id,
            text,
            via,
            op,
            addressed,
            asker.as_deref(),
            now_ts,
        ) {
            // The message stays stopped and can be continued; the Mac shows it as unconfirmed.
            eprintln!("agents-relay stopped message not recorded as carried: {err}");
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_mail_cancel(
        &mut self,
        call_id: Uuid,
        deadline: Instant,
        via: Platform,
        chat: String,
        request_id: String,
        reason: Option<String>,
        reply: Reply<ToolResult>,
        now_ts: i64,
    ) {
        if let Err(err) = self.store.check_inbox_access(&chat, via, now_ts) {
            let _ = reply.send(Err(err));
            return;
        }
        if self.store.inbox_exists(&chat, now_ts) {
            match self.store.touch_inbox(&chat, via, now_ts) {
                Ok(true) => self.push_hosted_roster(now_ts),
                Ok(false) => {}
                Err(err) => {
                    let _ = reply.send(Err(err));
                    return;
                }
            }
        }
        let effective_reason = reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("cancelled by sender")
            .to_owned();
        let in_flight = self.has_in_flight_request(&chat, &request_id);
        match self.store.cancel_owned_request(
            &chat,
            &request_id,
            &effective_reason,
            now_ts,
            in_flight,
        ) {
            Ok(CancelOutcome::Cancelled { needs_mac_cancel }) => {
                if in_flight {
                    self.cancelled_in_flight
                        .insert(request_id.clone(), effective_reason.clone());
                }
                self.recipient_absent_secs.remove(&request_id);
                if needs_mac_cancel {
                    self.push_cancellations();
                }
                self.maybe_push_hosted_roster(now_ts);
                let receipt = json!({
                    "chat": chat,
                    "requestID": request_id,
                    "cancelled": true,
                    "reason": effective_reason,
                });
                self.settle(call_id, deadline, reply, Ok(receipt));
            }
            Ok(CancelOutcome::AlreadyClosed) => {
                let receipt = json!({
                    "chat": chat,
                    "requestID": request_id,
                    "cancelled": false,
                    "state": "alreadyClosed",
                });
                self.settle(call_id, deadline, reply, Ok(receipt));
            }
            Err(err) => {
                let _ = reply.send(Err(err));
            }
        }
    }

    /// Commits a deferred `replaces` supersession after preflight validation and capacity checks pass.
    fn apply_replaces(
        &mut self,
        chat: &str,
        replaces: Option<String>,
        now_ts: i64,
    ) -> Result<(Option<String>, bool), String> {
        let Some(replace_id) = replaces else {
            return Ok((None, false));
        };
        let in_flight = self.has_in_flight_request(chat, &replace_id);
        match self
            .store
            .cancel_owned_request(chat, &replace_id, "superseded", now_ts, in_flight)?
        {
            CancelOutcome::Cancelled { needs_mac_cancel } => {
                if in_flight {
                    self.cancelled_in_flight
                        .insert(replace_id.clone(), "superseded".into());
                }
                self.recipient_absent_secs.remove(&replace_id);
                if needs_mac_cancel {
                    self.push_cancellations();
                }
                self.maybe_push_hosted_roster(now_ts);
                Ok((Some(replace_id), false))
            }
            CancelOutcome::AlreadyClosed => Ok((None, true)),
        }
    }

    /// Checks whether the live Mac link has room for one more direct call (plus any extra
    /// control frame such as a `replaces` `cancel_request`) before committing side effects.
    fn check_direct_capacity(&self, extra_frames: usize) -> Result<(), String> {
        let Some(link) = self.connection.as_ref() else {
            return Err(OFFLINE.into());
        };
        if self.calls.len() >= MAX_CALLS || link.output.capacity() < 1 + extra_frames {
            return Err(BUSY.into());
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_mail_send(
        &mut self,
        call_id: Uuid,
        deadline: Instant,
        via: Platform,
        client: &ClientTag,
        chat: String,
        to: String,
        text: String,
        supplied_key: Option<Uuid>,
        request_reply: bool,
        urgent: bool,
        wake_cold: bool,
        replaces: Option<String>,
        reply: Reply<ToolResult>,
        now_ts: i64,
    ) {
        if self.require_key && supplied_key.is_none() {
            let _ = reply.send(Err(KEY_REQUIRED_ERROR.into()));
            return;
        }
        if let Err(err) = self.store.check_inbox_access(&chat, via, now_ts) {
            let _ = reply.send(Err(err));
            return;
        }

        // From here on a hosted recipient is `cloud-<chat>`, however the caller spelled it.
        let mut gone_retry_err: Option<String> = None;
        let to = match self.store.hosted_chat(&to) {
            Ok(Some(chat)) => format!("cloud-{chat}"),
            Ok(None) => to,
            Err(err) => {
                let gone =
                    supplied_key.and_then(|key| self.store.sent_to_gone(&chat, key, &to, now_ts));
                let Some(gone) = gone else {
                    let _ = reply.send(Err(err));
                    return;
                };
                gone_retry_err = Some(err);
                gone
            }
        };
        let missing_key = supplied_key.is_none();
        let key = supplied_key.unwrap_or_else(Uuid::new_v4);
        let target = normalize_target(&to);
        let digest = Store::digest(&text);

        if !missing_key {
            match self
                .store
                .lookup_delivery(&chat, via, key, &target, &digest, now_ts)
            {
                IdempotencyLookup::Hit(receipt) => {
                    self.settle(call_id, deadline, reply, Ok(receipt));
                    return;
                }
                IdempotencyLookup::OtherChat(other) => {
                    let _ = reply.send(Err(format_other_chat_key_error(&other)));
                    return;
                }
                IdempotencyLookup::Conflict => {
                    let _ = reply.send(Err(KEY_CONFLICT_ERROR.into()));
                    return;
                }
                IdempotencyLookup::Miss => {
                    if let Some(err) = gone_retry_err {
                        let _ = reply.send(Err(err));
                        return;
                    }
                }
            }
        }

        let drift_note = match self.use_inbox(&chat, via, now_ts) {
            Ok(note) => note,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };

        // Validate ownership of `replaces` upfront without cancelling yet so any preflight or
        // delivery failure leaves the earlier request intact.
        if let Some(ref replace_id) = replaces
            && let Err(err) = self.store.check_request_owner(&chat, replace_id)
        {
            let _ = reply.send(Err(err));
            return;
        }

        let (thread, hop) = self.store.next_send_thread(&chat, now_ts);
        if Store::check_hop_limit(hop) {
            self.stop_at_hop_limit(
                client,
                key,
                &chat,
                via.as_str(),
                "send",
                &target,
                &text,
                None,
                now_ts,
            );
            self.push_notices_and_cancellations();
            let _ = reply.send(Err(HOP_LIMIT_ERROR.into()));
            return;
        }

        // Hosted -> hosted delivery (A1, A6): works with or without the Mac link.
        if let Some(dest_chat) = hosted_target_chat(&to) {
            let dest_changed = match self.store.ensure_recipient_inbox(dest_chat, now_ts) {
                Ok(c) => c,
                Err(err) => {
                    let _ = reply.send(Err(err));
                    return;
                }
            };
            if dest_changed {
                self.push_hosted_roster(now_ts);
            }
            let long = (text.len() > MAX_TEXT).then(|| spill(&text));
            let req_id = request_reply.then(|| Uuid::new_v4().hyphenated().to_string());
            let mut record = json!({
                "id": key.hyphenated().to_string(),
                "from": format!("cloud-{chat}"),
                "via": via.as_str(),
                "text": long.as_ref().map_or(text.as_str(), |long| long.short.as_str()),
                "thread": thread,
                "hop": hop,
            });
            if let Some(long) = &long {
                record["blob"] = blob_info(long);
            }
            if let Some(ref rid) = req_id {
                record["reply_id"] = json!(rid);
            }
            if urgent {
                record["urgent"] = json!("urgent");
            }
            let blob_pair = long.as_ref().map(|l| (l.sha256.as_str(), text.as_str()));
            match self.store.insert_message_with_blob(
                key, dest_chat, "message", &record, &thread, hop, now_ts, blob_pair,
            ) {
                Ok(true) => {}
                // Another message already carries this key as its id.
                Ok(false) => {
                    let _ = reply.send(Err(KEY_CONFLICT_ERROR.into()));
                    return;
                }
                Err(err) => {
                    let _ = reply.send(Err(err));
                    return;
                }
            }
            let (replaced, replace_already_closed) =
                match self.apply_replaces(&chat, replaces, now_ts) {
                    Ok(pair) => pair,
                    Err(err) => {
                        let _ = reply.send(Err(err));
                        return;
                    }
                };
            // Only a stored message opens a request; a refused one would expire as a false
            // "request expired" a day later.
            if let Some(ref rid) = req_id {
                self.store.record_request(
                    rid,
                    &chat,
                    false,
                    &format!("cloud-{dest_chat}"),
                    false,
                    &thread,
                    hop,
                    &text,
                    now_ts,
                );
            }
            self.store.note_order(dest_chat, &text);
            self.wake_chat(dest_chat);
            self.maybe_push_hosted_roster(now_ts);
            let mut receipt = json!({
                "id": key.hyphenated().to_string(),
                "state": "parked",
                "recipient": format!("cloud-{dest_chat}"),
            });
            if let Some(long) = &long {
                receipt["blob"] = blob_info(long);
            }
            if let Some(rid) = req_id {
                receipt["requestID"] = json!(rid);
            }
            if missing_key {
                receipt["warning"] = json!(KEY_WARNING);
            }
            annotate_receipt(&mut receipt, &chat, drift_note.as_deref());
            annotate_replace(&mut receipt, replaced.as_deref(), replace_already_closed);
            self.store
                .save_delivery(&chat, key, &target, &digest, &receipt, now_ts);
            self.settle(call_id, deadline, reply, Ok(receipt));
            return;
        }

        // Broadcast (Section 2.4): live local snapshot only, never queued offline.
        if is_broadcast(&to) {
            if !via.is_known() {
                let _ = reply.send(Err(UNVERIFIED_BROADCAST_ERROR.into()));
                return;
            }
            if self.connection.is_none() {
                let (replaced, replace_already_closed) =
                    match self.apply_replaces(&chat, replaces, now_ts) {
                        Ok(pair) => pair,
                        Err(err) => {
                            let _ = reply.send(Err(err));
                            return;
                        }
                    };
                let mut receipt = json!({
                    "id": key.hyphenated().to_string(),
                    "state": "delivered",
                    "recipients": [],
                });
                if missing_key {
                    receipt["warning"] = json!(KEY_WARNING);
                }
                annotate_receipt(&mut receipt, &chat, drift_note.as_deref());
                annotate_replace(&mut receipt, replaced.as_deref(), replace_already_closed);
                self.store
                    .save_delivery(&chat, key, &target, &digest, &receipt, now_ts);
                self.settle(call_id, deadline, reply, Ok(receipt));
                return;
            }
            if let Some(refusal) = self.refuse_too_long_for_link(&text) {
                let _ = reply.send(Err(refusal));
                return;
            }
            if let Err(err) = self.check_direct_capacity(usize::from(replaces.is_some())) {
                let _ = reply.send(Err(err));
                return;
            }
            if let Err(err) = self.carry(
                client,
                &chat,
                key,
                &text,
                via.as_str(),
                "mail_send",
                "all",
                None,
                now_ts,
            ) {
                let _ = reply.send(Err(err));
                return;
            }
            if let Err(err) = self.keep_long_text(&text, now_ts) {
                let _ = reply.send(Err(err));
                return;
            }
            let (replaced, replace_already_closed) =
                match self.apply_replaces(&chat, replaces, now_ts) {
                    Ok(pair) => pair,
                    Err(err) => {
                        let _ = reply.send(Err(err));
                        return;
                    }
                };
            let op = Operation::MailSend {
                chat: chat.clone(),
                to: "all".into(),
                text,
                key: Some(key),
                via: Some(via.as_str().into()),
                thread: Some(thread),
                hop: Some(hop),
                queued: false,
                request_reply,
                urgent,
                wake_cold,
                in_reply_to: None,
                released: None,
                request_id: None,
                replaces: None,
            };
            let meta = LiveMailMeta {
                chat,
                key,
                target,
                digest,
                missing_key,
                drift_note,
                replaced,
                replace_already_closed,
                pending_fallback: None,
            };
            self.forward_direct(call_id, deadline, op, Some(meta), None, reply, now_ts);
            return;
        }

        // Single local target (A2, A3, A7, A17). The request ID takes agent-mail's tag form and
        // travels with the call, live or queued, so the receipt and the answer agree (item E).
        if let Some(refusal) = self.refuse_too_long_for_link(&text) {
            let _ = reply.send(Err(refusal));
            return;
        }
        if self.connection.is_some()
            && let Err(err) = self.check_direct_capacity(usize::from(replaces.is_some()))
        {
            let _ = reply.send(Err(err));
            return;
        }
        if let Err(err) = self.carry(
            client,
            &chat,
            key,
            &text,
            via.as_str(),
            "mail_send",
            &to,
            None,
            now_ts,
        ) {
            let _ = reply.send(Err(err));
            return;
        }
        if let Err(err) = self.keep_long_text(&text, now_ts) {
            let _ = reply.send(Err(err));
            return;
        }
        let req_id = request_reply.then(|| Uuid::new_v4().simple().to_string());
        let pending_item = PendingMacItem {
            id: key,
            chat: chat.clone(),
            via: via.as_str().into(),
            op_kind: "send".into(),
            target: to.clone(),
            text: text.clone(),
            key,
            thread: thread.clone(),
            hop,
            request_reply,
            request_id: req_id,
            urgent,
            wake_cold,
            in_reply_to: None,
            released: None,
            client: client.label(),
            apps: client.apps.clone(),
        };

        if self.connection.is_none() {
            if let Err(err) = self.store.enqueue_pending(&pending_item, now_ts) {
                let _ = reply.send(Err(err));
                return;
            }
            let (replaced, replace_already_closed) =
                match self.apply_replaces(&chat, replaces, now_ts) {
                    Ok(pair) => pair,
                    Err(err) => {
                        let _ = reply.send(Err(err));
                        return;
                    }
                };
            let mut receipt = queued_receipt(&pending_item, missing_key);
            annotate_receipt(&mut receipt, &chat, drift_note.as_deref());
            annotate_replace(&mut receipt, replaced.as_deref(), replace_already_closed);
            self.store
                .save_delivery(&chat, key, &target, &digest, &receipt, now_ts);
            self.settle(call_id, deadline, reply, Ok(receipt));
            return;
        }

        let (replaced, replace_already_closed) = match self.apply_replaces(&chat, replaces, now_ts)
        {
            Ok(pair) => pair,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };

        let op = Operation::MailSend {
            chat: chat.clone(),
            to,
            text,
            key: Some(key),
            via: Some(via.as_str().into()),
            thread: Some(thread),
            hop: Some(hop),
            queued: false,
            request_reply,
            urgent,
            wake_cold,
            in_reply_to: None,
            released: None,
            request_id: pending_item.request_id.clone(),
            replaces: None,
        };
        let meta = LiveMailMeta {
            chat,
            key,
            target,
            digest,
            missing_key,
            drift_note,
            replaced,
            replace_already_closed,
            pending_fallback: self.is_v2_connected().then_some(pending_item),
        };
        self.forward_direct(call_id, deadline, op, Some(meta), None, reply, now_ts);
    }

    #[allow(clippy::too_many_arguments)]
    fn handle_mail_reply(
        &mut self,
        call_id: Uuid,
        deadline: Instant,
        via: Platform,
        client: &ClientTag,
        chat: String,
        reply_id: String,
        text: String,
        supplied_key: Option<Uuid>,
        reply: Reply<ToolResult>,
        now_ts: i64,
    ) {
        if self.require_key && supplied_key.is_none() {
            let _ = reply.send(Err(KEY_REQUIRED_ERROR.into()));
            return;
        }
        if let Err(err) = self.store.check_inbox_access(&chat, via, now_ts) {
            let _ = reply.send(Err(err));
            return;
        }

        let missing_key = supplied_key.is_none();
        let key = supplied_key.unwrap_or_else(Uuid::new_v4);
        let digest = Store::digest(&text);

        if !missing_key {
            match self
                .store
                .lookup_delivery(&chat, via, key, &reply_id, &digest, now_ts)
            {
                IdempotencyLookup::Hit(receipt) => {
                    self.settle(call_id, deadline, reply, Ok(receipt));
                    return;
                }
                IdempotencyLookup::OtherChat(other) => {
                    let _ = reply.send(Err(format_other_chat_key_error(&other)));
                    return;
                }
                IdempotencyLookup::Conflict => {
                    let _ = reply.send(Err(KEY_CONFLICT_ERROR.into()));
                    return;
                }
                IdempotencyLookup::Miss => {}
            }
        }

        let drift_note = match self.use_inbox(&chat, via, now_ts) {
            Ok(note) => note,
            Err(err) => {
                let _ = reply.send(Err(err));
                return;
            }
        };

        let req_info = self.store.lookup_request(&reply_id);
        if let Some(ref info) = req_info {
            // Only the intended hosted recipient (or a hosted chat whose own inbox received
            // a local request under this reply_id, e.g. multi-recipient or replayed IDs) may
            // answer or close a tracked request.
            let addressed_here = !info.target_local
                && (info.target == format!("cloud-{chat}")
                    || (info.asker_local && self.store.local_asker(&chat, &reply_id).is_some()));
            if !addressed_here {
                let _ = reply.send(Err("request was not addressed to this chat".into()));
                return;
            }
        } else if self.store.has_hosted_asker(&chat, &reply_id) {
            // The hosted->hosted request expired or was cancelled; never forward it to the Mac.
            let _ = reply.send(Err("request expired or was cancelled".into()));
            return;
        }
        let (thread_opt, hop_opt) = match &req_info {
            Some(info) => (Some(info.thread.clone()), Some(info.hop.saturating_add(1))),
            // Unknown/pre-v2 request owned by the Mac: let agent-mail resolve its real thread/hop
            // instead of fabricating a hop-limit stop against a raw reply_id.
            None => (None, None),
        };

        if let (Some(info), Some(hop)) = (&req_info, hop_opt)
            && Store::check_hop_limit(hop)
        {
            let target_label = if info.asker_local {
                info.asker_chat.clone()
            } else {
                format!("cloud-{}", info.asker_chat)
            };
            self.stop_at_hop_limit(
                client,
                key,
                &chat,
                via.as_str(),
                "reply",
                &target_label,
                &text,
                Some(&reply_id),
                now_ts,
            );
            self.store.close_request(&reply_id);
            if info.asker_local {
                self.store
                    .enqueue_cancellation(&reply_id, "hop limit", now_ts);
            } else {
                let asker_via = self.store.inbox_via(&info.asker_chat);
                self.store.push_dead_letter_to_hosted(
                    &info.asker_chat,
                    &asker_via,
                    key,
                    &format!("cloud-{chat}"),
                    "hop limit",
                    Some(&reply_id),
                    &info.preview,
                    false,
                    now_ts,
                );
                self.wake_chat(&info.asker_chat);
            }
            self.push_notices_and_cancellations();
            let _ = reply.send(Err(HOP_LIMIT_ERROR.into()));
            return;
        }

        // Hosted -> hosted reply.
        if let (Some(info), Some(thread), Some(hop)) = (req_info, thread_opt.clone(), hop_opt)
            && !info.asker_local
        {
            let long = (text.len() > MAX_TEXT).then(|| spill(&text));
            let mut record = json!({
                "id": key.hyphenated().to_string(),
                "from": format!("cloud-{chat}"),
                "via": via.as_str(),
                "text": long.as_ref().map_or(text.as_str(), |long| long.short.as_str()),
                "thread": thread,
                "hop": hop,
                "in_reply_to": reply_id,
            });
            if let Some(long) = &long {
                record["blob"] = blob_info(long);
            }
            let blob_pair = long.as_ref().map(|l| (l.sha256.as_str(), text.as_str()));
            match self.store.insert_message_with_blob(
                key,
                &info.asker_chat,
                "message",
                &record,
                &thread,
                hop,
                now_ts,
                blob_pair,
            ) {
                Ok(true) => {}
                // Another message already carries this key as its id.
                Ok(false) => {
                    let _ = reply.send(Err(KEY_CONFLICT_ERROR.into()));
                    return;
                }
                Err(err) => {
                    let _ = reply.send(Err(err));
                    return;
                }
            }
            // Only a stored reply answers the request; a refused one leaves it open, so a retry
            // with a new key still reaches the asker.
            self.store.close_request(&reply_id);
            self.wake_chat(&info.asker_chat);
            self.maybe_push_hosted_roster(now_ts);
            let mut receipt = json!({
                "id": key.hyphenated().to_string(),
                "state": "parked",
                "recipient": format!("cloud-{}", info.asker_chat),
                "inReplyTo": reply_id,
            });
            if let Some(long) = &long {
                receipt["blob"] = blob_info(long);
            }
            if missing_key {
                receipt["warning"] = json!(KEY_WARNING);
            }
            annotate_receipt(&mut receipt, &chat, drift_note.as_deref());
            self.store
                .save_delivery(&chat, key, &reply_id, &digest, &receipt, now_ts);
            self.settle(call_id, deadline, reply, Ok(receipt));
            return;
        }

        // Hosted -> local reply.
        if let Some(refusal) = self.refuse_too_long_for_link(&text) {
            let _ = reply.send(Err(refusal));
            return;
        }
        if self.connection.is_some()
            && let Err(err) = self.check_direct_capacity(0)
        {
            let _ = reply.send(Err(err));
            return;
        }
        if let Err(err) = self.carry(
            client,
            &chat,
            key,
            &text,
            via.as_str(),
            "mail_reply",
            &reply_id,
            self.store.local_asker(&chat, &reply_id).as_deref(),
            now_ts,
        ) {
            let _ = reply.send(Err(err));
            return;
        }
        if let Err(err) = self.keep_long_text(&text, now_ts) {
            let _ = reply.send(Err(err));
            return;
        }
        let pending_item = PendingMacItem {
            id: key,
            chat: chat.clone(),
            via: via.as_str().into(),
            op_kind: "reply".into(),
            target: reply_id.clone(),
            text: text.clone(),
            key,
            thread: thread_opt.clone().unwrap_or_default(),
            hop: hop_opt.unwrap_or(0),
            request_reply: false,
            request_id: None,
            urgent: false,
            wake_cold: false,
            in_reply_to: Some(reply_id.clone()),
            released: None,
            client: client.label(),
            apps: client.apps.clone(),
        };

        if self.connection.is_none() {
            if let Err(err) = self.store.enqueue_pending(&pending_item, now_ts) {
                let _ = reply.send(Err(err));
                return;
            }
            let mut receipt = queued_receipt(&pending_item, missing_key);
            annotate_receipt(&mut receipt, &chat, drift_note.as_deref());
            self.store
                .save_delivery(&chat, key, &reply_id, &digest, &receipt, now_ts);
            self.settle(call_id, deadline, reply, Ok(receipt));
            return;
        }

        let op = Operation::MailReply {
            chat: chat.clone(),
            reply_id: reply_id.clone(),
            text,
            key: Some(key),
            via: Some(via.as_str().into()),
            thread: thread_opt,
            hop: hop_opt,
            queued: false,
        };
        let meta = LiveMailMeta {
            chat,
            key,
            target: reply_id,
            digest,
            missing_key,
            drift_note,
            replaced: None,
            replace_already_closed: false,
            pending_fallback: self.is_v2_connected().then_some(pending_item),
        };
        self.forward_direct(call_id, deadline, op, Some(meta), None, reply, now_ts);
    }

    #[allow(clippy::too_many_arguments)]
    fn forward_direct(
        &mut self,
        id: Uuid,
        deadline: Instant,
        operation: Operation,
        mail: Option<LiveMailMeta>,
        checklist: Option<Box<ChecklistUpdateMeta>>,
        reply: Reply<ToolResult>,
        now_ts: i64,
    ) {
        let Some(link) = self.connection.as_ref() else {
            let _ = reply.send(Err(OFFLINE.into()));
            return;
        };
        if self.calls.len() >= MAX_CALLS {
            let _ = reply.send(Err(BUSY.into()));
            return;
        }
        let wire_op = if link.version == VERSION_V1 {
            operation.for_v1_link()
        } else {
            operation
        };
        let remaining = deadline.saturating_duration_since(Instant::now());
        let deadline_ms = Utc::now().timestamp_millis() + remaining.as_millis() as i64;
        match link.output.try_send(ToMac::Call {
            id,
            deadline_ms,
            operation: wire_op,
        }) {
            Ok(()) => {
                self.calls.insert(
                    id,
                    InFlight::Direct {
                        deadline,
                        reply,
                        mail,
                        checklist,
                    },
                );
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                let _ = reply.send(Err(BUSY.into()));
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.drop_connection(now_ts);
                if let Some(meta) = mail
                    && let Some(ref pending) = meta.pending_fallback
                {
                    match self.enqueue_pending_fallback(&meta, pending, now_ts) {
                        Some(Ok(receipt)) => self.settle(id, deadline, reply, Ok(receipt)),
                        Some(Err(err)) => {
                            let _ = reply.send(Err(err));
                        }
                        None => {
                            let _ = reply.send(Err("request was cancelled while in flight".into()));
                        }
                    }
                } else {
                    let _ = reply.send(Err(OFFLINE.into()));
                }
            }
        }
    }

    fn receive(&mut self, message: FromMac, now_ts: i64) {
        match message {
            FromMac::Checklists { checklists } => self.replace_checklists(checklists),
            FromMac::ChecklistChanges { set, removed } => self.change_checklists(set, &removed),
            FromMac::Roster { roster } => {
                let mirrored_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
                self.store.save_mac_roster(&roster, &mirrored_at);
                self.check_recipient_liveness(now_ts, true);
            }
            FromMac::Rules { rules } => self.save_rules(&rules),
            FromMac::Result {
                id,
                result,
                checklist,
            } => {
                if let Some(checklist) = checklist {
                    self.merge_checklist(checklist, true);
                }
                let Some(entry) = self.calls.remove(&id) else {
                    return;
                };
                match entry {
                    InFlight::Direct {
                        deadline,
                        reply,
                        mail,
                        checklist,
                    } => {
                        let answer = self.finalize_direct_result(result, mail, checklist, now_ts);
                        self.settle(id, deadline, reply, answer);
                    }
                    InFlight::PendingDrain { item, .. } => {
                        self.in_flight_pending.remove(&item.id);
                        self.finalize_pending_result(item, result, now_ts);
                    }
                }
            }
            FromMac::OutboundDeliver {
                key,
                sender,
                to_chat,
                text,
                thread,
                hop,
                request_reply,
                request_id,
                urgent,
                in_reply_to,
                released,
                blob,
            } => {
                let res = self.store.accept_outbound(
                    OutboundInput {
                        key,
                        sender,
                        to_chat,
                        text,
                        thread,
                        hop,
                        request_reply,
                        request_id,
                        urgent,
                        in_reply_to,
                        released,
                        blob,
                    },
                    now_ts,
                );
                let woke = res.wake_chat;
                if let Some(ref chat) = woke {
                    self.wake_chat(chat);
                }
                self.send_v2_frame(ToMac::OutboundAck {
                    key,
                    status: res.status,
                    error_code: res.error_code,
                    reason: res.reason,
                });
                if woke.is_some() {
                    self.maybe_push_hosted_roster(now_ts);
                }
            }
            FromMac::SenderRecord {
                key,
                to_chat,
                record,
            } => {
                let res = self
                    .store
                    .accept_sender_record(key, &to_chat, &record, now_ts);
                let woke = res.wake_chat;
                if let Some(ref chat) = woke {
                    self.wake_chat(chat);
                }
                self.send_v2_frame(ToMac::OutboundAck {
                    key,
                    status: res.status,
                    error_code: res.error_code,
                    reason: res.reason,
                });
                if woke.is_some() {
                    self.maybe_push_hosted_roster(now_ts);
                }
            }
            FromMac::Retract { key, to_chat } => match self.store.retract(key, &to_chat, now_ts) {
                Ok(status) => {
                    self.send_v2_frame(ToMac::RetractAck { key, status });
                    self.maybe_push_hosted_roster(now_ts);
                }
                // Without an answer Vitals asks again.
                Err(err) => eprintln!("agents-relay retract: {err}"),
            },
            FromMac::NoticesAck { notice_ids } => self.store.ack_notices(&notice_ids),
            FromMac::ContinueStopped { message_id, action } => match action {
                StoppedAction::Dismiss => self.store.dismiss_stopped(message_id),
                StoppedAction::Continue => {
                    if let Some((item, release_id, origin_at)) = self.store.peek_stopped(message_id)
                    {
                        // A build without numbers can have stopped one to `cloud-07`.
                        let numbered = self.store.hosted_chat(&item.target).ok().flatten();
                        if let Some(dest_chat) = numbered
                            .as_deref()
                            .or_else(|| hosted_target_chat(&item.target))
                        {
                            if self.store.ensure_recipient_inbox(dest_chat, now_ts) == Ok(true) {
                                self.push_hosted_roster(now_ts);
                            }
                            let long = (item.text.len() > MAX_TEXT).then(|| spill(&item.text));
                            let origin_from = self.store.hosted_address_at(&item.chat, origin_at);
                            let mut record = json!({
                                "id": item.id.hyphenated().to_string(),
                                "from": origin_from,
                                "via": item.via,
                                "text": long.as_ref().map_or(item.text.as_str(), |long| long.short.as_str()),
                                "thread": item.thread,
                                "hop": 0,
                                "released": item.released,
                            });
                            if let Some(long) = &long {
                                record["blob"] = blob_info(long);
                            }
                            if let Some(ref in_reply) = item.in_reply_to {
                                record["in_reply_to"] = json!(in_reply);
                            }
                            let blob_pair = long
                                .as_ref()
                                .map(|l| (l.sha256.as_str(), item.text.as_str()));
                            match self.store.insert_message_with_blob(
                                item.id,
                                dest_chat,
                                "message",
                                &record,
                                &item.thread,
                                0,
                                now_ts,
                                blob_pair,
                            ) {
                                Ok(_) => {
                                    self.store.complete_stopped(message_id, &release_id, now_ts);
                                    if item.in_reply_to.is_none() {
                                        self.store.note_order(dest_chat, &item.text);
                                    }
                                    self.wake_chat(dest_chat);
                                    self.maybe_push_hosted_roster(now_ts);
                                }
                                Err(err) => {
                                    eprintln!("agents-relay continue_stopped: {err}");
                                    self.store.push_dead_letter_to_hosted(
                                        &item.chat,
                                        &item.via,
                                        item.id,
                                        &format!("cloud-{dest_chat}"),
                                        "the relay could not store the released message",
                                        item.request_id.as_deref().or(item.in_reply_to.as_deref()),
                                        &preview_line(&item.text),
                                        true,
                                        now_ts,
                                    );
                                    self.wake_chat(&item.chat);
                                    self.push_notices_and_cancellations();
                                }
                            }
                        } else {
                            match self.store.enqueue_pending(&item, now_ts) {
                                Ok(()) => {
                                    self.store.complete_stopped(message_id, &release_id, now_ts);
                                    self.drain_pending();
                                }
                                Err(err) => {
                                    eprintln!(
                                        "agents-relay continue_stopped enqueue failed: {err}"
                                    );
                                }
                            }
                        }
                    }
                }
            },
            FromMac::CancelRequest { request_id, .. } => {
                self.store.close_request(&request_id);
                self.recipient_absent_secs.remove(&request_id);
                self.maybe_push_hosted_roster(now_ts);
            }
            FromMac::Snapshot { .. } => self.drop_connection(now_ts),
        }
    }

    fn finalize_direct_result(
        &mut self,
        result: Outcome,
        mail: Option<LiveMailMeta>,
        checklist: Option<Box<ChecklistUpdateMeta>>,
        now_ts: i64,
    ) -> ToolResult {
        match result {
            Outcome::Ok { mut data } => {
                if let Some(meta) = checklist {
                    if !meta.full {
                        data = compact_checklist_receipt(&data, &meta.action, &meta.item);
                    }
                    // Another platform can have taken the name since the write went out. The write
                    // stands, so the receipt says it instead of an error.
                    let note = self
                        .use_inbox(&meta.chat, meta.via, now_ts)
                        .unwrap_or_else(Some);
                    self.note_client(&meta.chat, meta.via, &meta.client);
                    if let Some(note) = note
                        && let Some(obj) = data.as_object_mut()
                    {
                        obj.insert("note".into(), json!(note));
                    }
                    return Ok(data);
                }
                if let Some(meta) = mail {
                    if self.is_v2_connected() {
                        annotate_receipt(&mut data, &meta.chat, meta.drift_note.as_deref());
                        annotate_replace(
                            &mut data,
                            meta.replaced.as_deref(),
                            meta.replace_already_closed,
                        );
                    }
                    let is_refused = data
                        .get("state")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s == "refused");
                    if is_refused
                        && let Some(reason) = hosted_refusal_reason(&data)
                        && let Some(obj) = data.as_object_mut()
                    {
                        obj.insert("reason".into(), json!(reason));
                    }
                    if is_refused {
                        if let Some(pending) = meta.pending_fallback
                            && let Some(req_id) = pending.request_id
                        {
                            self.cancelled_in_flight.remove(&req_id);
                        }
                    } else {
                        if meta.missing_key
                            && let Some(obj) = data.as_object_mut()
                            && self.is_v2_connected()
                        {
                            obj.insert("warning".into(), json!(KEY_WARNING));
                        }
                        self.store.save_delivery(
                            &meta.chat,
                            meta.key,
                            &meta.target,
                            &meta.digest,
                            &data,
                            now_ts,
                        );
                        if let Some(pending) = meta.pending_fallback {
                            let is_held = data
                                .get("state")
                                .and_then(Value::as_str)
                                .is_some_and(|s| s == "held");
                            if pending.op_kind == "reply" {
                                self.store.close_request(&pending.target);
                                self.recipient_absent_secs.remove(&pending.target);
                                self.maybe_push_hosted_roster(now_ts);
                            } else if pending.request_reply
                                && let Some(req_id) = data
                                    .get("requestID")
                                    .and_then(Value::as_str)
                                    .map(str::to_owned)
                                    .or(pending.request_id)
                            {
                                if is_held {
                                    self.cancelled_in_flight.remove(&req_id);
                                } else if let Some(reason) =
                                    self.cancelled_in_flight.remove(&req_id)
                                {
                                    // Re-enqueue cancellation in case the earlier cancel frame
                                    // raced ahead of the Mac committing this send.
                                    self.store.enqueue_cancellation(&req_id, &reason, now_ts);
                                    self.push_cancellations();
                                } else {
                                    let resolved_target = data
                                        .get("recipient")
                                        .and_then(Value::as_str)
                                        .filter(|s| !s.trim().is_empty())
                                        .map(normalize_target)
                                        .unwrap_or_else(|| normalize_target(&pending.target));
                                    self.store.record_request(
                                        &req_id,
                                        &pending.chat,
                                        false,
                                        &resolved_target,
                                        true,
                                        &pending.thread,
                                        pending.hop,
                                        &pending.text,
                                        now_ts,
                                    );
                                    self.maybe_push_hosted_roster(now_ts);
                                }
                            }
                        }
                    }
                }
                Ok(data)
            }
            Outcome::Error {
                message, retryable, ..
            } => {
                if let Some(meta) = mail
                    && let Some(ref pending) = meta.pending_fallback
                {
                    if retryable == Some(true) {
                        return match self.enqueue_pending_fallback(&meta, pending, now_ts) {
                            Some(res) => res,
                            None => Err("request was cancelled while in flight".into()),
                        };
                    }
                    if let Some(ref req_id) = pending.request_id {
                        self.cancelled_in_flight.remove(req_id);
                    }
                }
                Err(message)
            }
        }
    }

    fn finalize_pending_result(&mut self, item: PendingMacItem, result: Outcome, now_ts: i64) {
        match result {
            Outcome::Ok { data } => {
                self.store.remove_pending(item.id);
                if data.get("state").and_then(Value::as_str) == Some("refused") {
                    if let Some(ref req_id) = item.request_id {
                        self.cancelled_in_flight.remove(req_id);
                    }
                    // The sender was told "queuedForMac" and is waiting: agent-mail at dotfiles
                    // 008855e and older refuses a hosted text over 16,000 bytes this way.
                    let reason = hosted_refusal_reason(&data).unwrap_or_else(|| {
                        data.get("reason")
                            .and_then(Value::as_str)
                            .unwrap_or("refused by the Mac")
                            .to_owned()
                    });
                    self.store.push_dead_letter_to_hosted(
                        &item.chat,
                        &item.via,
                        item.id,
                        &normalize_target(&item.target),
                        &reason,
                        item.request_id.as_deref().or(item.in_reply_to.as_deref()),
                        &preview_line(&item.text),
                        true,
                        now_ts,
                    );
                    self.wake_chat(&item.chat);
                    self.push_notices_and_cancellations();
                    self.maybe_push_hosted_roster(now_ts);
                    return;
                }
                let is_held = data
                    .get("state")
                    .and_then(Value::as_str)
                    .is_some_and(|s| s == "held");
                if item.op_kind == "reply" {
                    self.store.close_request(&item.target);
                    self.recipient_absent_secs.remove(&item.target);
                    self.maybe_push_hosted_roster(now_ts);
                } else if item.request_reply
                    && let Some(req_id) = data
                        .get("requestID")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                        .or(item.request_id)
                {
                    if is_held {
                        self.cancelled_in_flight.remove(&req_id);
                    } else if let Some(reason) = self.cancelled_in_flight.remove(&req_id) {
                        self.store.enqueue_cancellation(&req_id, &reason, now_ts);
                        self.push_cancellations();
                    } else {
                        let resolved_target = data
                            .get("recipient")
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                            .map(normalize_target)
                            .unwrap_or_else(|| normalize_target(&item.target));
                        self.store.record_request(
                            &req_id,
                            &item.chat,
                            false,
                            &resolved_target,
                            true,
                            &item.thread,
                            item.hop,
                            &item.text,
                            now_ts,
                        );
                        self.maybe_push_hosted_roster(now_ts);
                    }
                }
            }
            Outcome::Error {
                message,
                code,
                retryable,
            } => {
                if retryable == Some(false) {
                    if let Some(ref req_id) = item.request_id {
                        self.cancelled_in_flight.remove(req_id);
                    }
                    self.store.remove_pending(item.id);
                    let reason = match code.as_deref() {
                        Some("unknown_recipient") => "unknown recipient",
                        Some("ambiguous_recipient") => "ambiguous recipient",
                        Some("request_not_found") => "request expired",
                        Some("hop_limit") => "hop limit",
                        _ => message.as_str(),
                    };
                    self.store.push_dead_letter_to_hosted(
                        &item.chat,
                        &item.via,
                        item.id,
                        &normalize_target(&item.target),
                        reason,
                        item.request_id.as_deref().or(item.in_reply_to.as_deref()),
                        &preview_line(&item.text),
                        true,
                        now_ts,
                    );
                    self.wake_chat(&item.chat);
                    self.push_notices_and_cancellations();
                }
            }
        }
    }

    fn replace_checklists(&mut self, checklists: Vec<Checklist>) {
        let pushed_at = Utc::now();
        let data = checklists
            .into_iter()
            .map(|data| Mirror { pushed_at, data })
            .collect();
        self.checklists = Some(Mirror { pushed_at, data });
        self.kept.clear();
        self.tags.clear();
        self.wanted.clear();
    }

    /// Go on with the lists of the last link that are still the same, and ask for the others.
    fn adopt_checklists(&mut self, now: HashMap<Uuid, String>) {
        let pushed_at = Utc::now();
        let mut data = std::mem::take(&mut self.kept);
        data.retain_mut(|list| {
            list.pushed_at = pushed_at;
            let tag = self.tags.get(&list.data.id);
            tag.is_some() && tag == now.get(&list.data.id)
        });
        let here: HashSet<Uuid> = data.iter().map(|list| list.data.id).collect();
        self.tags.retain(|id, _| here.contains(id));
        self.wanted = now.into_keys().filter(|id| !here.contains(id)).collect();
        self.checklists = Some(Mirror { pushed_at, data });
        let ids = self.wanted.iter().copied().collect();
        self.send_v2_frame(ToMac::ChecklistsWanted { ids });
    }

    fn change_checklists(&mut self, set: Vec<TaggedChecklist>, removed: &[Uuid]) {
        for TaggedChecklist { tag, checklist } in set {
            let id = checklist.id;
            self.wanted.remove(&id);
            // Only a web chat's result, which has no tag, can be ahead of a list from the Mac.
            let guarded = !self.tags.contains_key(&id);
            if self.merge_checklist(checklist, guarded) {
                self.tags.insert(id, tag);
            }
        }
        if let Some(section) = &mut self.checklists
            && !removed.is_empty()
        {
            section.pushed_at = Utc::now();
            section.data.retain(|list| !removed.contains(&list.data.id));
        }
        for id in removed {
            self.tags.remove(id);
            self.wanted.remove(id);
        }
    }

    /// Whether the mirror took the list. With `guarded` it keeps a copy of a higher revision.
    fn merge_checklist(&mut self, checklist: Checklist, guarded: bool) -> bool {
        // What came without a tag is asked for again by the next link.
        let id = checklist.id;
        let Some(section) = &mut self.checklists else {
            return false;
        };
        let mirrored = Mirror::new(checklist);
        if let Some(previous) = section
            .data
            .iter_mut()
            .find(|list| list.data.id == mirrored.data.id)
        {
            if guarded && previous.data.revision > mirrored.data.revision {
                return false;
            }
            section.pushed_at = mirrored.pushed_at;
            *previous = mirrored;
        } else {
            section.pushed_at = mirrored.pushed_at;
            section.data.push(mirrored);
        }
        self.tags.remove(&id);
        true
    }

    /// Keep each rules file that names a known platform and fits a mail body. Anything else,
    /// an oversized file included, leaves the stored file of that platform as it is.
    fn save_rules(&self, rules: &[RulesFile]) {
        let mirrored_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        for file in rules {
            let known = [Platform::ClaudeAi, Platform::GeminiWeb]
                .iter()
                .any(|platform| platform.as_str() == file.platform);
            if known && is_valid_text(&file.text) {
                self.store
                    .save_mac_rules(&file.platform, &file.text, &mirrored_at);
            }
        }
    }

    /// The stored rules file of the caller's platform. It is read from the store alone, so it
    /// is served while the Mac is offline and after a restart.
    fn read_rules(&self, via: Platform) -> ToolResult {
        let file = match via {
            Platform::ClaudeAi => "CLAUDE.md",
            Platform::GeminiWeb => "gemini-web.md",
            Platform::Unknown => return Err(RULES_UNKNOWN_PLATFORM.into()),
        };
        let rules = self
            .store
            .load_mac_rules(via.as_str())
            .ok_or_else(|| RULES_NOT_MIRRORED.to_owned())?;
        Ok(json!({
            "file": file,
            "platform": via.as_str(),
            "macOnline": self.connection.is_some(),
            "mirroredAt": rules.mirrored_at,
            "bytes": rules.text.len(),
            "sha256": rules.sha256,
            "text": rules.text,
        }))
    }

    /// One slice of a long message from the relay's store, for `mail_blob`. `chat` must be an
    /// inbox on the relay that the caller's platform may use, as `mail_read` and `mail_wait` find
    /// it, and the call counts as a use of that inbox (its time and client are recorded). Within
    /// that, the hash is the key: a chat learns it from the mail that names it.
    fn read_blob(
        &mut self,
        chat: &str,
        via: Platform,
        client: &ClientTag,
        sha256: &str,
        offset: usize,
        now_ts: i64,
    ) -> ToolResult {
        if !self.store.inbox_exists(chat, now_ts) {
            return Err(format!(
                "chat '{chat}' has no inbox on the relay; pass this conversation's chat name, the one \
                 its mail_read and mail_send calls use"
            ));
        }
        self.store.check_inbox_access(chat, via, now_ts)?;
        if self.store.touch_inbox(chat, via, now_ts)? {
            self.push_hosted_roster(now_ts);
        }
        self.note_client(chat, via, client);
        let key = normalize_sha256(sha256).ok_or_else(|| BLOB_HASH_ERROR.to_owned())?;
        let text = self.store.load_blob(&key).ok_or_else(|| {
            format!(
                "the relay holds no long message with SHA-256 {key}. It keeps one for 7 days after \
                 its last mail; a long message between agents on the Mac stays there (agent-mail blob)."
            )
        })?;
        let bytes = text.len();
        if offset >= bytes || !text.is_char_boundary(offset) {
            return Err(format!(
                "offset {offset} is not the start of a slice of this {bytes}-byte message; start at 0 \
                 and pass on nextOffset"
            ));
        }
        let mut end = (offset + BLOB_SLICE).min(bytes);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        Ok(json!({
            "sha256": key,
            "bytes": bytes,
            "offset": offset,
            "nextOffset": (end < bytes).then_some(end),
            "text": &text[offset..end],
        }))
    }

    fn read(&self, read: Read, now_ts: i64) -> ToolResult {
        if let Read::Rules(via) = read {
            return self.read_rules(via);
        }
        if let Read::Confirm { chat, id, sha256 } = &read {
            return self
                .store
                .confirm_carried(chat, *id, sha256, now_ts)
                .map(Option::unwrap_or_default);
        }
        if let Read::Roster {
            include_stale,
            unlimited,
        } = read
        {
            let (mirrored_at, peers) = match self.store.load_mac_roster() {
                Some((at, peers)) => (Some(at), peers),
                None => (None, Vec::new()),
            };
            let active_cutoff = now_ts - HOSTED_ACTIVE_WINDOW_SECS;
            let mut rows = self.store.hosted_roster_detailed(now_ts);
            rows.retain(|row| {
                include_stale
                    || row.unread_count > 0
                    || row.open_requests > 0
                    || row.last_call_ts >= active_cutoff
            });
            // The latest callers first, so a cut leaves out the ones idle longest.
            rows.sort_by_key(|row| std::cmp::Reverse(row.last_call_ts));
            let mut hosted: Vec<Value> = rows
                .into_iter()
                .map(|row| {
                    let mut chat = json!({
                        "name": row.entry.name,
                        "address": row.entry.address,
                        "via": row.entry.via,
                        "lastCallAt": row.entry.last_call_at,
                        "unreadCount": row.unread_count,
                        "openRequests": row.open_requests,
                    });
                    if !row.works_for.is_empty() {
                        chat["worksFor"] = json!(row.works_for);
                    }
                    chat
                })
                .collect();
            // Only bytes count here: an address that is missing can't be written to.
            let bytes = if unlimited { usize::MAX } else { ANSWER_BYTES };
            let mut room = Room::of(usize::MAX, bytes);
            let mut peers = peers;
            let all = peers.len() + hosted.len();
            peers.truncate(room.fit(&peers));
            hosted.truncate(room.fit(&hosted));
            let left = all - peers.len() - hosted.len();
            let mut answer = json!({
                "macOnline": self.connection.is_some(),
                "mirroredAt": mirrored_at,
                "peers": peers,
                "hosted": hosted,
            });
            if left > 0 {
                answer["more"] = more(left, "agents, idle longest");
            }
            return Ok(answer);
        }
        let mirror = self.checklists.as_ref().ok_or_else(|| OFFLINE.to_owned())?;
        if !self.wanted.is_empty() {
            return Err(LOADING.into());
        }
        match read {
            Read::Summaries {
                include_finished,
                unlimited,
            } => {
                let mut lists: Vec<_> = mirror
                    .data
                    .iter()
                    .map(|list| &list.data)
                    .filter(|list| include_finished || list.finished_at.is_none())
                    .collect();
                lists.sort_by(|a, b| {
                    a.finished_at
                        .is_some()
                        .cmp(&b.finished_at.is_some())
                        .then_with(|| b.updated_at.cmp(&a.updated_at))
                        .then_with(|| a.id.cmp(&b.id))
                });
                let mut summaries: Vec<_> = lists
                    .into_iter()
                    .map(|list| {
                        let mut summary = json!({
                            "id": list.id, "title": list.title, "workspace": list.workspace,
                            "revision": list.revision, "updatedAt": list.updated_at,
                            "finishedAt": list.finished_at, "itemCount": list.items.len(),
                            "completedCount": list.items.iter().filter(|item| item.done).count(),
                        });
                        if let Some(short) = list.other.get("short") {
                            summary["short"] = short.clone();
                        }
                        summary
                    })
                    .collect();
                let named = Room::new(unlimited).fit(&summaries);
                let left = summaries.len() - named;
                summaries.truncate(named);
                let mut answer = mirror.answer(summaries);
                if left > 0 {
                    answer["more"] = more(left, "checklists, changed longest ago");
                }
                Ok(answer)
            }
            Read::Checklist {
                id,
                include_audit,
                unlimited,
            } => {
                let list = find(&mirror.data, id)?;
                let mut value = serde_json::to_value(&list.data).unwrap_or(Value::Null);
                if !include_audit && let Some(obj) = value.as_object_mut() {
                    obj.remove("audit");
                }
                let left = if unlimited { None } else { shorten(&mut value) };
                let mut answer = list.answer(value);
                if let Some(left) = left {
                    answer["more"] = left;
                }
                Ok(answer)
            }
            Read::Changes { list, revision } => {
                let list = find(&mirror.data, list)?;
                Ok(list.answer(changes(&list.data, revision)?))
            }
            Read::Roster { .. } | Read::Rules(_) | Read::Blob { .. } | Read::Confirm { .. } => {
                unreachable!()
            }
        }
    }
}

/// Name, address, platform, unread count, open requests and recency step of each hosted inbox: what
/// Vitals shows, or shows or hides a hosted row by. Without the step a chat that called again after
/// two idle hours with nothing unread or open stayed hidden in Vitals (2026-12-21).
type HostedRosterSig = (String, String, String, i64, i64, i64);

fn hosted_roster_sig(rows: &[crate::store::HostedRosterRow]) -> Vec<HostedRosterSig> {
    rows.iter()
        .map(|row| {
            (
                row.entry.name.clone(),
                row.entry.address.clone(),
                row.entry.via.clone(),
                row.unread_count,
                row.open_requests,
                crate::store::recency_step(row.last_call_ts),
            )
        })
        .collect()
}

fn canonical_peer_key(raw: &str) -> String {
    let bare = normalize_target(raw);
    let trimmed = if let Some((head, tail)) = bare.rsplit_once(" [")
        && tail.ends_with(']')
    {
        head.trim()
    } else {
        bare.as_str()
    };
    trimmed.to_ascii_lowercase()
}

fn live_local_peer_names(peers: &[Value]) -> HashSet<String> {
    let mut names = HashSet::new();
    for peer in peers {
        for field in ["address", "name"] {
            if let Some(val) = peer.get(field).and_then(Value::as_str) {
                let key = canonical_peer_key(val);
                if !key.is_empty() {
                    names.insert(key);
                }
            }
        }
        if let Some(aliases) = peer.get("aliases").and_then(Value::as_array) {
            for alias in aliases.iter().filter_map(Value::as_str) {
                let key = canonical_peer_key(alias);
                if !key.is_empty() {
                    names.insert(key);
                }
            }
        }
    }
    names
}

fn compact_checklist_receipt(data: &Value, action: &ChecklistAction, item_arg: &str) -> Value {
    let items = data.get("items").and_then(Value::as_array);
    let matched_item = match action {
        ChecklistAction::Add => items.and_then(|arr| arr.last()),
        ChecklistAction::Check
        | ChecklistAction::Uncheck
        | ChecklistAction::AssignHuman
        | ChecklistAction::AssignAgents
        | ChecklistAction::Edit
        | ChecklistAction::Remove
        | ChecklistAction::Ask => items.and_then(|arr| {
            arr.iter().find(|it| {
                it.get("id")
                    .and_then(Value::as_str)
                    .is_some_and(|id| id.eq_ignore_ascii_case(item_arg))
            })
        }),
    };
    let mut receipt = serde_json::Map::new();
    if let Some(id) = data.get("id") {
        receipt.insert("id".into(), id.clone());
    }
    if let Some(rev) = data.get("revision") {
        receipt.insert("revision".into(), rev.clone());
    }
    if let Some(item) = matched_item {
        if let Some(item_id) = item.get("id") {
            receipt.insert("itemID".into(), item_id.clone());
        }
        if let Some(done) = item.get("done") {
            receipt.insert("done".into(), done.clone());
        }
        if let Some(for_human) = item.get("forHuman") {
            receipt.insert("forHuman".into(), for_human.clone());
        }
    } else if !matches!(action, ChecklistAction::Add) {
        receipt.insert("itemID".into(), json!(item_arg));
    }
    if matches!(action, ChecklistAction::Remove) {
        // Said from the list the Mac sent back, not from the call.
        let gone = items.is_some() && matched_item.is_none();
        receipt.insert("removed".into(), json!(gone));
    }
    if let Some(finished) = data.get("finishedAt")
        && !finished.is_null()
    {
        receipt.insert("finishedAt".into(), finished.clone());
    }
    Value::Object(receipt)
}

fn annotate_replace(receipt: &mut Value, replaced: Option<&str>, replace_already_closed: bool) {
    if let Some(obj) = receipt.as_object_mut() {
        if let Some(req_id) = replaced {
            obj.insert("replaced".into(), json!(req_id));
        } else if replace_already_closed {
            obj.insert("replaceStatus".into(), json!("alreadyClosed"));
        }
    }
}

fn annotate_receipt(receipt: &mut Value, chat: &str, drift_note: Option<&str>) {
    if let Some(obj) = receipt.as_object_mut() {
        obj.insert("chat".into(), json!(chat));
        if let Some(note) = drift_note {
            obj.insert("note".into(), json!(note));
        }
    }
}

fn format_age(age_secs: i64) -> String {
    if age_secs < 60 {
        format!("{age_secs}s ago")
    } else if age_secs < 3600 {
        format!("{}m ago", age_secs / 60)
    } else {
        format!("{}h ago", age_secs / 3600)
    }
}

fn format_recent_inboxes(inboxes: &[ActivePlatformInbox]) -> String {
    inboxes
        .iter()
        .map(|inbox| {
            let req_word = if inbox.open_requests == 1 {
                "open request"
            } else {
                "open requests"
            };
            format!(
                "{} ({}, {} unread, {} {req_word})",
                inbox.name,
                format_age(inbox.age_secs),
                inbox.unread,
                inbox.open_requests
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_drift_note(chat: &str, via: Platform, recent: &[ActivePlatformInbox]) -> String {
    format!(
        "New inbox '{chat}' created while another {} inbox is active: {}. Keep one chat name for the whole conversation; if this is the same conversation, check mail_read on that name instead of switching names.",
        via.as_str(),
        format_recent_inboxes(recent)
    )
}

fn format_unknown_wait_error(chat: &str, via: Platform, recent: &[ActivePlatformInbox]) -> String {
    format!(
        "unknown chat '{chat}' has no inbox or open request; recent {} inbox(es): {}. Reuse the exact chat name from your mail_send receipt instead of inventing a new one.",
        via.as_str(),
        format_recent_inboxes(recent)
    )
}

fn format_other_chat_key_error(other_chat: &str) -> String {
    format!(
        "delivery key already used by chat '{other_chat}'; reuse the same chat name on retries instead of inventing a new one"
    )
}

/// What a receipt says about a long message: the hash `mail_blob` reads it by, and its size.
fn blob_info(long: &Spilled) -> Value {
    json!({"sha256": long.sha256, "bytes": long.bytes})
}

fn queued_receipt(item: &PendingMacItem, missing_key: bool) -> Value {
    let mut receipt = json!({
        "id": item.id.hyphenated().to_string(),
        "state": "queuedForMac",
        "recipient": normalize_target(&item.target),
    });
    if item.text.len() > MAX_TEXT {
        receipt["blob"] = blob_info(&spill(&item.text));
    }
    if let Some(ref rid) = item.request_id {
        receipt["requestID"] = json!(rid);
    }
    if let Some(ref in_reply) = item.in_reply_to {
        receipt["inReplyTo"] = json!(in_reply);
    }
    if missing_key {
        receipt["warning"] = json!(KEY_WARNING);
    }
    receipt
}

fn pending_to_operation(item: &PendingMacItem) -> Operation {
    if item.op_kind == "reply" {
        let has_thread = !item.thread.is_empty();
        Operation::MailReply {
            chat: item.chat.clone(),
            reply_id: item.target.clone(),
            text: item.text.clone(),
            key: Some(item.key),
            via: Some(item.via.clone()),
            thread: has_thread.then(|| item.thread.clone()),
            hop: has_thread.then_some(item.hop),
            queued: true,
        }
    } else {
        Operation::MailSend {
            chat: item.chat.clone(),
            to: item.target.clone(),
            text: item.text.clone(),
            key: Some(item.key),
            via: Some(item.via.clone()),
            thread: Some(item.thread.clone()),
            hop: Some(item.hop),
            queued: true,
            request_reply: item.request_reply,
            urgent: item.urgent,
            wake_cold: item.wake_cold,
            in_reply_to: item.in_reply_to.clone(),
            released: item.released.clone(),
            // Items queued before 2026-12-05 hold a hyphenated relay UUID, which agent-mail
            // refuses; they keep the Mac's own tag as before.
            request_id: item.request_id.clone().filter(|id| {
                id.len() == 32 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            }),
            replaces: None,
        }
    }
}

fn find(lists: &[Mirror<Checklist>], id: Uuid) -> Result<&Mirror<Checklist>, String> {
    lists
        .iter()
        .find(|list| list.data.id == id)
        .ok_or_else(|| "The checklist could not be found.".into())
}

/// What an answer says about the rows it leaves out.
fn more(left: usize, what: &str) -> Value {
    json!({
        "left": left,
        "text": format!("{left} more {what}, are left out. Pass unlimited: true only if you need all of them."),
    })
}

/// Cuts one checklist to `ANSWER_BYTES`: open items stay before done ones, and of the done ones and
/// of the activity the newest stay. Items keep their order. Says what is left out, if anything is.
fn shorten(list: &mut Value) -> Option<Value> {
    let events = list["audit"].as_array().map_or(0, Vec::len);
    let bytes = if events > 0 {
        ANSWER_BYTES / 2
    } else {
        ANSWER_BYTES
    };
    let (mut open_left, mut done_left, mut events_left) = (0, 0, 0);
    if let Some(items) = list.get_mut("items").and_then(Value::as_array_mut) {
        let done = |item: &Value| item["done"] == true;
        let mut order: Vec<usize> = (0..items.len()).filter(|&at| !done(&items[at])).collect();
        order.extend((0..items.len()).rev().filter(|&at| done(&items[at])));
        let fits = Room::of(usize::MAX, bytes).fit(order.iter().map(|&at| &items[at]));
        let left: HashSet<usize> = order.split_off(fits).into_iter().collect();
        done_left = left.iter().filter(|&&at| done(&items[at])).count();
        open_left = left.len() - done_left;
        let mut at = 0;
        items.retain(|_| {
            at += 1;
            !left.contains(&(at - 1))
        });
    }
    if let Some(audit) = list.get_mut("audit").and_then(Value::as_array_mut) {
        events_left = events - Room::of(usize::MAX, bytes).fit(audit.iter().rev());
        audit.drain(..events_left);
    }
    (open_left + done_left + events_left > 0).then(|| {
        json!({
            "openItemsLeft": open_left,
            "doneItemsLeft": done_left,
            "eventsLeft": events_left,
            "text": format!(
                "Left out: {open_left} open items, {done_left} done items and {events_left} older events. \
                 Pass unlimited: true only if you need all of them."
            ),
        })
    })
}

fn changes(list: &Checklist, cursor: u64) -> ToolResult {
    if cursor > list.revision {
        return Err("The revision must be between zero and the current checklist revision.".into());
    }
    let pruned = list.audit.first().map_or(cursor < list.revision, |first| {
        cursor < first.revision.saturating_sub(1)
    });
    let mut events: Vec<_> = list
        .audit
        .iter()
        .filter(|event| event.revision > cursor && event.actor.human)
        .collect();
    let fits = Room::of(usize::MAX, ANSWER_BYTES).fit(events.iter().copied());
    let Some(next) = events.get(fits).map(|event| event.revision) else {
        return Ok(json!({ "revision": list.revision, "historyPruned": pruned, "events": events }));
    };
    // The cursor goes on from `revision`, so the cut falls between two revisions.
    let before = events.partition_point(|event| event.revision < next);
    let end = if before > 0 {
        before
    } else {
        events.partition_point(|event| event.revision <= next)
    };
    let left = events.len() - end;
    events.truncate(end);
    let mut answer = json!({
        "revision": events.last().map_or(list.revision, |event| event.revision),
        "historyPruned": pruned,
        "events": events,
    });
    if left > 0 {
        answer["more"] = json!({
            "left": left,
            "text": format!("{left} later changes follow. Call checklist_changes again with this revision."),
        });
    }
    Ok(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{HOP_LIMIT, ItemAsk};

    fn checklist(items: Vec<Value>, audit: Vec<Value>) -> Checklist {
        serde_json::from_value(json!({
            "id": Uuid::new_v4(), "title": "Invented", "workspace": "/x", "revision": 90,
            "updatedAt": "2026-12-27T12:00:00Z", "finishedAt": null, "items": items, "audit": audit,
        }))
        .unwrap()
    }

    #[test]
    fn a_long_checklist_keeps_its_open_items_and_says_what_is_left_out() {
        // 60 items of about 1 KB: every tenth is open.
        let items = (0..60)
            .map(|n| json!({"id": n, "text": "x".repeat(1000), "done": n % 10 != 0}))
            .collect();
        let events = (0..60)
            .map(|n| json!({"revision": n, "actor": {"human": false}, "text": "y".repeat(1000)}))
            .collect();
        let mut value = serde_json::to_value(checklist(items, events)).unwrap();
        let left = shorten(&mut value).unwrap();
        assert!(value.to_string().len() < ANSWER_BYTES + 1000);
        let kept: Vec<u64> = value["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_u64().unwrap())
            .collect();
        assert!((0..6).all(|n| kept.contains(&(n * 10))), "{kept:?}");
        assert!(kept.is_sorted() && kept.contains(&59) && !kept.contains(&1));
        assert_eq!(left["openItemsLeft"], 0);
        assert_eq!(left["doneItemsLeft"], 60 - kept.len());
        let events = value["audit"].as_array().unwrap();
        assert_eq!(events.last().unwrap()["revision"], 59);
        assert_eq!(left["eventsLeft"], 60 - events.len());

        let mut short =
            serde_json::to_value(checklist(vec![json!({"done": true})], vec![])).unwrap();
        let before = short.clone();
        assert!(shorten(&mut short).is_none());
        assert_eq!(short, before);
    }

    #[test]
    fn following_the_revision_of_a_cut_answer_reaches_every_change_once() {
        // Three events per revision, so a cut by size alone would fall inside one.
        let events = (0..90)
            .map(|n| json!({"revision": n / 3 + 61, "actor": {"human": true}, "n": n, "text": "z".repeat(900)}))
            .collect();
        let list = checklist(vec![], events);
        let (mut cursor, mut seen, mut calls) = (60, Vec::new(), 0);
        loop {
            let answer = changes(&list, cursor).unwrap();
            assert!(answer.to_string().len() < ANSWER_BYTES + 1000);
            seen.extend(
                answer["events"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|e| e["n"].as_u64().unwrap()),
            );
            cursor = answer["revision"].as_u64().unwrap();
            calls += 1;
            if answer.get("more").is_none() {
                break;
            }
        }
        assert_eq!(seen, (0..90).collect::<Vec<_>>());
        assert_eq!(cursor, 90);
        assert!(calls > 1);
    }

    /// A Vitals whose snapshot names its version and nothing else.
    fn vitals(version: u8) -> VitalsBuild {
        VitalsBuild {
            version,
            ..VitalsBuild::default()
        }
    }

    /// The checklist call that `via` makes, as a Vitals of `build` gets it.
    async fn checklist_call(build: VitalsBuild, via: Platform) -> Value {
        let broker = Broker::start();
        let (output, mut mailbox) = mpsc::channel(16);
        let _replaced = broker
            .connect(Uuid::new_v4(), build, output, Lists::default(), vec![])
            .await
            .unwrap();
        let operation = Operation::ChecklistUpdate {
            chat: "alpha".into(),
            list: Uuid::new_v4(),
            action: ChecklistAction::Remove,
            item: Uuid::new_v4().to_string(),
            text: None,
            ask: ItemAsk::default(),
            via: None,
            full: false,
        };
        tokio::spawn(async move { broker.call_as(via, operation).await });
        loop {
            if let ToMac::Call { operation, .. } = mailbox.recv().await.unwrap() {
                return serde_json::to_value(operation).unwrap()["arguments"].clone();
            }
        }
    }

    #[tokio::test]
    async fn a_checklist_write_from_an_unknown_platform_says_so_and_a_v1_link_gets_no_platform() {
        let build = |version| VitalsBuild {
            checklist_edit: true,
            checklist_ask: true,
            mail_queue: true,
            ..vitals(version)
        };
        let unknown = checklist_call(build(VERSION_V2), Platform::Unknown).await;
        assert_eq!(unknown["via"], "unknown");
        let v1 = checklist_call(build(VERSION_V1), Platform::ClaudeAi).await;
        assert!(v1.get("via").is_none());
    }

    #[test]
    fn a_remove_receipt_says_gone_only_when_the_macs_list_no_longer_holds_the_item() {
        let item = Uuid::new_v4().to_string();
        let receipt = |data: Value| {
            compact_checklist_receipt(&data, &ChecklistAction::Remove, &item)["removed"].clone()
        };
        assert_eq!(receipt(json!({"items": []})), true);
        assert_eq!(
            receipt(json!({"items": [{"id": item, "done": false}]})),
            false
        );
        assert_eq!(receipt(json!({"revision": 3})), false);
    }

    /// A live v2 send whose call is in flight, as `handle_mail_send` leaves it.
    fn in_flight_send(
        state: &mut State,
        deadline: Instant,
    ) -> (Uuid, Uuid, oneshot::Receiver<ToolResult>) {
        let call = Uuid::new_v4();
        let key = Uuid::new_v4();
        let pending = PendingMacItem {
            id: key,
            chat: "alpha".into(),
            via: "claude.ai".into(),
            op_kind: "send".into(),
            target: "@onboarding".into(),
            text: "slow mac".into(),
            key,
            thread: Uuid::new_v4().hyphenated().to_string(),
            hop: 0,
            request_reply: false,
            request_id: None,
            urgent: false,
            wake_cold: false,
            in_reply_to: None,
            released: None,
            client: String::new(),
            apps: String::new(),
        };
        let (reply, answer) = oneshot::channel();
        state.calls.insert(
            call,
            InFlight::Direct {
                deadline,
                reply,
                mail: Some(LiveMailMeta {
                    chat: "alpha".into(),
                    key,
                    target: "onboarding".into(),
                    digest: Store::digest("slow mac"),
                    missing_key: false,
                    drift_note: None,
                    replaced: None,
                    replace_already_closed: false,
                    pending_fallback: Some(pending),
                }),
                checklist: None,
            },
        );
        (call, key, answer)
    }

    #[test]
    fn checklists_of_an_ended_link_are_gone_after_ten_minutes() {
        let mut state = State::new(Store::open_memory().unwrap(), false);
        let id = Uuid::new_v4();
        let list = serde_json::from_value(json!({
            "id": id, "title": "x", "workspace": "", "revision": 1, "updatedAt": "", "finishedAt": null,
            "items": [], "audit": []
        }))
        .unwrap();
        state.replace_checklists(vec![list]);
        state.tags.insert(id, "a".into());
        state.drop_connection(1_000);
        state.forget_kept(1_000 + KEPT_LISTS_SECS - 1);
        assert_eq!(state.kept.len(), 1);
        state.forget_kept(1_000 + KEPT_LISTS_SECS);
        assert!(state.kept.is_empty());
        // The tag alone does not count as having the list.
        state.adopt_checklists(HashMap::from([(id, "a".into())]));
        assert_eq!(state.wanted, HashSet::from([id]));
    }

    fn cancel(state: &mut State, call: Uuid) -> Option<Value> {
        let (reply, mut answer) = oneshot::channel();
        state.apply(Event::Cancel(call, reply));
        answer.try_recv().expect("Cancel answers at once")
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_after_a_sweep_took_the_expired_call_returns_the_stored_receipt() {
        let mut state = State::new(Store::open_memory().unwrap(), false);
        let deadline = Instant::now() + CALL_TIMEOUT;
        let (call, key, answer) = in_flight_send(&mut state, deadline);

        // call_as gives up at the deadline and drops its receiver; before its Cancel arrives,
        // the periodic sweep takes the expired call, queues the mail and stores the receipt.
        tokio::time::advance(CALL_TIMEOUT).await;
        drop(answer);
        state.sweep_and_flush(Utc::now().timestamp());
        assert!(state.calls.is_empty());
        assert_eq!(state.store.list_pending().len(), 1);

        let receipt = cancel(&mut state, call).expect("Cancel returns the stored receipt");
        assert_eq!(receipt["state"], "queuedForMac");
        assert_eq!(receipt["id"], key.hyphenated().to_string());
        let IdempotencyLookup::Hit(mut stored) = state.store.lookup_delivery(
            "alpha",
            Platform::ClaudeAi,
            key,
            "onboarding",
            &Store::digest("slow mac"),
            Utc::now().timestamp(),
        ) else {
            panic!("the receipt is stored under the key");
        };
        state.store.show_addresses(&mut stored);
        assert_eq!(stored, receipt);
        // The kept answer is handed out once.
        assert!(cancel(&mut state, call).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_sent_after_the_deadline_is_kept_although_the_send_succeeded() {
        let mut state = State::new(Store::open_memory().unwrap(), false);
        let deadline = Instant::now() + CALL_TIMEOUT;
        let (call, _, mut answer) = in_flight_send(&mut state, deadline);
        // The caller's timer has fired but its receiver is not dropped yet: the send succeeds,
        // and the value would go down with the receiver.
        tokio::time::advance(CALL_TIMEOUT).await;
        state.prune_calls(Instant::now(), Utc::now().timestamp());
        let sent = answer.try_recv().unwrap().unwrap();
        assert_eq!(cancel(&mut state, call), Some(sent));
    }

    #[tokio::test(start_paused = true)]
    async fn a_dropped_link_keeps_the_queued_receipt_for_a_late_cancel() {
        let mut state = State::new(Store::open_memory().unwrap(), false);
        let deadline = Instant::now() + CALL_TIMEOUT;
        let (call, key, answer) = in_flight_send(&mut state, deadline);
        tokio::time::advance(CALL_TIMEOUT).await;
        drop(answer);
        state.drop_connection(Utc::now().timestamp());
        let receipt = cancel(&mut state, call).expect("Cancel returns the queued receipt");
        assert_eq!(receipt["state"], "queuedForMac");
        assert_eq!(receipt["id"], key.hyphenated().to_string());
    }

    #[tokio::test(start_paused = true)]
    async fn a_receipt_given_at_once_but_after_the_deadline_is_kept() {
        // The call waited in the event queue until its deadline; the store work then answers it.
        let mut state = State::new(Store::open_memory().unwrap(), false);
        let call = Uuid::new_v4();
        let key = Uuid::new_v4();
        let deadline = Instant::now();
        let (reply, answer) = oneshot::channel();
        drop(answer);
        state.handle_mail_send(
            call,
            deadline,
            Platform::ClaudeAi,
            &ClientTag::default(),
            "alpha".into(),
            "@onboarding".into(),
            "late in the queue".into(),
            Some(key),
            false,
            false,
            false,
            None,
            reply,
            Utc::now().timestamp(),
        );
        let receipt = cancel(&mut state, call).expect("Cancel returns the stored receipt");
        assert_eq!(receipt["id"], key.hyphenated().to_string());
    }

    #[tokio::test]
    async fn a_hosted_send_whose_key_is_another_messages_id_is_a_conflict_not_parked() {
        let mut state = State::new(Store::open_memory().unwrap(), false);
        let now = Utc::now().timestamp();
        let taken = Uuid::new_v4();
        state
            .store
            .touch_inbox("alpha", Platform::ClaudeAi, now)
            .unwrap();
        // A record that alpha read and that the sweep has not removed yet keeps its id.
        assert!(
            state
                .store
                .insert_message(
                    taken,
                    "alpha",
                    "message",
                    &json!({"text": "read"}),
                    "t",
                    0,
                    now
                )
                .unwrap()
        );
        assert_eq!(state.store.pop_messages("alpha", now, false).len(), 1);
        let (reply, mut answer) = oneshot::channel();
        state.handle_mail_send(
            Uuid::new_v4(),
            Instant::now() + CALL_TIMEOUT,
            Platform::ClaudeAi,
            &ClientTag::default(),
            "alpha".into(),
            "@cloud-beta".into(),
            "reuses an id".into(),
            Some(taken),
            true,
            false,
            false,
            None,
            reply,
            now,
        );
        assert_eq!(answer.try_recv().unwrap().unwrap_err(), KEY_CONFLICT_ERROR);
        assert!(state.store.pop_messages("beta", now, false).is_empty());
        // The refused send opened no request, so no false "request expired" follows.
        let later = now + crate::protocol::REQUEST_TTL_SECS + 5;
        assert!(!state.store.sweep(later).has_notices);
        assert!(state.store.pop_messages("alpha", later, false).is_empty());
    }

    #[tokio::test]
    async fn a_hosted_reply_refused_for_its_key_leaves_the_request_open() {
        let mut state = State::new(Store::open_memory().unwrap(), false);
        let now = Utc::now().timestamp();
        let send = |state: &mut State, chat: &str, to: &str, key: Uuid, ask: bool| {
            let (reply, mut answer) = oneshot::channel();
            state.handle_mail_send(
                Uuid::new_v4(),
                Instant::now() + CALL_TIMEOUT,
                Platform::ClaudeAi,
                &ClientTag::default(),
                chat.into(),
                to.into(),
                "question".into(),
                Some(key),
                ask,
                false,
                false,
                None,
                reply,
                now,
            );
            answer.try_recv().unwrap()
        };
        let answer_with = |state: &mut State, request: &str, key: Uuid| {
            let (reply, mut answer) = oneshot::channel();
            state.handle_mail_reply(
                Uuid::new_v4(),
                Instant::now() + CALL_TIMEOUT,
                Platform::ClaudeAi,
                &ClientTag::default(),
                "replier".into(),
                request.into(),
                "answer".into(),
                Some(key),
                reply,
                now,
            );
            answer.try_recv().unwrap()
        };
        state
            .store
            .touch_inbox("replier", Platform::ClaudeAi, now)
            .unwrap();
        let asked = Uuid::new_v4();
        let receipt = send(&mut state, "asker", "@cloud-replier", asked, true).unwrap();
        let request = receipt["requestID"].as_str().unwrap().to_owned();
        // The replier reads the question and reuses its id as the reply's key.
        state.store.pop_messages("replier", now, false);
        assert_eq!(
            answer_with(&mut state, &request, asked).unwrap_err(),
            KEY_CONFLICT_ERROR
        );
        assert!(state.store.lookup_request(&request).is_some());
        let retried = answer_with(&mut state, &request, Uuid::new_v4()).unwrap();
        assert_eq!(retried["state"], "parked");
        assert_eq!(
            retried["recipient"],
            state.store.hosted_address("asker").as_str()
        );
        assert!(state.store.lookup_request(&request).is_none());
        let inbox = state.store.pop_messages("asker", now, false);
        assert_eq!(inbox.len(), 1);
        assert_eq!(inbox[0]["in_reply_to"], request);
    }

    #[test]
    fn rules_follow_the_callers_platform_and_an_unknown_platform_gets_no_file() {
        let state = State::new(Store::open_memory().unwrap(), false);
        assert_eq!(
            state.read(Read::Rules(Platform::ClaudeAi), 0).unwrap_err(),
            RULES_NOT_MIRRORED
        );
        let file = |platform: &str, text: &str| RulesFile {
            platform: platform.into(),
            text: text.into(),
        };
        state.save_rules(&[
            file("claude.ai", "for Claude"),
            file("gemini-web", "for Gemini"),
            file("unknown", "for nobody"),
        ]);
        let read = |via| state.read(Read::Rules(via), 0);
        let claude = read(Platform::ClaudeAi).unwrap();
        assert_eq!(claude["file"], "CLAUDE.md");
        assert_eq!(claude["text"], "for Claude");
        assert_eq!(claude["macOnline"], false);
        let gemini = read(Platform::GeminiWeb).unwrap();
        assert_eq!(gemini["file"], "gemini-web.md");
        assert_eq!(gemini["text"], "for Gemini");
        assert_eq!(read(Platform::Unknown).unwrap_err(), RULES_UNKNOWN_PLATFORM);
        assert!(state.store.load_mac_rules("unknown").is_none());

        // Empty, oversized or NUL-carrying text leaves the stored file as it is.
        let too_long = "x".repeat(crate::protocol::MAX_TEXT + 1);
        state.save_rules(&[file("claude.ai", &too_long), file("gemini-web", " \n")]);
        state.save_rules(&[file("claude.ai", "a\0b")]);
        assert_eq!(read(Platform::ClaudeAi).unwrap()["text"], "for Claude");
        assert_eq!(read(Platform::GeminiWeb).unwrap()["text"], "for Gemini");
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_after_a_late_mac_answer_returns_that_answer_and_kept_answers_expire() {
        let mut state = State::new(Store::open_memory().unwrap(), false);
        let deadline = Instant::now() + CALL_TIMEOUT;
        let (call, key, answer) = in_flight_send(&mut state, deadline);
        tokio::time::advance(CALL_TIMEOUT).await;
        drop(answer);
        let delivered = json!({"id": key.hyphenated().to_string(), "state": "delivered"});
        state.receive(
            FromMac::Result {
                id: call,
                result: Outcome::Ok {
                    data: delivered.clone(),
                },
                checklist: None,
            },
            Utc::now().timestamp(),
        );
        assert_eq!(cancel(&mut state, call), Some(delivered));

        // An answer nobody asks for is dropped after SETTLED_LIFETIME.
        let deadline = Instant::now() + CALL_TIMEOUT;
        let (call, _, answer) = in_flight_send(&mut state, deadline);
        tokio::time::advance(CALL_TIMEOUT).await;
        drop(answer);
        state.prune_calls(Instant::now(), Utc::now().timestamp());
        assert_eq!(state.settled.len(), 1);
        tokio::time::advance(SETTLED_LIFETIME).await;
        state.prune_calls(Instant::now(), Utc::now().timestamp());
        assert!(state.settled.is_empty());
        assert!(cancel(&mut state, call).is_none());
    }

    #[tokio::test(start_paused = true)]
    async fn calls_have_a_deadline_and_are_never_replayed_on_reconnect() {
        let broker = Broker::start();
        let old = Uuid::new_v4();
        let (output, mut mailbox) = mpsc::channel(16);
        let replaced = broker
            .connect(old, vitals(VERSION_V1), output, Lists::default(), vec![])
            .await
            .unwrap();
        let request = tokio::spawn({
            let broker = broker.clone();
            async move {
                broker
                    .call(Operation::MailRead {
                        chat: "fixture".into(),
                        unlimited: false,
                    })
                    .await
            }
        });
        let Some(ToMac::Call { id, .. }) = mailbox.recv().await else {
            panic!("missing call");
        };
        tokio::time::advance(CALL_TIMEOUT).await;
        assert_eq!(request.await.unwrap().unwrap_err(), TIMEOUT);
        let replacement = Uuid::new_v4();
        let (output, mut new_mailbox) = mpsc::channel(16);
        let _replacement = broker
            .connect(
                replacement,
                vitals(VERSION_V1),
                output,
                Lists::default(),
                vec![],
            )
            .await
            .unwrap();
        assert!(replaced.await.is_err());
        broker
            .receive(
                old,
                FromMac::Result {
                    id,
                    result: Outcome::Ok {
                        data: json!("late"),
                    },
                    checklist: None,
                },
            )
            .await;
        assert!(new_mailbox.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn timed_out_v2_send_returns_queued_for_mac_and_retries_after_drain_timeout() {
        let broker = Broker::start();
        let conn_id = Uuid::new_v4();
        let (output, mut mailbox) = mpsc::channel(16);
        let _replaced = broker
            .connect(
                conn_id,
                vitals(VERSION_V2),
                output,
                Lists::default(),
                vec![],
            )
            .await
            .unwrap();
        // Drain initial hosted_roster frame.
        let _ = mailbox.recv().await;

        let key = Uuid::new_v4();
        let req = tokio::spawn({
            let broker = broker.clone();
            async move {
                broker
                    .call_as(
                        Platform::ClaudeAi,
                        Operation::MailSend {
                            chat: "alpha".into(),
                            to: "@onboarding".into(),
                            text: "slow mac".into(),
                            key: Some(key),
                            via: None,
                            thread: None,
                            hop: None,
                            queued: false,
                            request_reply: false,
                            urgent: false,
                            wake_cold: false,
                            in_reply_to: None,
                            released: None,
                            request_id: None,
                            replaces: None,
                        },
                    )
                    .await
            }
        });
        // Consume hosted_roster + initial live ToMac::Call.
        let mut saw_live = false;
        while let Some(frame) = mailbox.recv().await {
            if let ToMac::Call {
                operation: Operation::MailSend { queued, .. },
                ..
            } = frame
            {
                assert!(!queued);
                saw_live = true;
                break;
            }
        }
        assert!(saw_live);

        // Live call times out -> must return Ok(state == "queuedForMac"), not Err(TIMEOUT).
        tokio::time::advance(CALL_TIMEOUT + Duration::from_millis(10)).await;
        let receipt = req.await.unwrap().expect("timed-out v2 send queues");
        assert_eq!(receipt["state"], "queuedForMac");
        assert_eq!(receipt["id"], key.hyphenated().to_string());

        // First periodic sweep drains queued item with queued=true.
        tokio::time::advance(Duration::from_secs(RETRY_INTERVAL_SECS)).await;
        let first_drain = loop {
            match mailbox.recv().await.unwrap() {
                ToMac::Call {
                    id,
                    operation: Operation::MailSend { queued, .. },
                    ..
                } => {
                    assert!(queued);
                    break id;
                }
                _ => continue,
            }
        };

        // Never answer first_drain and send NO new MCP calls; next sweep after CALL_TIMEOUT must prune and retry.
        tokio::time::advance(Duration::from_secs(RETRY_INTERVAL_SECS)).await;
        let second_drain = loop {
            match mailbox.recv().await.unwrap() {
                ToMac::Call {
                    id,
                    operation: Operation::MailSend { queued, .. },
                    ..
                } => {
                    assert!(queued);
                    break id;
                }
                _ => continue,
            }
        };
        assert_ne!(first_drain, second_drain);
    }

    #[tokio::test(start_paused = true)]
    async fn a_question_to_a_local_inbox_carries_one_request_id_live_and_queued() {
        // Item E (2026-12-05): the queuedForMac receipt names the ID the answer will carry.
        let broker = Broker::start();
        let (output, mut mailbox) = mpsc::channel(16);
        let _replaced = broker
            .connect(
                Uuid::new_v4(),
                vitals(VERSION_V2),
                output,
                Lists::default(),
                vec![],
            )
            .await
            .unwrap();
        let req = tokio::spawn({
            let broker = broker.clone();
            async move {
                broker
                    .call_as(
                        Platform::ClaudeAi,
                        Operation::MailSend {
                            chat: "alpha".into(),
                            to: "@onboarding".into(),
                            text: "a question".into(),
                            key: Some(Uuid::new_v4()),
                            via: None,
                            thread: None,
                            hop: None,
                            queued: false,
                            request_reply: true,
                            urgent: false,
                            wake_cold: false,
                            in_reply_to: None,
                            released: None,
                            // A caller's own value is cleared by tools.rs; the relay chooses.
                            request_id: None,
                            replaces: None,
                        },
                    )
                    .await
            }
        });
        let request_id_of = |frame: ToMac| match frame {
            ToMac::Call {
                operation:
                    Operation::MailSend {
                        queued, request_id, ..
                    },
                ..
            } => Some((queued, request_id)),
            _ => None,
        };
        let live = loop {
            if let Some(found) = request_id_of(mailbox.recv().await.unwrap()) {
                break found;
            }
        };
        let (false, Some(id)) = live else {
            panic!("the live call carries the relay's request ID: {live:?}");
        };
        assert_eq!(id.len(), 32);
        assert!(
            id.bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        );

        tokio::time::advance(CALL_TIMEOUT + Duration::from_millis(10)).await;
        let receipt = req.await.unwrap().expect("a timed-out v2 send queues");
        assert_eq!(receipt["state"], "queuedForMac");
        assert_eq!(receipt["requestID"], id.as_str());

        tokio::time::advance(Duration::from_secs(RETRY_INTERVAL_SECS)).await;
        let queued = loop {
            if let Some(found) = request_id_of(mailbox.recv().await.unwrap()) {
                break found;
            }
        };
        assert_eq!(queued, (true, Some(id)));
    }

    #[test]
    fn an_old_hyphenated_request_id_is_not_sent_to_the_mac() {
        let item = PendingMacItem {
            id: Uuid::new_v4(),
            chat: "alpha".into(),
            via: "claude.ai".into(),
            op_kind: "send".into(),
            target: "@onboarding".into(),
            text: "queued before the change".into(),
            key: Uuid::new_v4(),
            thread: String::new(),
            hop: 0,
            request_reply: true,
            request_id: Some(Uuid::new_v4().hyphenated().to_string()),
            urgent: false,
            wake_cold: false,
            in_reply_to: None,
            released: None,
            client: String::new(),
            apps: String::new(),
        };
        let Operation::MailSend { request_id, .. } = pending_to_operation(&item) else {
            panic!("a send");
        };
        assert_eq!(request_id, None);
    }

    #[test]
    fn a_caller_cannot_choose_the_request_id() {
        let mut op: Operation = serde_json::from_value(json!({
            "name": "mail_send",
            "arguments": {"chat": "alpha", "to": "@onboarding", "text": "x",
                          "request_reply": true, "request_id": "0123456789abcdef0123456789abcdef"}
        }))
        .unwrap();
        op.clear_caller_provenance();
        let Operation::MailSend { request_id, .. } = op else {
            panic!("a send");
        };
        assert_eq!(request_id, None);
    }

    #[tokio::test(start_paused = true)]
    async fn cancellations_retry_when_link_channel_is_full() {
        let broker = Broker::start();
        let conn_id = Uuid::new_v4();
        // Capacity 1 so we can deterministically fill the outgoing link buffer.
        let (output, mut mailbox) = mpsc::channel(1);
        let _replaced = broker
            .connect(
                conn_id,
                vitals(VERSION_V2),
                output.clone(),
                Lists::default(),
                vec![],
            )
            .await
            .unwrap();
        // Drain initial hosted_roster.
        let _ = mailbox.recv().await;

        // Register hosted inbox first while channel has room.
        let _ = broker
            .call_as(
                Platform::ClaudeAi,
                Operation::MailRead {
                    chat: "alpha".into(),
                    unlimited: false,
                },
            )
            .await;
        while mailbox.try_recv().is_ok() {}

        // Deliver a local request at the last allowed hop so replying hits HOP_LIMIT and
        // enqueues cancel_request.
        let req_id = "0123456789abcdef0123456789abcdef".to_owned();
        broker
            .receive(
                conn_id,
                FromMac::OutboundDeliver {
                    key: Uuid::new_v4(),
                    sender: "local-1".into(),
                    to_chat: "alpha".into(),
                    text: "last allowed hop".into(),
                    thread: Uuid::new_v4().hyphenated().to_string(),
                    hop: HOP_LIMIT - 1,
                    request_reply: true,
                    request_id: Some(req_id.clone()),
                    urgent: false,
                    in_reply_to: None,
                    released: None,
                    blob: None,
                },
            )
            .await;
        let _ = mailbox.recv().await; // OutboundAck

        // Fill channel completely before triggering the over-limit reply.
        output.try_send(ToMac::Heartbeat).unwrap();
        let err = broker
            .call_as(
                Platform::ClaudeAi,
                Operation::MailReply {
                    chat: "alpha".into(),
                    reply_id: req_id.clone(),
                    text: "over the limit".into(),
                    key: Some(Uuid::new_v4()),
                    via: None,
                    thread: None,
                    hop: None,
                    queued: false,
                },
            )
            .await
            .unwrap_err();
        assert_eq!(err, HOP_LIMIT_ERROR);

        // Drain the blocker frame; cancel_request was NOT lost and must arrive on next sweep tick.
        assert!(matches!(mailbox.try_recv().unwrap(), ToMac::Heartbeat));
        assert!(mailbox.try_recv().is_err());

        tokio::time::advance(Duration::from_secs(RETRY_INTERVAL_SECS)).await;
        let frame = mailbox.recv().await.unwrap();
        match frame {
            ToMac::CancelRequest {
                request_id, reason, ..
            } => {
                assert_eq!(request_id, req_id);
                assert_eq!(reason, "hop limit");
            }
            other => panic!("expected CancelRequest after retry, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn recipient_gone_pauses_while_offline_and_respects_aliases_and_human() {
        let mut state = State::new(Store::open_memory().unwrap(), false);
        let t0 = 1_796_800_000;
        let (tx, rx) = mpsc::channel(32);
        let (replaced, _cancel) = oneshot::channel();
        let link = Connection {
            id: Uuid::new_v4(),
            version: VERSION_V2,
            text_max: BLOB_MAX,
            checklist_edit: true,
            checklist_ask: true,
            mail_queue: true,
            output: tx,
            _replaced: replaced,
        };
        state
            .store
            .touch_inbox("asker", Platform::GeminiWeb, t0)
            .unwrap();
        state.store.record_request(
            "0123456789abcdef0123456789abcdef",
            "asker",
            false,
            "worker-a",
            true,
            "t-1",
            0,
            "check worker-a",
            t0,
        );
        state.store.record_request(
            "fedcba9876543210fedcba9876543210",
            "asker",
            false,
            "neon-old-1234567890",
            true,
            "t-2",
            0,
            "check renamed",
            t0,
        );
        state.store.record_request(
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "asker",
            false,
            "human",
            true,
            "t-3",
            0,
            "check human",
            t0,
        );
        // Connect with worker-a absent, renamed peer present via aliases, human absent.
        state.store.save_mac_roster(
            &[json!({
                "address": "coord1",
                "name": "neon-old-1234567890",
                "aliases": ["old-alias"],
                "harness": "agy",
                "state": "waiting"
            })],
            "2026-12-20T00:00:00Z",
        );
        state.connection = Some(link);
        state.connected_at = Some(t0);
        state.last_liveness_ts = Some(t0);
        state.check_recipient_liveness(t0, false);

        // 30s connected absence -> not reaped yet (grace is 60s).
        state.check_recipient_liveness(t0 + 30, true);
        assert!(
            state
                .store
                .lookup_request("0123456789abcdef0123456789abcdef")
                .is_some()
        );
        assert_eq!(
            state
                .recipient_absent_secs
                .get("0123456789abcdef0123456789abcdef")
                .copied(),
            Some(30)
        );
        assert!(
            !state
                .recipient_absent_secs
                .contains_key("fedcba9876543210fedcba9876543210")
        );
        assert!(
            !state
                .recipient_absent_secs
                .contains_key("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );

        // Mac disconnects for 10 hours: grace timer MUST stay frozen.
        state.drop_connection(t0 + 31);
        state.check_recipient_liveness(t0 + 36_000, true);
        assert!(
            state
                .store
                .lookup_request("0123456789abcdef0123456789abcdef")
                .is_some()
        );
        assert_eq!(
            state
                .recipient_absent_secs
                .get("0123456789abcdef0123456789abcdef")
                .copied(),
            Some(30)
        );

        // Reconnect 10h later: fresh connect does NOT advance timer or reap during settle window.
        let t_re = t0 + 36_000;
        let (tx2, mut rx2) = mpsc::channel(32);
        let (replaced2, _cancel2) = oneshot::channel();
        state.connection = Some(Connection {
            id: Uuid::new_v4(),
            version: VERSION_V2,
            text_max: BLOB_MAX,
            checklist_edit: true,
            checklist_ask: true,
            mail_queue: true,
            output: tx2,
            _replaced: replaced2,
        });
        state.connected_at = Some(t_re);
        state.last_liveness_ts = Some(t_re);
        state.check_recipient_liveness(t_re, false);
        assert!(
            state
                .store
                .lookup_request("0123456789abcdef0123456789abcdef")
                .is_some()
        );

        // +30s connected (total 60s connected absence, past 15s settle) -> reaps worker-a ONLY!
        state.check_recipient_liveness(t_re + 30, true);
        assert!(
            state
                .store
                .lookup_request("0123456789abcdef0123456789abcdef")
                .is_none()
        );
        assert!(
            state
                .store
                .lookup_request("fedcba9876543210fedcba9876543210")
                .is_some()
        );
        assert!(
            state
                .store
                .lookup_request("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
                .is_some()
        );

        let msgs = state.store.pop_messages("asker", t_re + 31, false);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["kind"], "dead_letter");
        assert_eq!(msgs[0]["dead"], "recipient_gone");
        assert_eq!(msgs[0]["recipient"], "worker-a");
        assert_eq!(msgs[0]["request_id"], "0123456789abcdef0123456789abcdef");
        // No Vitals dead-letter checklist notice for routine recipient_gone.
        assert!(state.store.pending_notices().is_empty());
        // CancelRequest pushed to Mac.
        let mut saw_cancel = false;
        while let Ok(frame) = rx2.try_recv() {
            if let ToMac::CancelRequest { request_id, reason } = frame {
                assert_eq!(request_id, "0123456789abcdef0123456789abcdef");
                assert_eq!(reason, "recipient_gone");
                saw_cancel = true;
            }
        }
        assert!(saw_cancel);
        drop(rx);
    }

    #[tokio::test]
    async fn hosted_chat_calling_again_after_idle_hours_reaches_the_mac() {
        let mut state = State::new(Store::open_memory().unwrap(), false);
        let t0 = 1_796_800_000;
        let (tx, mut rx) = mpsc::channel(8);
        let (replaced, _cancel) = oneshot::channel();
        state.connection = Some(Connection {
            id: Uuid::new_v4(),
            version: VERSION_V2,
            text_max: BLOB_MAX,
            checklist_edit: true,
            checklist_ask: true,
            mail_queue: true,
            output: tx,
            _replaced: replaced,
        });
        state
            .store
            .touch_inbox("idle-chat", Platform::ClaudeAi, t0)
            .unwrap();
        state.push_hosted_roster(t0);
        assert!(matches!(rx.try_recv(), Ok(ToMac::HostedRoster { .. })));

        // Nothing unread, nothing open: before 2026-12-21 the touch and the signature both ignored
        // the new last_call_at, and Vitals kept the row hidden as idle.
        let back = t0 + HOSTED_ACTIVE_WINDOW_SECS + 600;
        assert!(matches!(
            state.handle_wait_start("idle-chat", Platform::ClaudeAi, false, back),
            WaitCheck::Wait(_)
        ));
        let Ok(ToMac::HostedRoster { inboxes, .. }) = rx.try_recv() else {
            panic!("expected a hosted_roster frame after the chat called again");
        };
        assert_eq!(inboxes[0].last_call_at, Store::fmt_ts(back));
        assert_eq!((inboxes[0].unread_count, inboxes[0].open_requests), (0, 0));

        // A new step that no touch pushed (a full queue, here a direct store touch) leaves the
        // old signature, so the next maybe_push sends it.
        let later = back + crate::protocol::HOSTED_RECENCY_STEP_SECS;
        state
            .store
            .touch_inbox("idle-chat", Platform::ClaudeAi, later)
            .unwrap();
        state.maybe_push_hosted_roster(later);
        let Ok(ToMac::HostedRoster { inboxes, .. }) = rx.try_recv() else {
            panic!("expected maybe_push_hosted_roster to send the new recency step");
        };
        assert_eq!(inboxes[0].last_call_at, Store::fmt_ts(later));
        state.maybe_push_hosted_roster(later + 60);
        assert!(rx.try_recv().is_err(), "no push within one step");
    }

    #[test]
    fn mail_roster_default_hides_stale_idle_hosted_inboxes_past_two_hours() {
        let state = State::new(Store::open_memory().unwrap(), false);
        let t0 = 1_796_800_000;
        let now = t0 + HOSTED_ACTIVE_WINDOW_SECS + 120;
        state
            .store
            .touch_inbox("stale-idle", Platform::ClaudeAi, t0)
            .unwrap();
        state
            .store
            .touch_inbox("stale-with-req", Platform::ClaudeAi, t0)
            .unwrap();
        state
            .store
            .touch_inbox("stale-with-unread", Platform::GeminiWeb, t0)
            .unwrap();
        state
            .store
            .touch_inbox("fresh-idle", Platform::GeminiWeb, now - 60)
            .unwrap();
        state.store.record_request(
            "11111111111111111111111111111111",
            "stale-with-req",
            false,
            "local-1",
            true,
            "t-1",
            0,
            "open req",
            t0,
        );
        state
            .store
            .insert_message(
                Uuid::new_v4(),
                "stale-with-unread",
                "message",
                &json!({"text": "unread"}),
                "t-2",
                0,
                t0,
            )
            .unwrap();

        let default_roster = state
            .read(
                Read::Roster {
                    include_stale: false,
                    unlimited: false,
                },
                now,
            )
            .unwrap();
        let default_names: Vec<&str> = default_roster["hosted"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            default_names,
            vec!["fresh-idle", "stale-with-req", "stale-with-unread"]
        );

        let all_roster = state
            .read(
                Read::Roster {
                    include_stale: true,
                    unlimited: false,
                },
                now,
            )
            .unwrap();
        let all_names: Vec<&str> = all_roster["hosted"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            all_names,
            vec![
                "fresh-idle",
                "stale-idle",
                "stale-with-req",
                "stale-with-unread"
            ]
        );
    }
}
