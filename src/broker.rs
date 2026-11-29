use std::{collections::HashMap, time::Duration};

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, timeout_at},
};
use uuid::Uuid;

use crate::protocol::{Checklist, FromMac, Operation, Outcome, Read, ToMac};

const OFFLINE: &str = "the Mac is offline";
const TIMEOUT: &str = "the Mac did not answer before the deadline";
const BUSY: &str = "the relay is busy";
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const CODE_LIFETIME: Duration = Duration::from_secs(120);
const MAX_CALLS: usize = 16;
const MAX_CODES: usize = 32;

type Reply<T> = oneshot::Sender<T>;
type ToolResult = Result<Value, String>;

enum Event {
    Connect {
        link: Connection,
        checklists: Vec<Checklist>,
        roster: Vec<Value>,
    },
    Disconnect(Uuid),
    Receive(Uuid, Box<FromMac>),
    Read(Read, Reply<ToolResult>),
    Call(Uuid, Instant, Operation, Reply<ToolResult>),
    Cancel(Uuid),
    LoginAttempt(Reply<bool>),
    IssueCode(Uuid, Reply<bool>),
    ConsumeCode(Uuid, Reply<bool>),
}

#[derive(Clone)]
pub struct Broker(mpsc::Sender<Event>);

impl Broker {
    pub fn start() -> Self {
        let (sender, mut receiver) = mpsc::channel(32);
        tokio::spawn(async move {
            let mut state = State::default();
            while let Some(event) = receiver.recv().await {
                state.apply(event);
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
        output: mpsc::Sender<ToMac>,
        checklists: Vec<Checklist>,
        roster: Vec<Value>,
    ) -> Option<oneshot::Receiver<()>> {
        let (replaced, cancel) = oneshot::channel();
        let link = Connection {
            id,
            output,
            _replaced: replaced,
        };
        self.0
            .send(Event::Connect {
                link,
                checklists,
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

    pub async fn call(&self, operation: Operation) -> ToolResult {
        let id = Uuid::new_v4();
        // Give the inbox process time to start and return its records after the wait.
        let timeout = match &operation {
            Operation::MailWait { seconds, .. } => {
                CALL_TIMEOUT.max(Duration::from_secs(u64::from(*seconds) + 8))
            }
            _ => CALL_TIMEOUT,
        };
        let deadline = Instant::now() + timeout;
        let result = timeout_at(
            deadline,
            self.ask(|reply| Event::Call(id, deadline, operation, reply)),
        )
        .await;
        match result {
            Ok(Some(result)) => result,
            Ok(None) => Err(OFFLINE.into()),
            Err(_) => {
                // Closed replies and expired calls are also pruned before admitting new calls.
                let _ = self.0.try_send(Event::Cancel(id));
                Err(TIMEOUT.into())
            }
        }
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

#[derive(Default)]
struct State {
    connection: Option<Connection>,
    checklists: Option<Mirror<Vec<Mirror<Checklist>>>>,
    roster: Option<Mirror<Vec<Value>>>,
    calls: HashMap<Uuid, (Instant, Reply<ToolResult>)>,
    codes: HashMap<Uuid, Instant>,
    login_attempts: Vec<Instant>,
}

struct Connection {
    id: Uuid,
    output: mpsc::Sender<ToMac>,
    _replaced: oneshot::Sender<()>,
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
    fn apply(&mut self, event: Event) {
        let now = Instant::now();
        match event {
            Event::Connect {
                link,
                checklists,
                roster,
            } => {
                self.drop_connection();
                self.connection = Some(link);
                self.replace_checklists(checklists);
                self.roster = Some(Mirror::new(roster));
            }
            Event::Disconnect(id) if self.is_current(id) => self.drop_connection(),
            Event::Disconnect(_) => {}
            Event::Receive(id, message) if self.is_current(id) => self.receive(*message),
            Event::Receive(_, _) => {}
            Event::Read(read, reply) => {
                let _ = reply.send(self.read(read));
            }
            Event::Call(id, deadline, operation, reply) => {
                self.calls
                    .retain(|_, (deadline, reply)| *deadline > now && !reply.is_closed());
                if deadline > now && !reply.is_closed() {
                    self.call(id, deadline, operation, reply);
                }
            }
            Event::Cancel(id) => {
                self.calls.remove(&id);
            }
            Event::LoginAttempt(reply) => {
                self.login_attempts
                    .retain(|previous| now - *previous < Duration::from_secs(60));
                let allowed = self.login_attempts.len() < 12;
                if allowed {
                    self.login_attempts.push(now);
                }
                let _ = reply.send(allowed);
            }
            Event::IssueCode(id, reply) => {
                self.codes.retain(|_, expires| *expires > now);
                let allowed = self.codes.len() < MAX_CODES;
                if allowed {
                    self.codes.insert(id, now + CODE_LIFETIME);
                }
                let _ = reply.send(allowed);
            }
            Event::ConsumeCode(id, reply) => {
                let _ = reply.send(self.codes.remove(&id).is_some_and(|expires| expires > now));
            }
        }
    }

    fn is_current(&self, id: Uuid) -> bool {
        self.connection.as_ref().is_some_and(|link| link.id == id)
    }

    fn drop_connection(&mut self) {
        self.connection = None;
        self.checklists = None;
        self.roster = None;
        for (_, (_, reply)) in self.calls.drain() {
            let _ = reply.send(Err(OFFLINE.into()));
        }
    }

    fn call(
        &mut self,
        id: Uuid,
        deadline: Instant,
        operation: Operation,
        reply: Reply<ToolResult>,
    ) {
        let Some(link) = self.connection.as_ref() else {
            let _ = reply.send(Err(OFFLINE.into()));
            return;
        };
        if self.calls.len() >= MAX_CALLS {
            let _ = reply.send(Err(BUSY.into()));
            return;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let deadline_ms = Utc::now().timestamp_millis() + remaining.as_millis() as i64;
        match link.output.try_send(ToMac::Call {
            id,
            deadline_ms,
            operation,
        }) {
            Ok(()) => {
                self.calls.insert(id, (deadline, reply));
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                let _ = reply.send(Err(BUSY.into()));
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.drop_connection();
                let _ = reply.send(Err(OFFLINE.into()));
            }
        }
    }

    fn receive(&mut self, message: FromMac) {
        match message {
            FromMac::Checklists { checklists } => self.replace_checklists(checklists),
            FromMac::Roster { roster } => self.roster = Some(Mirror::new(roster)),
            FromMac::Result {
                id,
                result,
                checklist,
            } => {
                if let Some(checklist) = checklist {
                    self.merge_checklist(checklist);
                }
                if let Some((deadline, reply)) = self.calls.remove(&id)
                    && deadline > Instant::now()
                {
                    let _ = reply.send(match result {
                        Outcome::Ok { data } => Ok(data),
                        Outcome::Error { message } => Err(message),
                    });
                }
            }
            FromMac::Snapshot { .. } => self.drop_connection(),
        }
    }

    fn replace_checklists(&mut self, checklists: Vec<Checklist>) {
        let pushed_at = Utc::now();
        let data = checklists
            .into_iter()
            .map(|data| Mirror { pushed_at, data })
            .collect();
        self.checklists = Some(Mirror { pushed_at, data });
    }

    fn merge_checklist(&mut self, checklist: Checklist) {
        let Some(section) = &mut self.checklists else {
            return;
        };
        let mirrored = Mirror::new(checklist);
        if let Some(previous) = section
            .data
            .iter_mut()
            .find(|list| list.data.id == mirrored.data.id)
        {
            if previous.data.revision > mirrored.data.revision {
                return;
            }
            section.pushed_at = mirrored.pushed_at;
            *previous = mirrored;
        } else {
            section.pushed_at = mirrored.pushed_at;
            section.data.push(mirrored);
        }
    }

    fn read(&self, read: Read) -> ToolResult {
        let missing = || OFFLINE.to_owned();
        if matches!(read, Read::Roster) {
            let mirror = self.roster.as_ref().ok_or_else(missing)?;
            return Ok(mirror.answer(&mirror.data));
        }
        let mirror = self.checklists.as_ref().ok_or_else(missing)?;
        match read {
            Read::Summaries => {
                let mut lists: Vec<_> = mirror.data.iter().map(|list| &list.data).collect();
                lists.sort_by(|a, b| {
                    a.finished_at
                        .is_some()
                        .cmp(&b.finished_at.is_some())
                        .then_with(|| b.updated_at.cmp(&a.updated_at))
                        .then_with(|| a.id.cmp(&b.id))
                });
                let summaries: Vec<_> = lists
                    .into_iter()
                    .map(|list| {
                        json!({
                            "id": list.id, "title": list.title, "workspace": list.workspace,
                            "revision": list.revision, "updatedAt": list.updated_at,
                            "finishedAt": list.finished_at, "itemCount": list.items.len(),
                            "completedCount": list.items.iter().filter(|item| item.done).count(),
                        })
                    })
                    .collect();
                Ok(mirror.answer(summaries))
            }
            Read::Checklist(id) => {
                let list = find(&mirror.data, id)?;
                Ok(list.answer(&list.data))
            }
            Read::Changes { list, revision } => {
                let list = find(&mirror.data, list)?;
                Ok(list.answer(changes(&list.data, revision)?))
            }
            Read::Roster => unreachable!(),
        }
    }
}

fn find(lists: &[Mirror<Checklist>], id: Uuid) -> Result<&Mirror<Checklist>, String> {
    lists
        .iter()
        .find(|list| list.data.id == id)
        .ok_or_else(|| "The checklist could not be found.".into())
}

fn changes(list: &Checklist, cursor: u64) -> ToolResult {
    if cursor > list.revision {
        return Err("The revision must be between zero and the current checklist revision.".into());
    }
    let pruned = list.audit.first().map_or(cursor < list.revision, |first| {
        cursor < first.revision.saturating_sub(1)
    });
    let events: Vec<_> = list
        .audit
        .iter()
        .filter(|event| event.revision > cursor && event.actor.human)
        .collect();
    Ok(json!({ "revision": list.revision, "historyPruned": pruned, "events": events }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn calls_have_a_deadline_and_are_never_replayed_on_reconnect() {
        let broker = Broker::start();
        let old = Uuid::new_v4();
        let (output, mut mailbox) = mpsc::channel(16);
        let replaced = broker.connect(old, output, vec![], vec![]).await.unwrap();
        let request = tokio::spawn({
            let broker = broker.clone();
            async move {
                broker
                    .call(Operation::MailRead {
                        chat: "fixture".into(),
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
            .connect(replacement, output, vec![], vec![])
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
}
