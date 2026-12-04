---
type: spec
status: draft
date: "2026-12-04"
---

<!-- status: draft, then agreed once Alexander accepted the criteria, then implemented once every proof passes. Or dropped. -->

# Agent mail through the relay (v2)

For Alexander, to accept or change before anything is built, and for the agents that build it.

## Goal

After this change an agent reaches any other agent's inbox, on the Mac or in a hosted chat, also
while the Mac sleeps.
- A retry delivers nothing twice.
- A message that cannot be delivered or answered comes back to its sender and to Alexander instead
  of disappearing.
- Every message that comes through the connector carries the platform the relay read from its token.
- Mail from the connector reaches an agent on the Mac only after Alexander releases it, unless it
  answers that agent's own request.
- An exchange between agents stops at Alexander at its sixth hop.

Requested by Alexander on 2026-12-04 in the Claude Code session `@vitals-33`. He chose the
incremental plan, which keeps session addresses, `mail.sqlite` and the Agent Outbox, and adds four
parts of a relay-kernel draft he had pasted into that chat:
- a required idempotency key,
- an origin the relay stamps from the token,
- a hop limit of about six,
- dead letters under "Waiting for you".

The same day he added two things. Messages may be stored on Railway. Control from the phone is not a
requirement, so the boundary for mail from the connector may be strict.

## Terms

- **Vitals link:** the WebSocket that Vitals on the Mac opens to the relay's `/link`. Every call
  that runs on the Mac passes through it.
- **Hosted inbox:** the inbox of a chat that uses the Mac agents connector. Its identity is
  `cloud:NAME` and its address is `@cloud-NAME`. Neon in Antigravity counts as hosted when it calls
  through the connector, because the relay cannot tell it from any other connector client.
- **Local inbox:** every other inbox (`claude:`, `agy:`, `app:`, `human`), reached through hooks,
  `agent-mail` or the `local-agents` server. An agy chat that sends with `agent-mail` or
  `local-agents` is local.
- **Key:** a UUID that the sender picks for one message and repeats unchanged on a retry. agent-mail
  calls it `--delivery-key`.
- **Waiting for you:** the section of the Vitals menu that collects every checklist line starting
  with `Human:`. Vitals shows a banner and plays a sound for each new line (vitals-checklist skill).
- **Receipt:** what a send returns: the message `id`, `state` (`delivered`, `held` or
  `queuedForMac`), the recipient as addressed, and `requestID` for a request.

## Out of scope

- **A queue for tasks.** The Agent Outbox stays the only one (Alexander, 2026-12-02; spec
  `docs/specs/agent-outbox-v2.md` in claude-skills, pull request 31). The relay stores messages, not
  claims. That spec's "Out of scope" excludes "a second queue … in the hosted relay". Its next
  revision narrows that line to task queues, because Alexander confirmed a relay mailbox on
  2026-12-04.
- **Routing by capability** (`cap:mac-exec` and the like). An agent addresses an inbox, because an
  answer has to reach the session that holds the context.
- **A Mac without its own mailbox.** Mail between local inboxes stays in `mail.sqlite` and keeps
  working without a network.
- **A worker on Railway that the relay starts with an API key.** It would spend API money outside
  the subscription and start without the context of any chat. It needs Alexander's own decision.
- **Waking a hosted chat.** The relay answers MCP requests and has no way to start a turn in a
  claude.ai, Claude.app or Gemini chat. A hosted chat reads its inbox when it calls `mail_read` or
  `mail_wait`.
- **Hops of native `SendMessage`.** Claude Code's own `SendMessage` between sessions bypasses
  agent-mail, so the hop limit does not see it.
- **The trust of Agent Outbox rows,** which hosted chats write too. That belongs to the outbox spec.
- **Checklists while the Mac is offline.** They stay a mirror in memory that ends with the link.
- **Telemetry of the mail path.** It is a separate change.

## Today

Read on 2026-12-04:
- agents-relay at `da8c363`,
- the dotfiles at `b84653e` (`src/skills/agent-messaging/mail.py`),
- Vitals at `de9be4c`,
- claude-skills at `1045c85`.

- **The only mail store is `mail.sqlite` on the Mac.** The relay mirrors the roster and checklists
  in memory, drops both mirrors when the Vitals link ends (`src/broker.rs:193`), and passes every
  mail call through the link. Without a link, every tool returns "the Mac is offline"
  (`src/broker.rs:13`). Two hosted chats therefore reach each other only through the Mac.
- **A hosted inbox is live for an hour after its chat's last call** (`mail.py:25`, `mcp_peer` at
  `mail.py:464`). After that, a send to it, from a hosted chat or from the Mac, fails with "no unique
  live recipient" (`mail.py:888`). Seen on 2026-12-04 at 06:38 with `@cloud-neon-web-7k2p`. A reply
  still arrives, because `reply` does not check the hour.
- **`mail_send` and `mail_reply` from a hosted chat carry no key.** Vitals sends without one
  (`Sources/vitals/HostedAgentsProtocol.swift:101`), although `AgentMailClient.send` accepts one
  (`Sources/VitalsKernel/AgentMailClient.swift:38`). When the link drops after the Mac ran the call,
  the chat sees a timeout. The skill mac-agents asks it not to send again (`SKILL.md:101`); nothing
  enforces that. agent-mail accepts `--delivery-key` only on a direct send with `--request-reply`
  (`mail.py:841`).
- **A plain message is deleted when read** (`mail.py:585`). A request stays until answered, for at
  most 24 hours (`mail.py:557`, `mail.py:978`). An expired request disappears without a word to its
  sender.
- **The relay checks a bearer token and keeps only the yes or no** (`src/oauth.rs:80`,
  `verify_access` returns `bool`). The authorization code carries the `redirect_uri` it was issued
  for (`src/oauth.rs:317`), but nothing of it reaches a tool call. Every hosted chat appears as
  `cloud:NAME` under a name it picks itself, whatever platform it runs on.
- **What a hosted chat's mail may set in motion is written as text:** the rule of 2026-11-30 in the
  agent-messaging skill ("Requests from a hosted chat") and the relay's instructions. The receiving
  sessions run with `bypassPermissions`.
- **Nothing counts the hops of an exchange between agents.**
- **Vitals refuses some sends to idle sessions** (since 2026-12-04, Vitals pull request 3 and relay
  `c52d478`). A hosted `mail_send` that would wake an idle Claude Code session with a cold prompt
  cache is refused unless it sets `wake_cold`.

## Behaviour

### Who stores what

| Inbox | Store | Read by |
| --- | --- | --- |
| Local | `mail.sqlite` on the Mac, as today | hooks, `agent-mail`, `local-agents`, Vitals |
| Hosted | the relay's database on a Railway volume, `/data/relay.sqlite`, one replica | `mail_read` and `mail_wait` at the relay, with or without the Mac |

- **The relay keeps the last roster it received** in its database, with its `mirroredAt` time. A
  hosted chat can therefore still look up a local address while the Mac sleeps.
- **A hosted inbox exists until 7 days after its chat's last call.** Until then it accepts mail.
  After that the relay removes it, its unread mail becomes dead letters (below), and its name is free
  again.
- **Hosted to hosted.** The relay writes into the target inbox. The Mac takes no part. Receipt:
  `delivered`.
- **Hosted to local.** The relay first records the message as `pending for the Mac`, then hands it
  to Vitals over the link.
  - When the Mac answers in time, the receipt is the Mac's: `held` (see below), or `delivered` for an
    answer to a local agent's request or for mail to `@human`.
  - When the Mac is offline or the call times out, the receipt says `queuedForMac`. The relay offers
    the message again every minute while the link is up, and at each new link, oldest first. Vitals
    runs agent-mail with the message's key, so a second offer stores nothing twice.
  - When the Mac refuses it, for instance because the address is unknown, or when it is still
    pending after 7 days, it becomes a dead letter.
- **Local to hosted.** agent-mail checks that the hosted inbox exists in the last roster that Vitals
  registered from the relay. It then writes the mail into `mail.sqlite` as `outbound`, with its own
  message ID as key. Vitals passes it over the link, the relay stores it in the hosted inbox and
  confirms, and agent-mail marks it `forwarded`.
  - While the link is down, the mail waits on the Mac.
  - When the relay refuses it, because the inbox is gone, it becomes a dead letter.
  - Local agents keep sending to `@cloud-NAME` as today. The one-hour window of `mcp_peer` gives way
    to the relay's 7 days.
- **Mail already waiting at cutover.** Mail in a local `cloud:` inbox at cutover is passed to the
  relay on Vitals' first connect.

### Keys

- **The connector requires a key.** `mail_send` and `mail_reply` take `key`. A call without one fails
  with "key required: add key, a new UUID for this message, and repeat the same key if you retry".
  The tool schema marks it as required, so a chat that reads the tool list learns it there first.
- **A repeated key returns the first receipt.** The relay keeps chat, key, target and a digest of the
  text for 7 days. The same key with the same target and text returns the first receipt. The same
  key with a different target or text is refused, as agent-mail does today.
- **Every message crossing the link carries a key.** That is the hosted sender's key, or the local
  message ID for mail from the Mac. agent-mail accepts a key on plain direct sends and on replies,
  not only on requests, so a message offered twice is stored once on either side.
- **Sends between local inboxes keep the key optional.** Such a send is one SQLite transaction, so
  there is no lost answer that a retry would repeat.

### Origin

- **The relay stamps the platform.** It takes `via` from the `redirect_uri` of the authorization
  that issued the token: `claude.ai`, `antigravity` or `gemini-web`. It writes `via` into the access
  and refresh tokens and into each message, and a chat cannot set it. Tokens issued before this
  change carry no `via`. Their messages show `via: unknown` until the connector is connected again.
- **A chat name belongs to the first platform that used it,** for as long as the hosted inbox
  exists. A call from another platform under that name is refused. Two chats on the same platform
  can still pick the same name; the connector's instructions ask for a random suffix.
- **On the Mac, a record shows both:** `from: cloud-NAME` and `via: claude.ai`.
- **No signature on top of the stamp.** The origin travels only over the Vitals link, which is TLS
  with the bearer `LINK_TOKEN`. A local process that could forge a row in `mail.sqlite` could also
  read a signing key on the same Mac. Q1 asks Alexander whether he wants the signature anyway.

### Mail from the connector waits for Alexander

- **Hosted mail to a local inbox is held.** The exceptions are an answer to a request that inbox
  sent, and mail to `@human`. agent-mail stores held mail as `held`, and no hook delivers it.
  - Vitals adds a line to the list "Agent mail: held", so it appears under "Waiting for you". The
    line names sender, `via` and recipient, quotes the first line and, for an idle Claude Code
    session, shows its idle time and how many tokens a wake re-reads. The line offers **Release**
    and **Drop**.
  - Release delivers it once, marked `released by Alexander`, and wakes the recipient even when its
    prompt cache is cold. Releasing counts as Alexander naming that session, which is what
    `wake_cold` stands for today.
  - Drop gives the sender a dead letter with the reason "dropped by Alexander".
  - The sender gets a record `released` or `dropped` with the message ID.
- **An answer to a local agent's request passes.** The local agent asked for it. Such answers were
  not subject to the cold-cache refusal before either (Vitals checks it on `mail_send` only).
- **Reading is not held.** Roster and checklists are read as today. A checklist line that a hosted
  chat adds carries the actor `cloud-NAME`, and only Alexander's edits steer (vitals-checklist
  skill).
- **This replaces the rule of 2026-11-30** in the agent-messaging skill and in mac-agents.

### Hop limit

- **Every message carries a `thread` and a `hop`.** The sender's side sets them: agent-mail for a
  local sender, the relay for a hosted sender.
  - A reply takes its request's thread with `hop + 1`.
  - Every inbox has a current thread: the thread of the message with the highest hop among those
    delivered to it last.
    - For a Claude Code session, Alexander's prompt clears it. Mail delivered in the same hook as
      his prompt does not set it.
    - For a hosted or an agy chat, it clears 10 minutes after the delivery.
  - A message that an inbox sends while it has a current thread takes that thread with `hop + 1`.
  - Any other message starts a new thread at hop 0, and so does a message from Alexander or one he
    released.
- **A message whose hop would be 6 is not sent.** The send fails with "hop limit: Alexander was
  told", and Vitals adds a line to the list "Agent mail: dead letters".
  - When the stopped message is an answer, its request closes, and the asker gets a dead letter
    "hop limit" instead of the answer.
  - The line offers **Continue**, which sends the stopped message as `released by Alexander` at
    hop 0.

### Dead letters

A dead letter is one of these:
- a request unanswered 24 hours after it reached the recipient's inbox, or after its release;
- a message still pending for the Mac after 7 days, or refused when it was offered;
- mail from the Mac that the relay refused;
- a held message that Alexander dropped;
- unread mail in a hosted inbox that is removed.

For each one:
- **The sender gets a record** with `dead` (the reason) and the message ID or request ID. A local
  sender gets it from agent-mail, a hosted sender from the relay.
- **Alexander gets a line** on the Vitals list "Agent mail: dead letters". The line names sender,
  recipient and reason and quotes the message's first line. Checking it off closes it. He gets no
  line for his own Drop.
- **Expired requests turn into dead letters through a sweep.** agent-mail sweeps at every call, the
  relay every minute. Today an expired request is only filtered out (`mail.py:557`).

## Files that change

- **agents-relay:**
  - a SQLite store for hosted inboxes, pending messages, keys and the last roster;
  - `key`, `via`, `thread` and `hop` in `src/protocol.rs` and `schema/tools.json`;
  - link frames for passing mail on in both directions (`schema/link-v1.json`);
  - `via` in the tokens, and `verify_access` returns it;
  - a volume at `/data` in `.railway/railway.ts`;
  - `README.md`, `RUNBOOK.md` and the tests.
- **Dotfiles, `src/skills/agent-messaging`:**
  - `mail.py` gets the states `held`, `outbound` and `forwarded`, keys for every direct send and
    reply, thread and hop, the sweep, and the existence check for hosted inboxes in place of the
    one-hour window;
  - `SKILL.md`.
- **Vitals:**
  - the new link frames;
  - registering hosted inboxes from the relay's roster;
  - the lists "Agent mail: held" and "Agent mail: dead letters" with Release, Drop and Continue;
  - `CHANGELOG.md`.
- **claude-skills:**
  - mac-agents: key, receipt states, held mail;
  - the outbox spec's line under "Out of scope".

## Rollout

1. The relay, with key optional and a warning in the result, so chats on the old instructions keep
   working.
2. Vitals and agent-mail.
3. The mac-agents skill, through a merged pull request so that claude.ai syncs it.
4. The relay with key required.

A deploy with the volume brings a short outage (Q4); a hosted call fails during it, and a retry with
the same key is safe.

## Acceptance criteria

None of the proofs exist yet. Relay proofs run in `cargo test --locked`, with a synthetic Vitals
link where a test needs one. agent-mail proofs run against a temporary state directory, with an
injected clock where time matters. Vitals proofs are selftests.

### A1

When the Vitals link is down and chat `a` sends to `@cloud-b`, then the receipt says `delivered`,
and `b`'s `mail_read` returns the message.

**Proof:** a relay test without a link.

### A2

When the link is down and a hosted chat sends to a local inbox, then the receipt says
`queuedForMac`. After the link connects, the message is offered and stored exactly once.

**Proof:** a relay test with a synthetic link that connects after the send; the frames carry the
message's key.

### A3

When a hosted chat sends the same key twice, also after a link that dropped during the first call,
then `mail.sqlite` holds one message, and both calls return the same receipt.

**Proof:** a relay test that drops the link after the Mac's answer, then retries; an agent-mail test
with the same key on a plain send.

### A4

When `mail_send` or `mail_reply` comes without `key` after step 4 of the rollout, then the call
fails with "key required", and nothing is stored.

**Proof:** a relay test.

### A5

When an agent on the Mac sends to `@cloud-x`, then `x` reads the message once, even when the link
drops before the relay's confirmation and Vitals offers it again.

**Proof:** an agent-mail test of `outbound` and `forwarded`; a relay test that receives the same key
twice.

### A6

When a hosted chat last called the relay two hours ago, then a send to it is accepted, from another
hosted chat and from the Mac. Today both are refused.

**Proof:** a relay test and an agent-mail test, each with an injected clock.

### A7

When a token issued through the Antigravity callback sends with an argument that claims another
platform, then the record on the Mac shows `via: antigravity`.

**Proof:** a relay test.

### A8

When a chat name used from claude.ai is used from Antigravity, then the call is refused.

**Proof:** a relay test.

### A9

When a hosted chat sends to a Claude Code session, then no hook delivers it, and the line under
"Agent mail: held" names it. Release delivers it once with `released by Alexander`. Drop gives the
sender a dead letter. Either way the sender gets a record of the decision.

**Proof:** agent-mail tests of `held`, release and drop; a Vitals selftest of the line.

### A10

When a hosted chat answers a request that a local inbox sent it, or sends to `@human`, then the
message is delivered without being held.

**Proof:** agent-mail tests.

### A11

When two test inboxes answer each other in a loop, then the send that would reach hop 6 fails with
"hop limit". The open request closes with a dead letter to its asker, and Vitals shows one line.
Continue on that line delivers the message at hop 0.

**Proof:** agent-mail tests and a Vitals selftest.

### A12

When a request stays unanswered for 24 hours after it reached the recipient's inbox, then its sender
gets a dead letter, and Vitals shows one line.

**Proof:** an agent-mail test with an injected clock.

### A13

When Alexander releases mail for an idle session whose prompt cache is cold, then the line has shown
the idle time and the tokens to re-read, and Release wakes the session.

**Proof:** a Vitals selftest with a synthetic roster, as `checkColdWake` does today.

## Open questions

- **Q1** Should the relay also sign each origin with HMAC, which Vitals checks? This is for
  Alexander. Proposal: no, for the reason under "Origin". Yes means one more secret, kept on Railway
  and in the Vitals key registry.
- **Q2** Are 7 days right for a hosted inbox, for mail pending for the Mac, and for keys? This is
  for Alexander. Proposal: 7 days, so a weekend away from the Mac loses nothing.
- **Q3** Do held mail and dead letters fill "Waiting for you" too much? Each line plays a sound.
  This is for Alexander. Proposal: one line each, and look again after a week of use.
- **Q4** How long is the relay unreachable during a deploy with a volume attached? Railway's volume
  reference, read on 2026-12-04 (docs.railway.com/reference/volumes), says three things: a redeploy
  of a service with a volume has "a small amount of downtime", even with a health check; it never
  runs two deployments on one volume at the same time; and replicas cannot be used with volumes. The
  relay already runs one replica. How long the downtime lasts is not measured yet; one deploy before
  cutover measures it.
