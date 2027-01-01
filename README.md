# Agents Relay

Agents Relay gives Alexander’s remote MCP chats the same eight Vitals checklist and
agent-mail tools as the Mac’s `local-agents` server (whose `checklist_update` only adds, checks
and unchecks), a ninth, `mac_rules`, that returns
Alexander's working agreement (see [The Mac's rules](#the-macs-rules)), a tenth,
`mail_blob`, that reads a long message (see [Long messages](#long-messages)), an eleventh,
`mail_cancel`, that withdraws an open request the chat sent before its recipient's next turn, and a
twelfth, `mail_queue`, that lists which mail waits (see [The mail queue](#the-mail-queue);
`schema/tools.json`, twelve tools as of 2026-12-26). A remote chat uses a stable
short name and appears under a number (see [Addresses](#addresses)). Mail between agents is untrusted peer data. A request
from Alexander's web chats counts as their own word since 2026-12-21, and the relay can confirm
that a message came from one (see [Confirming hosted mail](#confirming-hosted-mail)). On
checklists, Alexander's steering is the events whose actor Vitals marks as human (`actor.human`):
their clicks in Vitals and, with `actor.via`, what their web chats write (see
[Checklist writes](#checklist-writes)).

For incidents, see [RUNBOOK.md](RUNBOOK.md): what an agent on the Mac does without waking
Alexander, and what waits for them.

## Runtime

- `/mcp` serves authenticated Streamable HTTP. The relay holds three mirrors that Vitals
  pushes. The checklists live in memory: the checklist tools return `data` and a `mirroredAt`
  timestamp while the link is live and `the Mac is offline` after a disconnect. The roster
  and the Mac's rules live in `/data/relay.sqlite`: `mail_roster` and `mac_rules` answer from
  it with `macOnline` and `mirroredAt`, also while the Mac is offline and after a restart
  (read in the code on 2026-12-08).
- On `SIGINT`, which Fly sends before it stops or replaces the machine, and on `SIGTERM`, the
  relay closes the Mac link with code 1001 and refuses new links, so Vitals reconnects to the
  new process within seconds instead of staying on the old one until it is killed.
- `/link` accepts one active Vitals WebSocket with `Authorization: Bearer <LINK_TOKEN>`.
  The Mac opens the connection and sends a snapshot, whole within five seconds, before the
  relay handles tools. Since 2026-12-27 the snapshot names each checklist by ID and tag and
  holds none: the relay keeps those it still has under that tag from a link that ended
  less than ten minutes ago, and asks
  for the others (`checklists_wanted`). From then on only a changed list travels
  (`checklist_changes`). Until all are here, reading checklists says that the Mac is still
  sending them, so a part is never taken for the whole. The frame contract is [schema/link-v2.json](schema/link-v2.json), which the relay
  speaks since agent mail v2 (`VERSION_V2` in `src/protocol.rs`); it coexists with
  [schema/link-v1.json](schema/link-v1.json) through the snapshot's `version` (1 or 2).
- Checklist updates and mailbox operations run on the Mac. Without a link these
  calls fail. Regular calls have a 30-second deadline. A mail wait allows at least
  eight seconds beyond the requested wait for transport and process overhead. If a link
  drops during a call or the call times out, check the checklist or inbox before
  retrying because work already started on the Mac can still complete.
- `/health` reports process readiness (`200`, `text/plain`, `no-store`) and returns the
  deployed build name (`deployment/build`, compiled in as `RELAY_BUILD`, or `unknown` for
  local builds), including while the Mac is offline. Use one machine. The process holds
  the mirror and in-flight requests in memory. Checklist contents and the peer roster are
  available to any connected client Alexander has authorized.

## Waiting for a reply

Keep a stable `chat` name such as `fable`. Find the recipient in `mail_roster`
and call `mail_send` with `request_reply: true`. Call `mail_wait` until a record's
`in_reply_to` matches the send receipt's `requestID`. Each wait accepts 1 to 25
seconds and defaults to 25. It returns the same records as `mail_read`. A woken
agent can take several minutes, so repeat the wait after an empty batch or
unrelated mail.

## What one answer holds

An answer goes into the context of the chat that asked, so it has a limit since 2026-12-27:
20 rows (`ANSWER_ROWS`) and 30,000 bytes of JSON (`ANSWER_BYTES` in `src/protocol.rs`), whichever
comes first. The first row always fits. Until then `mail_read` returned a whole inbox and marked
all of it read, up to 16,000 bytes for each mail.

| Tool | What stays | How to get on |
| --- | --- | --- |
| `mail_read`, `mail_wait` | the oldest unread messages; the rest stays unread | call again; a last record of kind `more` has the count in `unread` |
| `checklist_show` without `list` | the lists changed last | `more.left` counts the rest |
| `checklist_show` with `list` | all open items, then the newest done ones; with `include_audit` half the bytes for the newest activity | `more` counts what is missing |
| `checklist_changes` | the oldest changes after `revision` | call again with the `revision` of the answer, as always |
| `mail_roster` | bytes only: local agents, then the hosted chats that called last | `more.left` |

`unlimited: true` lifts the limit on `mail_read`, `mail_wait`, `checklist_show` and `mail_roster`. It is
meant for an orchestrator that needs everything at once. `mail_queue` names 20 mails at most (Vitals
cuts it), and `mail_blob` has its own slices of 32,000 bytes.

## Long messages

Since 2026-12-11 a mail text may hold up to 262,144 UTF-8 bytes (`BLOB_MAX` in
`src/protocol.rs`); before, the relay refused anything over 16,000 (`MAX_TEXT`). A mail body
stays within 16,000 bytes. A longer text is a blob, stored once under its SHA-256, and the mail
carries a short body: the first non-empty line, cut to 1,000 characters, and a line that ends in
`agent-mail blob <sha256>`. agent-mail on the Mac writes that short body (`spill()` in the
dotfiles' `mail.py`); `protocol::spill` writes the same bytes for mail between hosted chats, and
`tests/spill_cases.json` holds cases generated from `mail.py` that both must reproduce.

- **Reading:** `mail_blob {chat, sha256, offset?}` returns the text in slices of up to 32,000
  bytes with `nextOffset`, from the relay's table `blobs`, also while the Mac is offline. `chat`
  must name an inbox that exists on the relay and that the caller's platform may use, as
  `mail_read` finds it; a made-up name or another platform's inbox gets an error, and the call
  counts as a use of the inbox (its time and signed-in client are recorded). Within that, the
  hash is the key: any such chat that knows a hash reads the text, and a chat learns the hash
  from the mail that names it. The descriptions of `mail_read` and `mail_blob` and the
  connector's instructions tell a hosted chat that `agent-mail blob <sha256>` means `mail_blob`.
- **Mac to hosted chat:** agent-mail stores the blob, and Vitals passes it in `outbound_deliver`
  as `blob {sha256, text}` next to the short body. The relay checks it (lowercase hash equal to
  the SHA-256 of the text, no NUL, at most `BLOB_MAX`) and stores it with the mail in one
  transaction; a bad one gets `outbound_ack` `rejected` with `invalid_blob`. A short body that
  arrives without its blob and names a text the relay does not hold gets `rejected` with
  `missing_blob`, so its sender gets it back as a dead letter instead of the hosted chat getting a
  pointer it cannot follow; a forwarded short body whose text the relay holds passes.
- **Hosted chat to the Mac:** `mail_send` and `mail_reply` take up to `BLOB_MAX`. The relay keeps
  the text as a blob, so the sender can read it back, and passes the full text to Vitals, which
  hands it to agent-mail; agent-mail stores it and mails the short body. Between two hosted chats
  the relay makes the short body itself.
- **Kept:** as long as hosted inbox mail, 7 days (`PENDING_TTL_SECS`) after the last mail that
  named it, and longer while an unread mail in a live inbox names it.

Each side announces what it takes, and an older peer that announces nothing keeps the
16,000-byte limit. "Older" means a relay from before this change, a Vitals from before it, and
agent-mail at dotfiles 008855e or earlier (read in the code of the three repositories and run
against 008855e's `mail.py` on 2026-12-11):

| Older peer | What happens |
| --- | --- |
| Vitals without `blob_max` in its snapshot | The relay refuses a longer hosted send to the Mac at once and returns mail it queued while the Mac was away to its sender as a dead letter (`too long for the Mac's Vitals…`). Vitals' sync names no `blob_max`, so agent-mail refuses a long message to a hosted inbox, and it lists a long message queued earlier only for `--blobs`, which this Vitals never asks for: the message waits. |
| Relay without `blob_max` in `hosted_roster` | Vitals sends no long message to it and names no `blob_max` to agent-mail, which then refuses a long message to a hosted inbox. One queued earlier waits in agent-mail. Hosted text over 16,000 bytes is refused by that relay itself. |
| agent-mail at 008855e or earlier | It refuses a hosted sender's long text with `state: refused`; the relay returns that receipt to a live call and turns it into a dead letter for queued mail, both with its own reason (`too long for the Mac's agent-mail…`), not the file path agent-mail advises. A long message a newer agent-mail queued for a hosted inbox waits in state `outbound_blob`, which this one does not list, so it never goes out as its short body alone. Vitals' `--blobs` call fails and it falls back to the plain list, one extra process per drain. |

Deploy order for these changes: the dotfiles (agent-mail), then the relay, then Vitals; in this
one each newly deployed side finds the others ready, and Vitals, deployed last, switches long
mail on in both directions at its first connect. In every mixed state and after a rollback of
any one side, a long message is refused at the sender, returned as a dead letter, or waits on the
Mac; none reaches a hosted chat as its short body without the relay holding the text. The review
of 2026-12-11 found the one path that did, a rollback of the dotfiles to 008855e, which listed a
queued long message as a plain row: it is closed twice, by the `outbound_blob` state and by the
relay's `missing_blob` check. What waits is not lost but can wait until its hosted inbox expires
(7 days without a call), which then returns it to its sender as `inbox expired`.

## Addresses

A chat signs its calls with the name it picked (`chat`, such as `opus-relay-7k2p`), and that name is
the key of its inbox, in the relay, on the link and in agent-mail. Since 2026-12-24 agents see it by
a number instead, as they do local sessions:

- `@cloud-07` is a chat Alexander talks to: it called the relay by itself before any order reached it.
- `@cloudOrchestrator-07` is one whose inbox an order opened, a mail with a line `Report to: @…`
  (`Bericht an: @…`). `mail_roster` shows who gave its last order as `worksFor`; of
  `Report to: @cloud-01 || @cloudOrchestrator-02` that is the last one. An answer and a quoted line
  (`> Report to: …`) give no order. No hosted chat is a worker.
- The number is the chat: `@cloud-07` still reaches it when it shows as `@cloudOrchestrator-07`. It
  stays with the inbox, which goes 7 days after the chat's last call, and is not given out again. A
  number nobody has is an error and opens no inbox.
- `@cloud-<chat>` reaches the same inbox, as before.
- `chat` takes the chat name only. A call with `chat: "cloud-07"` or `"07"` is refused, since it would
  open a second inbox beside the caller's own.

The table `names` holds number, role and orderer, and `inboxes.n` the number of the inbox. The stored mail, requests, receipts and notices, the
link's `sender` and a checklist's `actor.name` keep `cloud-<chat>`, which doesn't change with the role;
`Store::show_addresses` puts the number in when a chat reads its mail or a receipt, and the link's
`hosted_roster` names both, `name` and `address`.

## Confirming hosted mail

Any process on the Mac can write mail under a `@cloud-` name (`agent-mail --cloud NAME send
--via claude.ai`), so the name and `via` in `mail.sqlite` don't show that a hosted chat sent it.
Since 2026-12-21 the relay keeps a row for each message it takes from a signed-in chat for the
Mac, in the table `carried`, and answers for it:

```sh
curl -sS https://agents.otel.cc/confirm/<chat>/<id>/<sha256>
```

`chat` is the chat's name and not its number, `id` the message's key and `sha256` the hash of its full text,
for a long message the full text and not the short body. The answers are in
[the interface contract](docs/specs/agent-mail-v2-interfaces.md), section 2.6. The endpoint needs
no sign-in: a caller must already know the UUID and the hash, and the answer holds no text. The
other half of the check is agent-mail on the Mac: since 2026-12-21 (dotfiles `85d4981`) it asks for
each hosted message it shows an agent and puts the answer into the record's `relay` field.

- **Written** by the handlers of an authenticated `mail_send` and `mail_reply`, before the message
  goes out live or is queued. If the row can't be written, the call fails and nothing goes out. A
  message stopped at the hop limit gets its row when it stops, under the id it will carry if
  Alexander continues it; if that row can't be written, the message can still be continued and
  stays unconfirmed. No frame on the Mac link creates a row.
- **Not written** for mail between two hosted chats and for a broadcast sent while the Mac is
  offline, because neither reaches the Mac. A broadcast stopped at the hop limit gets its row like any
  stopped message.
- **Kept** for 15 days (`CARRIED_TTL_SECS`): up to 7 queued, up to 7 held on the Mac, and one to
  spare. The row of a stopped message waits as long as the message does, and its 15 days start when
  Alexander continues it. The rows of an app taken off the allow-lists go at the next start, and
  `agents-relay drop-pending <platform>` deletes a platform's rows with its queued mail.

What a confirmation does not show:

- **Which program used the sign-in.** Claude Code on the Mac loads this connector with the same
  `claude.ai` sign-in as a hosted chat, so mail a local session sends through it would confirm too.
  Since 2026-12-21 the `relay` guard of `interoception` (dotfiles `bfe51c5`) stops local Claude Code
  sessions from calling the connector's `mail_send`, `mail_reply` and `checklist_update`. A local
  process that uses a web chat's sign-in another way, such as by driving the browser, still confirms.
- **That Alexander made the sign-in.** As of 2026-12-21 processes of Alexander's user can read the
  owner passphrase, so mail from a sign-in one of them made would confirm too; such a sign-in shows
  as a client of its own in `agents-relay sign-ins`.
- **That the message was delivered, still stands or is new.** The row says that the chat sent this
  text to this address. It stays when the Mac refused the message or the chat withdrew it, and a
  message inserted again for the same recipient confirms while the row is kept; `at` shows its age.
  A broadcast names everyone, so it confirms in every inbox.
- **That the Mac is intact.** Processes there run as Alexander's user, so one of them can alter
  agent-mail or the names in `mail.sqlite` by which it resolves `to` and `asker`.

## Checklist writes

A web chat writes to a Vitals checklist with `checklist_update`: `add`, `check`, `uncheck`,
`assign_human`, `assign_agents` and, since 2026-12-21, `edit`, which replaces the item's wording with
`text` (adding or dropping the `Human:` at its start moves the item to Alexander or back to the
agents), and `remove`. Since the same day such a write counts on the Mac as Alexander's own, on
`Human:` lines too. It can, because the web chat asks Alexander before a write:
Gemini Web did before an `edit` on 2026-12-22, and Alexander saw the question in claude.ai and Gemini also
with all tools allowed (2026-12-20). Gemini promises it only while the action stands on **Always ask**, and
on **Allow** for what it takes for sensitive (support.google.com/gemini/answer/18766567, read 2026-12-22).
Without the question, only the tool's own text keeps a chat from ticking a `Human:` line by itself.
`schema/tools.json`
marks the tool as writing and destructive; a change that makes that question go away takes away what
the rule rests on.

- **Platform:** the relay stamps `via` on the call from the signed token, as for mail, and drops what
  a caller sends under that name. Vitals records a write from `claude.ai` or `gemini-web` as
  `{name: cloud-<chat>, human: true, via}` and any other as `human: false` without `via`. An event
  with `human: true` and no `via` is Alexander's click in Vitals.
- **Chat name:** a name belongs to the platform that first used it, until 7 days after its last call.
  Since 2026-12-21 that holds for a checklist write as for mail: a write under another platform's name
  is refused. A write that the Mac made takes the name and opens the chat's inbox, so the chat then
  shows in `mail_roster`; when it opens a new one beside another active inbox of the platform, the
  receipt has a `note` that names it.
- **Receipt:** `edit` answers like `check`. `remove` answers `{id, revision, itemID, removed}`, and
  `finishedAt` or a `note` where the others do, with `removed: true` when the list the Mac sent back no longer holds the item. When the link ends before
  the Mac answered, the error says that the change may have been made: read the list before a retry.
- **`ask`** (since 2026-12-27) says what an item wants of Alexander: `short`, `why`, `minutes`, `colour`
  and `blocks`, the items that wait for it. A field left out stays, an empty text or list goes. Vitals
  decides whether red holds. `checklist_show` hands these fields on as Vitals sends them, and the
  overview names a list's `short`.
- **Older Vitals:** one that doesn't know `edit`, `remove` or `ask` can't decode them and drops the link.
  The relay passes them on only to a Vitals whose snapshot says `checklist_edit: true` or
  `checklist_ask: true`, and otherwise answers that the Mac's Vitals is too old.
- **The two lists Vitals keeps for agent mail:** Vitals decides there by the kind of line. A web chat
  may check or remove a dead letter, which only closes a notice. Held mail and mail stopped at the hop
  limit wait for Alexander's click in Vitals.

What a web chat's write doesn't show:

- **That a chat with that question made it.** A Claude Code cloud session shares the `claude.ai`
  sign-in, runs in auto mode without the question, and an orchestrator on the Mac can wake it. The
  relay can't tell it from a claude.ai chat (`clientInfo` is optional and self-reported), so its
  writes count too. A session that started its turn treats them as its own work.
- **That nothing on the Mac made it.** A process that uses a web chat's sign-in or drives the browser
  writes as that chat. Processes there run as Alexander's user and could also edit the checklist
  files directly.
- **That the chat understood Alexander.** The list's history says which chat did what.

## The Mac's rules

`mac_rules` gives a hosted chat Alexander's working agreement without waking an agent on the
Mac (since 2026-12-08). Vitals reads two installed files and nothing else, `~/.claude/CLAUDE.md`
and `~/.config/hosted-rules/gemini-web.md`, and pushes them at connect and when one changes; the
second is the dotfiles' rendering of the rules for a browser chat, sent since Vitals `2d8de40`
(2026-12-16, `Sources/vitals/HostedRules.swift`), and agy's `~/.gemini/GEMINI.md` was sent
before. The relay stores each with `mirroredAt` and the SHA-256 of its bytes, which equals
`shasum -a 256` of the file on the Mac. The tool takes no argument: a `claude.ai` sign-in gets
`CLAUDE.md`, a `gemini-web` sign-in `gemini-web.md`, and a sign-in whose platform the relay
cannot tell gets an error and no file. Before the first mirror it says so. A file over 16,000 bytes (`MAX_TEXT`) is not stored;
the earlier one stays and its `mirroredAt` shows its age. The connector's instructions
(`src/tools.rs`) tell every chat to call it before its first job for Alexander, because that is
the one text a connected chat has from its start; they also say that the file informs how
the chat works and says what stays Alexander's, and that a chat which already has Alexander's
working agreement in its context skips the call. Claude Code on the Mac loads the connector from the account with the
same `claude.ai` sign-in as a hosted chat, so the relay cannot tell the two apart, and the file
costs about 5,600 tokens (Alexander's `/context` on 2026-12-08). The two texts are Alexander's instructions
to their agents and hold no secret; they live in the database and are not committed here.
Turning the Mac's link off leaves the last copy served; `agents-relay drop-rules` deletes it
(RUNBOOK section 4, step 1).

## The mail queue

Since 2026-12-26 `mail_queue` answers what the Mail queue window of Vitals lists: the counts in its header, its groups
in the window's order, and for each mail its ID, both names of sender and recipient, its age, the words on its row and a
sentence on where it is. Vitals names at most 20 mails, the longest waiting of all groups first; each group's `count`
holds all of its mail. The call goes to the Mac each time and the relay keeps nothing of the answer, so it needs the
Mac online. Every chat Alexander signed in sees which agents write to each other.

- **No mail text:** the relay passes on a fixed set of fields (`src/mail_queue.rs`) and drops everything else the Mac
  sends, so a later Vitals can't let mail text out by accident. Of the fields that `vitals mail-queue` prints it drops
  `note`, which can hold the reason an agent wrote for closing a request, and `inbox`, a session's ID.
- **Older Vitals:** one that doesn't know the call can't decode it and drops the link. The relay sends it only to a Vitals
  whose snapshot says `mail_queue: true`, and otherwise answers that the Mac's Vitals is too old. An older relay ignores
  that field.

## Cold sessions

A mail to an idle Claude Code session wakes them. Once that session's prompt cache has
expired, the wake re-reads their whole context at full price. Vitals refuses such a
`mail_send` (since ANcpLua/vitals pull request 3, 2026-12-04) and the relay returns its
reason word for word: the idle time, about how many tokens a wake would re-read and the
addresses that are live. The sender picks one of those or queues the work in the Agent
Outbox. `wake_cold: true` sends anyway, for the one session Alexander named; the relay
refuses it together with `all` and otherwise passes it to the Mac. A Vitals from before
that change ignores the argument and wakes as before.

## OAuth

The relay advertises RFC 9728 protected resource metadata and RFC 8414
authorization server metadata. It supports RFC 7591 Dynamic Client Registration
with S256 PKCE, exact redirect URI matching, RFC 9207 issuer identification and
resource-bound access tokens. Alexander enters the passphrase at the relay.
Choose automatic registration in Claude and leave Client ID / Client secret empty
in Gemini web. The relay accepts two platforms (since 2026-12-08):

- claude.ai's connector: exact address `https://claude.ai/api/mcp/auth_callback` (`CALLBACKS` in `src/oauth.rs`).
- Gemini web custom apps: HTTPS redirect URIs on Google's three documented redirect hosts
  (`oauth-redirect.googleusercontent.com`, `oauth-redirect-sandbox.googleusercontent.com`,
  `oauth-redirect-test.googleusercontent.com`) with path `/r/<id>` or `/a/<id>` where `<id>`
  is in `GEMINI_APP_IDS` in `src/oauth.rs` (currently Alexander's
  `user_bound_custom-mcp-e09b03435093e9b77f05e4cb`), up to 8 redirect URIs per registration.
  Registration accepts all three hosts (Gemini registers all six addresses in one request),
  while `/authorize` sends authorization codes only to Google's production host
  (`oauth-redirect.googleusercontent.com`). Any other Gemini app ID is refused at registration
  and `/authorize` before the passphrase page. Neon in Gemini web picks a chat name that starts
  with `neon-`.

It accepts no ChatGPT, no Antigravity and no loopback clients. The passphrase page names the
connecting app (including the Gemini app ID) and the exact return address, and warns to enter the
passphrase only if you started the connection yourself. The relay allows 12 passphrase attempts
per minute globally across all callers; once spent, `/authorize` answers `429` with `Retry-After: 60`
and its own notice page without checking the passphrase. OAuth log lines (registration, authorize
page, approval, token issue/refusal) are sanitized to printable ASCII and capped at 4 KiB.

Antigravity's callback, `https://antigravity.google/oauth-callback`, was allowed from
2026-12-04 and removed on 2026-12-05 (rollout step 5 of agent mail v2, spec Q6): the
relay sees the program, not the model, so it can't tell Neon in agy from another model
there. agy reaches the Mac through its local MCP server `local-agents`, where the Neon
check runs. One rule (`client_allowed`) governs registration, `/authorize`, `/token` (including
refresh tokens) and `/mcp` (`verify_access`): a client counts only while every redirect URI it
registered is still accepted. Removing an address from `CALLBACKS` or an app ID from
`GEMINI_APP_IDS` and deploying ends that client's tokens and pending codes, and at start-up the
relay drops its stored sign-in records (`sign_ins`) and any mail it queued for the Mac
(`pending_for_mac`) and the rows that confirm its earlier mail (`carried`) before accepting a
link, without rotating the signing key or signing out the
other platform. The relay records each token issue in `sign_ins` and tags inboxes and queued mail
with the client UUID so `agents-relay sign-ins` traces hosted activity to an app. Since
2026-12-21 each `sign_ins` record also keeps the `MCP-Protocol-Version` its OAuth client last
sent on `/mcp` and since when, so the same report shows which MCP revision (for example
`2025-11-25` or the stateless `2026-07-28`) each signed-in client speaks. A record stands for
one client UUID (`apps=claude.ai` or a Gemini app ID), not for a product: claude.ai chats,
Cowork and Claude Code on the Mac reach the relay through the same `claude.ai` sign-in (see
[The Mac's rules](#the-macs-rules)), so the report can't tell which of them sent a revision,
and when two of them speak different revisions the last change wins. That the relay
can't see the model in Gemini web either is a known gap; its allow-listed app ID stays as Neon's
only way there to the Mac.

Registered clients and bearer tokens use the server signing key and survive a
restart. Authorization codes are one-time and expire after two minutes. Access
tokens last an hour. Refresh tokens last 90 days and are renewable. Keep the same
signing key across deploys. Rotating it revokes every existing token and client ID;
it was rotated on 2026-11-30 to end any registration made while ChatGPT was allowed.

Sources checked November 29, 2026

- Anthropic documents automatic registration and Claude’s connector callback.
  [Claude custom connectors](https://support.claude.com/en/articles/11175166-get-started-with-custom-connectors-using-remote-mcp)
- MCP specifies the discovery and PKCE requirements. The official Rust SDK handles
  the Streamable HTTP transport. [MCP authorization](https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization), [rmcp 3.12.0](https://crates.io/crates/rmcp/3.12.0)
- Swift SDK 0.12.1 was considered. The relay uses Rust for a single native HTTP
  process, with a JSON Schema shared with Vitals. [Swift SDK 0.12.1](https://github.com/modelcontextprotocol/swift-sdk/releases/tag/0.12.1)

## Hosting

The relay runs on Fly.io since 2026-12-22 as the app `agents-relay`. The Dockerfile builds the
locked Rust binary and runs it as an unprivileged user. [fly.toml](fly.toml) holds the region, the
one machine's size, the volume at `/data`, the health check, `BIND_ADDRESS` and `PORT`.
`agents.otel.cc` is a CNAME for `agents-relay.fly.dev`. To deploy or roll back, follow
[RUNBOOK.md](RUNBOOK.md), section 2.

These are set as Fly secrets; `fly secrets list -a agents-relay` shows their names:

| Variable | Purpose |
| --- | --- |
| `OWNER_PASSPHRASE` | Private passphrase Alexander enters to authorize a connector |
| `LINK_TOKEN` | Bearer token shared with Vitals, stored in an owner-only file |
| `SIGNING_KEY` | Random server secret with at least 32 bytes |
| `PUBLIC_URL` | Canonical HTTPS origin. Defaults to `https://agents.otel.cc`. |
| `RELAY_REQUIRE_KEY` | With `1`, `true` or `yes`, `mail_send` and `mail_reply` without an idempotency `key` are refused. On as of 2026-12-22 (`require_key=true` in the start log). |

In Vitals, point the registry’s file entry named **Agents Relay Link Token** at
the token file, then click the **RELAY** badge at the top of the Vitals menu. [Vitals hosted agents setup](https://github.com/ANcpLua/vitals#hosted-agents)

## Local verification

Run `cargo test --locked`. For a manual integration test, start the relay with
synthetic credentials, bind to `127.0.0.1`, and give Vitals the matching token.
For example, with synthetic values already set in the environment:

```sh
BIND_ADDRESS=127.0.0.1 PORT=8080 PUBLIC_URL=http://127.0.0.1:8080 cargo run --locked
```

Use `ws://127.0.0.1:8080/link` in Vitals and `http://127.0.0.1:8080/mcp` in a
local OAuth test client. Register the claude.ai callback and read the code from the
`303` response's `Location` header instead of following it, as `tests/http.rs` does.

`the_real_vitals_answers_the_mail_queue` in `tests/http.rs` runs a real Vitals against this relay. It is ignored by
default, because it needs a Mac and settings that would take a Vitals in use off its relay. The workflow
[relay.yml](https://github.com/ANcpLua/vitals/blob/main/.github/workflows/relay.yml) of Vitals sets them on GitHub's
runner and runs it.
