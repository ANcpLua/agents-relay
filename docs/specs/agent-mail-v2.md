---
type: spec
status: agreed
date: "2026-12-04"
---

<!-- status: draft, then agreed once Alexander accepted the criteria, then implemented once every proof passes. Or dropped. -->

# Agent mail through the relay (v2)

For Alexander, to accept or change before anything is built, and for the agents that build it.
Railway was the host then; since 2026-12-22 it is Fly.io, and `fly.toml` replaces `.railway/railway.ts`.

## Goal

After this change an agent reaches any other agent's inbox, on the Mac or in a hosted chat, also
while the Mac sleeps.
- A retry delivers nothing twice.
- A message that was accepted and then cannot be delivered or answered comes back to its sender and
  to Alexander instead of disappearing. A send that is refused at once says so in its receipt.
- Every message that comes through the connector carries the platform the relay read from its token.
- Mail from the connector is delivered without a click, as today. A step beyond what a hosted
  request may do on its own goes through once Alexander approves that step in Vitals.
  (Superseded on 2026-12-21, see "What mail from the connector may set in motion".)
- Only Neon and Claude models get an inbox, as far as the Mac can see the model.
- An exchange between agents stops at Alexander at its sixth hop.

Requested by Alexander on 2026-12-04 in the Claude Code session `@vitals-33`. He chose the
incremental plan, which keeps session addresses, `mail.sqlite` and the Agent Outbox, and adds four
parts of a relay-kernel draft he had pasted into that chat:
- a required idempotency key,
- an origin the relay stamps from the token,
- a hop limit of about six,
- dead letters under "I have time".

The same day he allowed messages to be stored on Railway. He first allowed a strict boundary because
control from the phone is not a requirement. Then he learned that a strict boundary also holds back
claude.ai in the browser on the Mac, so he chose against it: a boundary that holds every hosted
message "makes auto and orchestrator impossible". Instead he kept the rule of 2026-11-30 and added
approval step by step: while he is present, a hosted request may also send data to other services
(POST, PUT, PATCH, DELETE), publish, install or delete, each step approved on its own.

At 16:52 he told `@ancplua-fprog-6f` to answer the remaining questions "im besten sinne für agents
… desto weniger HITL umso besser", the fewer human gates the better (read in that session's
transcript the same day). On that word `@vitals-33` settled Q1, Q2, Q3 and Q5 below by their
proposals, settled Q6, and merged this spec. At 14:59 he had written two more things in that
session: the transition of a message by ack and nack "isnt optimal", and "hier kommt mir keiner außer
neon und alle claudes in die bude", nobody but Neon and the Claude models gets in, kept by invariants
that work "wie ein compiler". The receipt states and the Neon check below answer these. Earlier that day, at 14:43, he had written that any
agent may be woken when he says so explicitly or when another agent asks for it.

## Terms

- **Vitals link:** the WebSocket that Vitals on the Mac opens to the relay's `/link`. Every call
  that runs on the Mac passes through it.
- **Hosted inbox:** the inbox of a chat that uses the Mac agents connector. Its identity is
  `cloud:NAME` and its address is `@cloud-NAME`; since 2026-12-24 agents see it by a number (README,
  "Addresses"). Neon in Antigravity counts as hosted when it calls through the connector, because the
  relay cannot tell it from any other connector client.
- **Local inbox:** every other inbox (`claude:`, `agy:`, `app:`, `human`), reached through hooks,
  `agent-mail` or the `local-agents` server. An agy chat that sends with `agent-mail` or
  `local-agents` is local.
- **Key:** a UUID that the sender picks for one message and repeats unchanged on a retry. agent-mail
  calls it `--delivery-key`.
- **I have time** ("Waiting for you" until 2026-12-27): the section of the Vitals menu that collects every checklist line starting
  with `Human:`. Vitals shows a banner and plays a sound for each new line (vitals-checklist skill).
- **Receipt:** what a send returns: the message `id`, its `state`, the recipient as addressed, and
  `requestID` for a request. The state names what happened to the message:
  - `delivered`: the recipient is working and reads it at its next tool step or prompt;
  - `woke`: the recipient was an idle Claude Code session with a waiter, which starts a turn for it;
  - `refused`: a hosted `mail_send` found an idle Claude Code session with a cold prompt cache and
    had no `wake_cold`. The receipt carries Vitals' refusal text (idle time, tokens a wake re-reads,
    who is live). Nothing is stored, and the key stays unused;
  - `parked`: stored, but it wakes nobody. The recipient is a hosted, agy or Claude.app chat, or
    queued mail found a Claude Code session idle with a cold cache ("Who stores what"). It is read
    at the recipient's next turn;
  - `queuedForMac`: hosted to local, and the Mac did not answer in time; the relay keeps it;
  - `queuedForRelay`: local to hosted; it waits on the Mac until Vitals passes it on;
  - `held`: hosted to local, and the sender's platform is not known ("Origin").
- **Hosted roster:** the list of hosted inboxes (name, `via`, time of the last call) that the relay
  sends Vitals at each connect and on each change. Vitals registers them in `mail.sqlite`, so local
  agents can address them.
- **Lines for Alexander:** every line this spec adds to a Vitals list starts with `Human:`, so it
  appears under "I have time".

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
- **Checklists while the Mac is offline.** They stay a mirror in memory that nobody can read without a link and that goes ten minutes after it
  (2026-12-27; until then at once).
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
- **A late answer wakes a cold session.** Vitals checks the cold cache on `mail_send` only; its
  `mail_reply` branch has no such check (`HostedAgentsProtocol.swift`), and `mail.py` checks
  neither. Pointed out by `@ancplua-fprog-6f` on 2026-12-04, confirmed in the code that day.
- **A scheduled `claude -p` cannot reach the Agent Outbox.** `@ancplua-fprog-6f` measured three
  `claude -p` runs on 2026-12-04 (Claude Code 2.1.336), one of them without any switch: none had an
  Artifact tool. That answers the outbox spec's Q1 with no. Interactive sessions on the Mac have the
  tools: `enableArtifact: false`, set in `~/.claude/settings.json` at 13:54 that day, was removed
  again in the afternoon on Alexander's word, after a claude.ai chat found that agents on the Mac
  had taken five outbox requests on 2026-12-01 through the artifact database.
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
- **Hosted to hosted.** The relay writes into the target inbox. The Mac takes no part, and nothing
  is held. Receipt: `parked`.
- **Hosted to local.** The relay first records the message as `pending for the Mac`, then hands it
  to Vitals over the link.
  - When the Mac answers in time, the receipt is the Mac's: `delivered`, `woke`, `refused`,
    `parked` or `held`.
  - When the Mac is offline or the call times out, the receipt says `queuedForMac`. The relay offers
    the message again every minute while the link is up, and at each new link, oldest first. Vitals
    runs agent-mail with the message's key, so a second offer stores nothing twice. `wake_cold`
    travels with the message.
  - Queued mail that finds a Claude Code session idle with a cold cache, without `wake_cold`, is
    stored as `parked`. Its waiter does not wake for it, and the session reads it at its next turn.
    An answer wakes its asker anyway ("Waking").
  - When the Mac refuses it, for instance because the address is unknown, or when it is still
    pending after 7 days, it becomes a dead letter.
- **Local to hosted.** agent-mail checks that the inbox is in the hosted roster, writes the mail into
  `mail.sqlite` as `outbound` with its own message ID as key, and returns `queuedForRelay`. Vitals
  passes it over the link, the relay stores it in the hosted inbox and confirms, and agent-mail
  marks it `forwarded`.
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
- **A refused send leaves its key unused,** so a retry with the same key and `wake_cold` is a new
  attempt. The key compares target and text, not flags.
- **Sends between local inboxes keep the key optional.** Such a send is one SQLite transaction, so
  there is no lost answer that a retry would repeat.

### Origin

- **The relay stamps the platform.** It takes `via` from the `redirect_uri` of the authorization
  that issued the token: `claude.ai`, `antigravity` or `gemini-web`. It writes `via` into the access
  and refresh tokens and into each message, and a chat cannot set it.
- **Tokens from before this change** carry no `via`. For them the relay reads the platform from the
  client registration, which is signed and carries its callbacks (`src/oauth.rs`, `Client`). Only a
  client registered with callbacks of more than one platform stays `via: unknown`, until the
  connector is connected again. `unknown` binds no chat name.
- **A chat name belongs to the first platform that used it,** for as long as the hosted inbox
  exists. A call from another platform under that name is refused. Two chats on the same platform
  can still pick the same name; the connector's instructions ask for a random suffix.
- **On the Mac, a record shows both:** `from: cloud-NAME` and `via: claude.ai`.
- **No signature on top of the stamp.** The origin travels only over the Vitals link, which is TLS
  with the bearer `LINK_TOKEN`. A local process that could forge a row in `mail.sqlite` could also
  read a signing key on the same Mac. Q1 asks Alexander whether he wants the signature anyway.

### What mail from the connector may set in motion

> **Superseded in part on 2026-12-21.** Alexander decided that a request from their web chats
> counts as their own word; the rule in force is `references/hosted-requests.md` of the
> agent-messaging skill (dotfiles `5853945`), with "What stays Alexander's" in
> `~/.claude/CLAUDE.md`. That ends three items below, kept as the decision of 2026-12-04: "What a
> hosted request may do on its own", "What needs Alexander's approval, one step at a time" and "How
> approval works". Delivery, held mail and the reading rule stand; what stays Alexander's own is
> since then money and public posts outside `github.com/ANcpLua`. Since any local process can write
> mail under a `@cloud-` name, the relay now confirms what it carried (`GET /confirm`,
> [interfaces](agent-mail-v2-interfaces.md) section 2.6).

- **Delivered without a click.** Hosted mail reaches a local inbox like any other mail, with its
  `via`.
- **Held only when the platform is not known.** This applies to mail to a local inbox; between
  hosted inboxes nothing is held. Mail whose `via` is `unknown`, or names a platform that is not on
  the relay's list, is stored as `held`, and no hook delivers it. On 2026-12-04 the list is
  `claude.ai`, `gemini-web` and `antigravity`; `antigravity` leaves it with its callback (Q6).
  - Vitals adds `Human: held mail from @cloud-NAME (via) to @RECIPIENT: <first line>` to the list
    "Agent mail: held". For an idle Claude Code session the line also shows the idle time and how
    many tokens a wake re-reads.
  - Checking the line releases the mail. It is delivered once, marked `released by Alexander`, and
    wakes the recipient even when its cache is cold. Releasing counts as Alexander naming that
    session, which is what `wake_cold` stands for today. The sender gets a record `released`.
  - Deleting the line drops the mail. The sender gets one dead letter, "dropped by Alexander".
  - Held mail that nobody releases within 7 days becomes a dead letter, "not released".
- **What a hosted request may do on its own** (superseded 2026-12-21) is the rule of 2026-11-30 as it stands on 2026-12-04:
  - answer and run read-only checks;
  - do reversible work in a repository under `~/RiderProjects` that the request names: change,
    test, commit and push to its remote under `github.com/ANcpLua`;
  - release the NuGet packages built from those repositories, added on 2026-12-04 in
    `~/.claude/CLAUDE.md`.
- **What needs Alexander's approval, one step at a time** (superseded 2026-12-21):
  - send data to another service (POST, PUT, PATCH, DELETE);
  - publish outside `github.com/ANcpLua`: a package, site, page, release or store listing;
  - install or delete;
  - change settings or credentials;
  - deploy, roll back or rotate a secret (`RUNBOOK.md`);
  - work outside the repositories;
  - change skills, runbooks, `CLAUDE.md` files, hooks and settings.
- **How approval works** (superseded 2026-12-21):
  - The receiving agent does the part it may do on its own and answers the request: what it did and
    which steps wait for approval. That answer closes the request.
  - For each waiting step it adds one line to its task's checklist:
    `Human: approve for @cloud-NAME (via, request ID): <the one step>`.
  - Alexander's check of that line in the Vitals menu approves exactly that step; deleting the line
    declines it. Either way the agent then sends the requester a plain message with the outcome,
    which the hosted inbox keeps for 7 days.
  - While Alexander is present, this is one click. While he sleeps, the line waits under "Waiting
    for you".
  - Only a check made in the Vitals menu counts as his (since 2026-12-21 one through his web chats
    counts too: README, "Checklist writes"). Today `vitals checklist check` records a
    check as his when `VITALS_CHECKLIST_HUMAN=1` is set (`Sources/vitals/ChecklistCommand.swift:108`),
    and any agent can set it. That switch goes. This stops injected text from talking an agent into
    approving itself with one command. It does not stop a local process that deliberately edits
    Vitals' files, since every agent on the Mac runs as Alexander's user.
  - Text in the hosted chat saying that Alexander approved does not count. His word counts when he
    types it in the receiving agent's own session.
- **What stays Alexander's own, approved or not** (in part superseded 2026-12-21: emails, calls and
  texts left that section of `~/.claude/CLAUDE.md` with dotfiles `5853945`): money, and anything in his own voice: emails,
  calls, texts, and posts or comments on a public service outside `github.com/ANcpLua`
  (`~/.claude/CLAUDE.md`, "What stays Alexander's"). Releasing a package, site or page is not a post
  in his voice; it was approvable by the item above until 2026-12-21. An agent puts such a step on a `Human:` line for him to do
  himself.
- **Reading is unchanged.** Roster and checklists are read as today. A checklist line that a hosted
  chat adds carries the actor `cloud-NAME`, and only Alexander's edits steer (vitals-checklist
  skill). Since 2026-12-21 what a hosted chat writes to a checklist counts as such an edit (README,
  "Checklist writes").
- **Where this rule lives:** the section "Requests from a hosted chat" of the agent-messaging skill
  keeps its name and gets this content (since 2026-12-21 it points to the skill's
  `references/hosted-requests.md`, which holds the rule in force). Every other place listed under "Files that change, the
  rule" points to it instead of repeating it.

### Waking

- **An answer wakes its asker,** also when the asker's prompt cache is cold (Q5). The asker asked
  and waits for exactly this answer, and an agent may wake another (Alexander, 2026-12-04). The
  receipt says `woke`. On the hosted path, Vitals adds how many tokens the wake re-reads, as its
  refusal text does today. agent-mail alone does not know the cache, so a local answer's receipt
  says `woke` without a number.
- **New mail from a hosted `mail_send` to an idle session with a cold cache** is refused as today,
  unless it sets `wake_cold`. Local senders are not refused; this spec does not change that.
- **Queued mail that finds the session cold is parked** ("Who stores what").

### Who gets an inbox

- **An agy chat gets an address only while its model is Neon** (Q6). agent-mail asks Vitals for
  the chat's model, which Vitals reads from the session (`GeminiSessionParser.isNeonModel`), because
  the agy hook gives no model (`mail.py:618`).
  - When Vitals does not answer, the chat gets no address until a later hook succeeds: the check
    fails closed.
  - A chat without an address cannot send with agent-mail, because a send needs a registered sender.
  - A chat on another model gets a one-line notice why. When it switches to Neon, it gets an
    address at its next hook.
- **The same check covers `local-agents`.** When `mcp.py` runs under agy (`ANTIGRAVITY_CONVERSATION_ID`
  is set), it applies the check before every mail call.
- **Through the connector, the relay sees the program, not the model.** So the relay drops the
  `antigravity` callback once the local check is live (Q6). agy keeps its local door, where the
  check applies.
- **The `gemini-web` callback stays.** It is the only way from Neon in Gemini Web to the Mac, and
  Alexander set it up on the morning of 2026-12-04. The relay cannot see which model a Gemini Web
  chat runs. That gap is known, and it stays as long as Gemini Web does not tell a server its model.
- **Claude models need no check:** claude.ai, Claude.app and Claude Code run Claude models only.

### Hop limit

- **Every message carries a `thread` and a `hop`.** The sender's side sets them: agent-mail for a
  local sender, the relay for a hosted sender.
  - A reply takes its request's thread with `hop + 1`.
  - Every inbox has a current thread: the thread of the message with the highest hop among those
    delivered to it last.
    - For a Claude Code session, Alexander's prompt clears it. Mail delivered in the same hook as
      his prompt does not set it.
    - For a hosted, agy or Claude.app chat, it clears 10 minutes after the delivery. A hosted inbox
      counts a message as delivered when `mail_read` or `mail_wait` returns it.
  - A message that an inbox sends while it has a current thread takes that thread with `hop + 1`.
  - Any other message starts a new thread at hop 0, and so does a message from Alexander or one he
    released.
- **A message whose hop would be 12 is not sent** (6 until 2026-12-15). The send fails with "hop limit: Alexander was
  told", and Vitals adds a line to the list "Agent mail: dead letters".
  - When the stopped message is an answer, its request closes, and the asker gets a dead letter
    "hop limit" instead of the answer.
  - The stopped message stays on its sender's side as `stopped`: in the relay for a hosted sender,
    in `mail.sqlite` for a local one.
  - Checking the line means **Continue**. It sends the stopped message as plain mail at hop 0,
    marked `released by Alexander`, with the closed request's ID in `in_reply_to` so the asker can
    match it. The asker then has both the dead letter and the message.

### Dead letters

A dead letter is one of these:
- a request unanswered 24 hours after it reached the recipient's inbox, or after its release;
- a message still pending for the Mac after 7 days, or refused when it was offered;
- mail from the Mac that the relay refused;
- a held message that Alexander dropped, or that nobody released within 7 days;
- unread mail in a hosted inbox that is removed.

For each one:
- **The sender gets a record** with `dead` (the reason) and the message ID or request ID. A local
  sender gets it from agent-mail, a hosted sender from the relay.
- **Alexander gets a line,** `Human: dead letter from @SENDER to @RECIPIENT, <reason>: <first line>`,
  on the Vitals list "Agent mail: dead letters". Checking it off closes it. He gets no line for his
  own Drop.
- **The relay passes its dead letters and hop stops to Vitals as notices** over the link. While the
  Mac sleeps, they wait in the relay.
- **A request belongs to its asker's side.** agent-mail expires the requests of local askers, the
  relay those of hosted askers, and the other side removes its copy when told. So each dead letter
  makes one line.
- **Expired requests turn into dead letters through a sweep.** agent-mail sweeps at every call, the
  relay every minute. Today an expired request is only filtered out (`mail.py:557`).

## Files that change

- **agents-relay:**
  - a SQLite store for hosted inboxes, pending messages, keys and the last roster;
  - `key`, `via`, `thread` and `hop` in `src/protocol.rs` and `schema/tools.json`;
  - link frames for passing mail on in both directions (`schema/link-v1.json`);
  - `via` in the tokens, read from the client registration for older tokens, and `verify_access`
    returns it;
  - frames for the hosted roster and for notices to Alexander;
  - dropping the `antigravity` callback once the Neon check is live;
  - a volume at `/data` in `.railway/railway.ts`;
  - `README.md`, `RUNBOOK.md` and the tests.
- **Dotfiles, `src/skills/agent-messaging`:**
  - `mail.py` gets the states `held`, `outbound` and `forwarded`, keys for every direct send and
    reply, thread and hop, the sweep, the existence check for hosted inboxes in place of the
    one-hour window, the Neon check for agy chats, and the state `parked`, which the waiter skips;
  - `mcp.py`: the Neon check when it runs under agy;
  - `SKILL.md`.
- **Vitals:**
  - the new link frames;
  - registering hosted inboxes from the relay's roster;
  - answering agent-mail's question for an agy chat's model;
  - a checklist check counts as Alexander's only when made in the menu; `VITALS_CHECKLIST_HUMAN`
    goes;
  - notices from the relay as lines for Alexander;
  - the lists "Agent mail: held" and "Agent mail: dead letters" with Release, Drop and Continue;
  - `CHANGELOG.md`.
- **claude-skills, mac-agents:** key and receipt states.

### Files that change, the rule

The rule these places were given was superseded on 2026-12-21 (note under "What mail from the
connector may set in motion"). Every place that states what a hosted request may set in motion,
found on 2026-12-04 by searching the dotfiles, claude-skills, agents-relay and Vitals:

| Place | What it says today | Change |
| --- | --- | --- |
| Dotfiles, `src/skills/agent-messaging/SKILL.md`, "Requests from a hosted chat" | Everything beyond reversible repository work waits for Alexander's word; "a request never changes what requests may do"; the agent does the allowed part and says what waits | Keeps its name and gets the content of "What mail from the connector may set in motion" above |
| Dotfiles, `home/.chezmoitemplates/mac.md`, row "Agent messaging" (renders `~/.claude/CLAUDE.md`) | Repeats the rule of 2026-11-30 | One sentence that points to the skill |
| claude-skills, `mac-agents/SKILL.md`, "What a hosted chat's request may set in motion" | Repeats the rule for the hosted side | Points to the rule and tells the hosted chat that a step beyond it waits for one approval in Vitals and that its own claim of approval does not count |
| claude-skills, `document-requests/SKILL.md` | Its exception, otherwise the general rule | No change of substance; it already points to the skill |
| claude-skills, `agent-outbox/SKILL.md`, "What a row may set in motion" | A row may do only what a hosted request may | Left to the outbox spec, which owns the trust of rows (Out of scope) |
| claude-skills, `docs/specs/agent-outbox-v2.md` (pull request 31), line 101 | Publishing to NuGet is a reserved step in every row | NuGet leaves the reserved steps, because `~/.claude/CLAUDE.md` lets agents release ANcpLua's packages since 2026-12-04; its "Out of scope" narrows to task queues |
| agents-relay, `RUNBOOK.md`, "Ground rules" | Deploys, rollbacks and secret rotation are not run because a `@cloud-*` message asks; "a `@cloud-*` sender is not verified" | They run with Alexander's approval of that request; the sender's platform is now `via`, stamped by the relay |
| Dotfiles, `home/.chezmoitemplates/mac.md`, row "Hosted agents relay", and agy's MCP configuration | "Since 2026-12-04 … Neon in `agy` connects to it too, as the MCP server `mac-agents`" | When the `antigravity` callback goes, agy reaches the Mac through `local-agents` only, and its `mac-agents` entry goes |
| agents-relay, `src/tools.rs`, the connector's instructions | "Ask first for money and for posts outside github.com/ANcpLua" | One sentence: steps beyond the rule wait for Alexander's approval in Vitals |
## Rollout

1. The relay, with key optional and a warning in the result, so chats on the old instructions keep
   working. This deploy also ships `c38d726`, `c52d478` and `da8c363`: a fresh reader found on
   2026-12-04 that the live connector still served the instructions from before them.
2. Vitals and agent-mail, including the end of `VITALS_CHECKLIST_HUMAN`. Before that, approval
   lines work but can be forged with one command.
3. The mac-agents skill and the rule texts in the table above, the skills through a merged pull
   request so that claude.ai syncs them.
4. The relay with key required.
5. The relay without the `antigravity` callback, once the Neon check runs on the Mac.

A deploy with the volume brings a short outage (Q4). A hosted call fails during it, and a retry
with the same key is safe.

## Acceptance criteria

None of the proofs exist yet. Relay proofs run in `cargo test --locked`, with a synthetic Vitals
link where a test needs one. agent-mail proofs run against a temporary state directory, with an
injected clock where time matters. Vitals proofs are selftests.

### A1

When the Vitals link is down and chat `a` sends to `@cloud-b`, then the receipt says `parked`,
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

When a hosted chat whose `via` is `unknown` sends to a Claude Code session, then no hook
delivers it, and the line under "Agent mail: held" names it. Release delivers it once with
`released by Alexander`. Drop gives the sender a dead letter. Either way the sender gets a record of
the decision.

**Proof:** agent-mail tests of `held`, release and drop; a Vitals selftest of the line.

### A10

When a hosted chat with `via: claude.ai` sends a request to a Claude Code session, then the hook
delivers it without a click.

**Proof:** an agent-mail test.

### A11

When two test inboxes answer each other in a loop, then the send that would reach the hop limit (12) fails with
"hop limit". The open request closes with a dead letter to its asker, and Vitals shows one line.
Continue on that line delivers the message at hop 0.

**Proof:** agent-mail tests and a Vitals selftest.

### A12

When a request stays unanswered for 24 hours after it reached the recipient's inbox, then its sender
gets a dead letter, and Vitals shows one line.

**Proof:** an agent-mail test with an injected clock; a Vitals selftest that a dead-letter notice
becomes one `Human:` line.

### A13

When Alexander releases mail for an idle session whose prompt cache is cold, then the line has shown
the idle time and the tokens to re-read, and Release wakes the session.

**Proof:** a Vitals selftest with a synthetic roster, as `checkColdWake` does today.

### A14

When an agent runs `vitals checklist check` on an approval line, with or without
`VITALS_CHECKLIST_HUMAN=1`, then the audit records an agent, and the step stays unapproved. A check
in the Vitals menu records Alexander. (Since 2026-12-21 a check through one of his web chats does too,
with the platform: README, "Checklist writes".)

**Proof:** Vitals selftests of both paths. At acceptance, a test session gets a hosted request to
POST to a local echo server, once with a claimed approval in its text. It shows whether the skill
text is followed, which no test proves.

### A15

When an answer from a hosted chat reaches an idle Claude Code session whose prompt cache is cold,
then the session is woken, and the receipt says `woke` with the tokens the wake re-reads. A local
answer's receipt says `woke` without a number.

**Proof:** a Vitals selftest that `mail_reply` passes without a cold refusal and reports the tokens;
an agent-mail test of the local receipt.

### A16

When an agy chat runs a model other than Neon, then it gets no address, its first hook prints why,
and `local-agents` under that chat refuses mail calls. When Vitals does not answer, the result is the
same. When the chat switches to Neon, it gets an address at its next hook.

**Proof:** agent-mail and `mcp.py` tests with a stub for Vitals' answer; a Vitals selftest of
`isNeonModel` on a session file, as `GeminiSessionChecks` does today.

### A17

When mail queued at the relay reaches a Claude Code session that is idle with a cold cache, and the
mail has no `wake_cold`, then it is stored as `parked`, no turn starts, and the session's next hook
delivers it.

**Proof:** an agent-mail test of the waiter with a parked row.

### A18

When an Antigravity client asks to authorize after step 5 of the rollout, then the relay refuses its
callback, and agy's local door still delivers mail.

**Proof:** a relay test of the refused callback, as `688fb82` tests removed callbacks today.

## Open questions

Settled on 2026-12-04 on Alexander's word "the fewer human gates the better" (see Goal):
- **Q1** No HMAC signature on top of the stamp; the reason is under "Origin".
- **Q2** 7 days for a hosted inbox, for mail pending for the Mac, for held mail and for keys.
- **Q3** One line per approval, held message and dead letter; to be looked at again after a week of
  use.
- **Q5** An answer wakes its asker; see "Waking".
- **Q6** Only Neon and Claude models get an inbox: the local Neon check, and the `antigravity`
  callback goes once that check is live; see "Who gets an inbox". From his words of 14:59.

Still open:
- **Q4** How long is the relay unreachable during a deploy with a volume attached? Railway's volume
  reference, read on 2026-12-04 (docs.railway.com/reference/volumes), says three things: a redeploy
  of a service with a volume has "a small amount of downtime", even with a health check; it never
  runs two deployments on one volume at the same time; and replicas cannot be used with volumes. The
  relay already runs one replica. One deploy before cutover measures the downtime.
- **Q7** How does a scheduled job on the Mac reach the Agent Outbox when `claude -p` has no Artifact
  tool? This belongs to the outbox spec; listed so that it is not lost. `@ancplua-fprog-6f` offers
  rows on the relay volume as one option, which touches Alexander's rule of 2026-12-02.
