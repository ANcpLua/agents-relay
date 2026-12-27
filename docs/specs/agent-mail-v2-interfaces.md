---
type: interface-contract
status: draft
date: "2026-12-04"
spec: docs/specs/agent-mail-v2.md
---

<!-- Frozen wire, CLI, SQLite and checklist contract derived from agent-mail-v2.md (status: agreed, 2fb4310).
     Pinned against agents-relay 2fb4310, ANcpLua/dotfiles fe9817a and ANcpLua/vitals b944418 on 2026-12-04. -->

# Agent mail v2 interface contract

This document pins the exact interfaces between the three repositories that implement
[docs/specs/agent-mail-v2.md](agent-mail-v2.md) so each builder can work on its own branch without
inventing competing field names, CLI flags or table schemas:

1. **`ANcpLua/agents-relay`** (branch, checked with `cargo test --locked`)
2. **`ANcpLua/dotfiles`** (`src/skills/agent-messaging/mail.py` and `mcp.py`, branch, checked with
   `python3 -B -m unittest discover -s tests`)
3. **`ANcpLua/vitals`** (`HostedAgentsProtocol.swift`, `HostedAgentsLink.swift`,
   `AgentMailClient.swift`, `ChecklistCommand.swift`, `ChecklistPanel.swift`, branch, checked with
   `./pack.sh check`)

Baseline commits verified on 2026-12-04:
- `ANcpLua/agents-relay`: `2fb4310` (`Spec: agent mail through the relay (v2), agreed`)
- `ANcpLua/dotfiles`: `fe9817a` (`agent-mail: quiet address hook, --wake-cold gate and rich list`)
- `ANcpLua/vitals`: `b944418` (`Show checklist creator and archive removed items`)

---

## 1. Shared invariants and constants

| Name | Value | Notes |
| --- | --- | --- |
| `MAX_TEXT` | `16_000` UTF-8 bytes | Non-empty after trim, no NUL (`\0`). Same across relay, Vitals and `mail.py`. Since 2026-12-11 the limit of a mail body and of a checklist item; a longer mail text is a blob (`BLOB_MAX`). |
| `BLOB_MAX` | `262_144` UTF-8 bytes (added 2026-12-11) | The longest mail text that crosses the relay. Over `MAX_TEXT` it is stored once under its SHA-256 (relay table `blobs`, agent-mail table `blobs`) and the mail carries the short body of `mail.py`'s `spill()`; hosted chats read the text with `mail_blob`. Announced as `snapshot.blob_max` (Vitals) and `hosted_roster.blob_max` (relay); a peer that leaves it out keeps `MAX_TEXT` (README, "Long messages"). |
| `MAX_TO` | `256` UTF-8 bytes | Non-empty after trim, no NUL (`\0`). |
| `MAX_FRAME_BYTES` | `32 * 1024 * 1024` (32 MiB) | Declare in `schema/link-v2.json` and enforce in both `src/lib.rs` and `HostedAgentsProtocol.swift`. |
| `MAX_WAIT_SECONDS` | `25` (default `25`, min `1`) | Hosted `mail_wait` long-poll bound. |
| `CHAT_PATTERN` | `^[a-z0-9][a-z0-9-]{0,31}$` | Lowercase hosted/app inbox name without `cloud-` or `app-` prefix. |
| `MSG_ID_FORMAT` | Canonical lowercase hyphenated UUID (`36` chars) | Relay keys and cross-link `key` values always use canonical UUIDv4 (`xxxxxxxx-xxxx-xxxx-xxxx-xxxxxxxxxxxx`). Existing 32-hex `mail.tag` request IDs remain accepted on `reply_id` (`^[a-f0-9]{32}$` or canonical UUID) during cutover. |
| `PENDING_TTL` | `7 * 86_400` s (`604_800` s) | Retention for relay pending queue, idempotency `deliveries` table, hosted inbox lifetime since last call, and `held` mail on Mac. |
| `CARRIED_TTL_SECS` | `15 * 86_400` s (`1_296_000` s, added 2026-12-21) | How long `GET /confirm` answers for a message (section 2.6). |
| `REQUEST_TTL` | `86_400` s (24 h) | Counted from inbox arrival, or from release time for `held` mail. |
| `THREAD_IDLE_TTL` | `600` s (10 min) | Current-thread expiry for `agy`, `app:*` and `cloud:*`. Claude Code clears on Alexander's prompt instead. |
| `HOP_LIMIT` | `12` (`6` until 2026-12-15) | Hops `0..=11` deliver; hop `12` stops as `stopped` with exact error `"hop limit: Alexander was told"`. Below, "hop 6" means this limit. |
| `HOSTED_RECENCY_STEP_SECS` | `900` s (15 min, added 2026-12-21) | A call that moves a hosted inbox's `last_call_at` into a new step pushes `hosted_roster`, so the Mac's copy is at most one step behind (`src/protocol.rs`). |
| `RETRY_INTERVAL` | `60` s | Relay pending-queue retry and expiry sweep interval while link is up; also triggered immediately on every new link connect, oldest first. |

### 1.1 Receipt states (`state` enum)

Every send and reply receipt carries a `state` string from this closed set of 7 values:

| `state` | Meaning | Stored? | `key` consumed? |
| --- | --- | --- | --- |
| `delivered` | Working recipient reads at next tool step or prompt (includes live Claude Code and live `agy` via `PreInvocation`). | Yes | Yes |
| `woke` | Idle Claude Code session with an armed waiter was woken. | Yes | Yes |
| `refused` | Live send to an idle cold-cache Claude Code session without `wake_cold` / `--wake-cold`. Carries refusal text. | No | **No** (retry with same `key` + `wake_cold` is a fresh attempt) |
| `parked` | Stored without waking anyone: hosted chat, idle `agy` chat (within `LIVE`), `app:*` chat, idle Claude Code session inside `GRACE` without a waiter, or queued relay mail reaching a cold idle Claude Code session without `wake_cold` (A17). | Yes | Yes |
| `queuedForMac` | Hosted to local while Mac link is offline or timed out; stored on relay in `/data/relay.sqlite`. | Yes (relay) | Yes |
| `queuedForRelay` | Local to hosted; stored in `mail.sqlite` with state `outbound` awaiting link forward. | Yes (Mac) | Yes |
| `held` | Hosted to local whose `via` is `unknown` or not in the relay's known platform list. Stored on Mac awaiting Release or Drop. | Yes (Mac) | Yes |

### 1.2 Standard receipt JSON shape

```json
{
  "id": "550e8400-e29b-41d4-a716-446655440000",
  "chat": "opus-web-7k2p",
  "state": "delivered",
  "recipient": "ancplua-fprog-6f",
  "requestID": "0123456789abcdef0123456789abcdef",
  "inReplyTo": "fedcba9876543210fedcba9876543210",
  "recacheTokens": 740184,
  "reason": "@ancplua-fprog-bd has been idle for ...",
  "note": "New inbox '...' created while another gemini-web inbox is active: ...",
  "warning": "key will be required in a future update",
  "acceptedByLocalInbox": ["ancplua-fprog-6f"],
  "wakesIdleChat": "ancplua-fprog-bd"
}
```

Field rules:
- `id`: canonical hyphenated UUID of the accepted message. Omitted (or `null`) only when `state == "refused"`.
- `chat`: present on hosted v2 receipts (`mail_send` and `mail_reply`, since 2026-12-07) echoing the sender's `chat` argument so follow-up calls reuse the exact same string. Omitted on legacy v1 passthrough and local CLI receipts.
- `state`: one of the 7 values in section 1.1.
- `recipient`: single target as addressed (original name if addressed by original name, else `shown(conn, row)`). For broadcasts (`to: "all"`), use `"recipients": ["..."]` instead of `recipient`.
- `requestID`: present only when `request_reply == true` (or `urgent == true` or `all --wake`).
- `inReplyTo`: present only on replies (`mail_reply` / `agent-mail reply`).
- `recacheTokens`: integer, present **only** on hosted `mail_reply` when `state == "woke"` and the recipient's prompt cache was cold (A15). Omitted for local `reply` (satisfies A15 literally) and warm wakes.
- `reason`: string, present only when `state == "refused"` (full refusal text with idle duration, approximate tokens and live sessions).
- `note`: string, present on hosted v2 receipts (since 2026-12-07) only when a brand-new inbox is created while another inbox on the same known `via` platform was active within `THREAD_IDLE_TTL` or holds unread mail / open requests. Non-blocking drift visibility; omitted once the inbox already exists.
- `warning`: string, present only during Rollout step 1 when a hosted MCP caller omits `key`.
- Backward-compatibility fields (`acceptedByLocalInbox`, `wakesIdleChat`): retained on local `agent-mail` stdout receipts when `state != "refused"` so existing callers and tests stay valid; `acceptedByLocalInbox` is `[]` when `state == "refused"`.
- MCP `isError` for `state == "refused"`: **`false`**, returning the structured receipt JSON as text so callers inspect `state == "refused"` and retry with the same `key` and `wake_cold: true` without misclassifying it as a transport error.

### 1.3 Dead-letter reasons (`dead` enum) and message record JSON

Closed set of `dead` reason strings:
- `"unknown recipient"` (permanent delivery failure: address does not match any live/wakeable/hosted inbox)
- `"ambiguous recipient"` (matches multiple inboxes without `[ref]`)
- `"inbox expired"` (hosted inbox gone past 7-day TTL, or local recipient vanished after 7-day pending TTL)
- `"delivery expired"` (pending for Mac exceeded 7 days without link delivery)
- `"dropped by Alexander"` (held mail deleted in Vitals `"Agent mail: held"`)
- `"not released"` (held mail reached 7-day TTL without Release)
- `"hop limit"` (request or reply hit hop 6; closes pending request on asker's side)
- `"request expired"` (unanswered request reached 24 h after inbox arrival or release)

Standard incoming message record (`mail_read`, `mail_wait`, hook `DATA`):
```json
{
  "id": "550e8400-e29b-41d4-a716-446655440000",
  "from": "cloud-07",
  "via": "claude.ai",
  "text": "Please verify the build.",
  "thread": "7c9e6679-7425-40de-944b-e07fc1f90ae7",
  "hop": 0,
  "reply_id": "0123456789abcdef0123456789abcdef",
  "reply_command": "agent-mail reply 0123456789abcdef0123456789abcdef",
  "in_reply_to": "fedcba9876543210fedcba9876543210",
  "released": "released by Alexander",
  "urgent": "...",
  "wake": "...",
  "note": "..."
}
```
- `via`: present on every record whose sender is a hosted inbox (`cloud-*`). Omitted for local senders.
- `released`: exact string `"released by Alexander"`, present only when delivered via Release (`held`) or Continue (hop-6 `stopped`).

Sender-decision / dead-letter record (delivered to sender's inbox, **never** updates sender's `current_thread` or `current_hop`):
```json
{
  "kind": "released",
  "id": "550e8400-e29b-41d4-a716-446655440000",
  "recipient": "ancplua-fprog-6f",
  "note": "released by Alexander"
}
```
```json
{
  "kind": "dead_letter",
  "dead": "dropped by Alexander",
  "id": "550e8400-e29b-41d4-a716-446655440000",
  "recipient": "ancplua-fprog-6f",
  "request_id": "0123456789abcdef0123456789abcdef",
  "preview": "First line of the original body"
}
```

### 1.4 `via` platform values and OAuth callback mapping

Allow-lists in `agents-relay/src/oauth.rs` (`CALLBACKS` and `GEMINI_APP_IDS`, updated 2026-12-08):

| `redirect_uri` | `via` value | Known platform (steps 1-4) | Known platform (step 5 / A18 + 2026-12-08 allow-list) |
| --- | --- | --- | --- |
| `https://claude.ai/api/mcp/auth_callback` | `claude.ai` | Yes | Yes (`CALLBACKS`) |
| `https://antigravity.google/oauth-callback` | `antigravity` | Yes | **Removed** 2026-12-05 (`bf5fd53`): registration and authorize refuse it; a token naming `antigravity` no longer parses, and a token of a client that registered this callback fails `client_allowed`, so both are refused, not `held` |
| `https://{oauth-redirect,oauth-redirect-sandbox,oauth-redirect-test}.googleusercontent.com/{r,a}/<id>` for `<id>` in `GEMINI_APP_IDS` (`user_bound_custom-mcp-e09b03435093e9b77f05e4cb`) | `gemini-web` | Yes | Yes: registration accepts all 6 addresses on Google's three hosts; `/authorize` issues codes only on `oauth-redirect.googleusercontent.com`; any unlisted Gemini app ID is refused |
| Legacy token with ambiguous multi-platform client or unmapped callback | `unknown` | No (`held`) | No (`held`) |

Rules:
- `Auth::verify_access` (invoked in the `authorize_mcp` layer, never in handlers) returns `Option<VerifiedAccess>` carrying `via: Platform` (`claude.ai | gemini-web | unknown`; `antigravity` until 2026-12-05) and `client: ClientTag` (client UUID and comma-separated app labels).
- One rule (`client_allowed`) governs registration, `/authorize`, `/token` (authorization code and refresh grants) and `/mcp`: a client counts only while every redirect URI it registered is still accepted by `CALLBACKS` or `GEMINI_APP_IDS`. Removing an app or callback and deploying also drops its stored sign-in records (`sign_ins`), queued mail (`pending_for_mac`) and, since 2026-12-21, the rows that confirm its earlier mail (`carried`) at start-up (`Store::end_unlisted`) before any Mac link connects.
- Pre-change tokens lacking a `via` claim inherit `via` from their signed `Client` registration's callback list when all callbacks map to the same platform; otherwise `unknown`.
- No HMAC signature on top of `via` (Q1 settled; TLS + `LINK_TOKEN` protects the link).
- Chat-name binding: the first non-`unknown` platform that uses hosted name `X` owns `X` for the 7-day lifetime of inbox `cloud-X` (refreshed on each call from that platform). A call for `X` from a different platform (including `unknown` calling an already-bound `X`) is rejected with HTTP/MCP error:
  `"chat name '<X>' is bound to platform '<owner_via>'; pick another chat name"`.
- Chat-name drift guards (since 2026-12-07, after one Gemini Web chat drifted between `neon-debugtrace-9r4m` and `neon-skillcheck-8r3q`):
  - `mail_wait` on an unknown `chat` name fails immediately (without creating a phantom inbox or sleeping) when another inbox on the same known `via` platform was active within `THREAD_IDLE_TTL` or holds unread mail / open requests, naming those inbox(es).
  - Retrying the same `key`, target and message text under a different `chat` name on the same known `via` platform fails with `"delivery key already used by chat '<original>'; reuse the same chat name on retries instead of inventing a new one"` without creating a phantom inbox (cross-platform callers get generic `KEY_CONFLICT_ERROR`).
  - `mail_roster`'s `hosted` entries include `unreadCount` and `openRequests` alongside `name`, `address`, `via` and `lastCallAt`; since `4386078` (2026-12-20) the WebSocket `hosted_roster` frame to Vitals carries them too, as `unread_count` and `open_requests`.
- Since 2026-12-21 `checklist_update` follows the same binding rule: a write under a name bound to another platform gets that error, and a write under an unbound name binds it and opens its inbox once the Mac made it (a failed one leaves both as they were). Until then the path checked nothing. A new name beside another active inbox of the platform puts the drift `note` (section 1.2) into the checklist receipt too.
- A call with `via: unknown` on an unbound `X` does **not** bind `X`.
- Post-step-5 test note: A7 and A8 use `claude.ai` vs `gemini-web`; the unit test `a18_antigravity_callback_and_its_tokens_are_refused` covers pre-issued agy tokens, which are refused.

---

## 2. Link protocol v2 (`schema/link-v2.json` and `src/protocol.rs`)

Endpoint: WebSocket `/link` over TLS, `Authorization: Bearer <LINK_TOKEN>`, one JSON object per text frame, max `32 MiB`.

### 2.1 Version negotiation and rollout coexistence

- `snapshot.version` becomes `2` when Vitals sends v2 frames; `1` for existing v1 Vitals.
- Rollout step 1 deploys the relay first:
  - When the connected Mac sent `snapshot.version == 1`, the relay sends only v1 `heartbeat` and `call` frames (omitting v2-only frames, queueing notices until a v2 Mac connects) and serves hosted-to-hosted mail directly from `/data/relay.sqlite`.
  - When the connected Mac sent `snapshot.version == 2`, the relay activates all v2 frames below and **never** forwards `mail_read` or `mail_wait` over `/link` (both are served directly from `/data/relay.sqlite`).
- Keep `schema/link-v1.json` intact during transition; add `schema/link-v2.json` with `$id: "https://agents.otel.cc/schema/link-v2.json"`.

### 2.2 Relay -> Mac frames (`ToMac`, tagged by `type`)

1. **`heartbeat`** (unchanged):
   `{ "type": "heartbeat" }`
2. **`call`** (v1 extended):
   `{ "type": "call", "id": "<uuid>", "deadline_ms": <int64>, "operation": <Operation> }`
   - `checklist_update` (unchanged until 2026-12-21, `$defs/checklistUpdate` in `schema/link-v2.json`):
     ```json
     {
       "name": "checklist_update",
       "arguments": {
         "chat": "opus-web-7k2p",
         "list": "0d0a2e9c-5f0b-4d53-9a35-8a1c1b0a7e11",
         "action": "edit",
         "item": "7f2b6a51-3c1e-4d2a-9b77-2d1f0c9e4a10",
         "text": "Human: choose the release day",
         "via": "claude.ai"
       }
     }
     ```
     - `via`: the platform of the caller's token, on every action. Vitals records a write from `claude.ai` or `gemini-web` as `{name: "cloud-<chat>", human: true, via}`, and one with `unknown` or without `via` (a relay from before) as `human: false` without `via`.
     - `action`: `add`, `check`, `uncheck`, `assign_human`, `assign_agents`, and since 2026-12-21 `edit` and `remove`, since 2026-12-27 also `ask` with `short`, `why`, `minutes`, `colour` and `blocks` (only after a snapshot with `checklist_ask: true`; shapes in `schema/link-v2.json`). An older Vitals can't decode `edit` and `remove` and drops the link, so the relay sends them only after a snapshot with `checklist_edit: true` (section 2.3). Otherwise it sends nothing and answers the chat `"the Mac's Vitals is too old to edit or remove a checklist item, so nothing was changed; add, check, uncheck and assign work"`.
     - `text`: the new wording, at most `MAX_TEXT` bytes, present with `edit` and no other action. `item` stays the item ID.
     - The Mac answers with the whole list, as for the other actions.
   - `mail_queue` (since 2026-12-26, only after a snapshot with `mail_queue: true`, section 2.3):
     ```json
     { "name": "mail_queue", "arguments": {} }
     ```
     - It has no `chat`. The Mac answers a `result` whose `data` is the JSON that `vitals mail-queue` prints: `testQueue`,
       `summary`, `unread`, `unanswered`, `heldForYou`, `olderMailLeftOut`, `groups` (`id`, `title`, `count`, `mails`) and
       `atRelayOnly`. A missing one of these is an error for the chat; the link stays.
     - The relay passes on those fields and, per mail, `id`, `from` and `to` (`address`, `also`), `sentAt`, `age`, `tags`
       and `state`. It drops all others, among them `note`, `inbox`, `store` and `mailText`.
   - `mail_send` (hosted -> local):
     ```json
     {
       "name": "mail_send",
       "arguments": {
         "chat": "opus-web-7k2p",
         "to": "@ancplua-fprog-6f",
         "text": "...",
         "key": "550e8400-e29b-41d4-a716-446655440000",
         "via": "claude.ai",
         "thread": "7c9e6679-7425-40de-944b-e07fc1f90ae7",
         "hop": 0,
         "queued": false,
         "request_reply": false,
         "urgent": false,
         "wake_cold": false,
         "in_reply_to": null,
         "released": null
       }
     }
     ```
     - `queued: true` on pending-queue retries (oldest first on connect and every 60 s). When `queued == true` and `wake_cold == false` and the target is an idle cold-cache Claude Code session, the Mac stores the message as `parked` instead of returning `refused` (A17).
     - `in_reply_to` and `released: "released by Alexander"` are set when the relay releases a hosted hop-6 `stopped` reply as plain mail at `hop: 0` after receiving `continue_stopped`.
     - `request_id` (since 2026-12-05, agents-relay with Vitals `daf6f3e` and dotfiles `3992435`): for `request_reply` to one local inbox the relay chooses the request ID as 32 lowercase hex characters and sends it live and on every queued retry; Vitals passes it as `agent-mail send --request-id`, which uses it as the request's tag. A `queuedForMac` receipt therefore names the ID the answer's `in_reply_to` carries. Callers cannot set it; broadcasts and items queued before the change keep agent-mail's own tag.
   - `mail_reply` (hosted -> local):
     ```json
     {
       "name": "mail_reply",
       "arguments": {
         "chat": "opus-web-7k2p",
         "reply_id": "0123456789abcdef0123456789abcdef",
         "text": "...",
         "key": "550e8400-e29b-41d4-a716-446655440000",
         "via": "claude.ai",
         "thread": "7c9e6679-7425-40de-944b-e07fc1f90ae7",
         "hop": 1,
         "queued": false
       }
     }
     ```
3. **`hosted_roster`** (sent on every v2 connect, when a hosted inbox is created, bound to a platform or expires, when its unread count or open
   requests change, and when a call moves its `last_call_at` into a new 15-minute step, `HOSTED_RECENCY_STEP_SECS`, since 2026-12-21):
   ```json
   {
     "type": "hosted_roster",
     "inboxes": [
       {
         "name": "opus-web-7k2p",
         "address": "cloud-07",
         "via": "claude.ai",
         "last_call_at": "2026-12-04T17:15:00Z",
         "unread_count": 0,
         "open_requests": 0
       }
     ],
     "blob_max": 262144,
     "retract": true,
    "checklist_changes": true
   }
   ```
   - `retract: true` (since 2026-12-24): the relay takes the frame `retract`. A relay that leaves it out
     drops the link on that frame, so Vitals neither sends it nor offers to remove mail to hosted chats.
   - `address` (a number since 2026-12-24, before it `cloud-<name>`) is what agents see: `cloud-<n>`, or
     `cloudOrchestrator-<n>` for a chat whose inbox an order opened. A change of it sends the frame too.
     Everything else on the link names a hosted chat by `name` or `cloud-<name>`.
4. **`outbound_ack`** (relay answer to Mac's `outbound_deliver`):
   ```json
   {
     "type": "outbound_ack",
     "key": "550e8400-e29b-41d4-a716-446655440000",
     "status": "stored",
     "error_code": null,
     "reason": null
   }
   ```
   - `status`: `"stored"` | `"rejected"` | `"retry"`.
   - `"stored"`: relay persisted the message (or already had `key` with matching target+digest); Mac marks row `forwarded`.
   - `"rejected"`: permanent refusal (`error_code`: `"inbox_expired"` | `"unknown_recipient"` | `"invalid_argument"` | `"key_conflict"` | `"invalid_blob"` and `"missing_blob"` since 2026-12-11); Mac marks row dead and records dead letter to sender + `"Agent mail: dead letters"`.
   - `"retry"`: transient relay error; Mac leaves row `outbound` for next retry.
5. **`notices`** (relay-originated dead letters and hosted hop-6 stops for Vitals checklists):
   ```json
   {
     "type": "notices",
     "items": [
       {
         "notice_id": "9b1deb4d-3b7d-4bad-9bdd-2b0d7b3dcb6d",
         "kind": "dead_letter",
         "message_id": "550e8400-e29b-41d4-a716-446655440000",
         "sender": "cloud-opus-web-7k2p",
         "via": "claude.ai",
         "recipient": "ancplua-fprog-6f",
         "reason": "request expired",
         "preview": "First line of body",
         "created_at": "2026-12-04T17:20:00Z"
       },
       {
         "notice_id": "109156be-c4fb-41ea-b1b4-efe1671c5836",
         "kind": "hop_limit",
         "message_id": "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
         "sender": "cloud-opus-web-7k2p",
         "via": "claude.ai",
         "recipient": "ancplua-fprog-6f",
         "request_id": "0123456789abcdef0123456789abcdef",
         "preview": "First line of stopped body",
         "created_at": "2026-12-04T17:21:00Z"
       }
     ]
   }
   ```
6. **`cancel_request`** (asker was hosted; relay expired the request after 24 h so Mac removes its copy):
   ```json
   {
     "type": "cancel_request",
     "request_id": "0123456789abcdef0123456789abcdef",
     "reason": "request expired"
   }
   ```

### 2.3 Mac -> Relay frames (`FromMac`, tagged by `type`)

1. **`snapshot`** (`version: 2`, `checklists`, `roster` with `"cwd"` stripped by Vitals). Relay stores `roster` in `/data/relay.sqlite` with `mirrored_at` (RFC 3339 UTC).
   Since 2026-12-21 `checklist_edit: true` says that this Vitals takes `edit` and `remove`; absent or `false`, the relay refuses both itself. It holds for that link only, so a rolled-back Vitals counts as old from its next connect.
   Since 2026-12-26 `mail_queue: true` says in the same way that this Vitals takes the call `mail_queue`.
   Since 2026-12-27 `checklist_ask: true` says that this Vitals takes `ask`, and `checklist_tags` names every checklist by ID and a tag of its content while `checklists` stays empty. The relay answers with `checklists_wanted {ids}`, the lists it lacks. Shapes in `schema/link-v2.json`.
2. **`checklists`** (all lists; in-memory only on relay). Since 2026-12-27 only for a relay whose `hosted_roster` has no `checklist_changes: true`; the others get `checklist_changes {set: [{tag, checklist}], removed}` with what changed.
3. **`roster`** (unchanged; persisted in `/data/relay.sqlite` with updated `mirrored_at`; `"cwd"` stripped).
4. **`result`** (extended `Outcome::error` with optional `code` and `retryable`):
   ```json
   {
     "type": "result",
     "id": "<uuid>",
     "result": {
       "status": "error",
       "code": "unknown_recipient",
       "retryable": false,
       "message": "no unique live recipient; use an address from agent-mail list"
     }
   }
   ```
   Structured error `code` values:
   - `unknown_recipient` (`retryable: false` -> dead letter `"unknown recipient"`)
   - `ambiguous_recipient` (`retryable: false` -> dead letter `"ambiguous recipient"`)
   - `request_not_found` (`retryable: false` -> dead letter `"request expired"` or error)
   - `key_conflict` (`retryable: false`)
   - `invalid_argument` (`retryable: false`)
   - `hop_limit` (`retryable: false`, exact message `"hop limit: Alexander was told"`)
   - `expired` (`retryable: true` -> keep queued on relay)
   - `internal` (`retryable: true` -> keep queued on relay)
   *(Cold-wake refusal on a live send returns `status: "ok"` with receipt `state: "refused"`, NOT `status: "error"`.)*
5. **`outbound_deliver`** (Mac -> Relay local-to-hosted message or cutover pre-existing `cloud:` row):
   ```json
   {
     "type": "outbound_deliver",
     "key": "550e8400-e29b-41d4-a716-446655440000",
     "sender": "ancplua-fprog-6f",
     "to_chat": "opus-web-7k2p",
     "text": "...",
     "thread": "7c9e6679-7425-40de-944b-e07fc1f90ae7",
     "hop": 0,
     "request_reply": false,
     "request_id": null,
     "urgent": false,
     "in_reply_to": null,
     "released": null
   }
   ```
   Since 2026-12-11 a long message adds `"blob": {"sha256": "<64 lowercase hex>", "text": "<full text>"}`, and `text` is the short body. Vitals sends it only after a `hosted_roster` with `blob_max`; the relay stores blob and mail in one transaction or rejects the blob with `invalid_blob`.
6. **`sender_record`** (Mac -> Relay decision or dead letter for a hosted sender, e.g., held mail Released / Dropped / expired, or Mac-side dead letter):
   ```json
   {
     "type": "sender_record",
     "key": "3d6f0a80-...",
     "to_chat": "opus-web-7k2p",
     "record": {
       "kind": "released",
       "id": "550e8400-e29b-41d4-a716-446655440000",
       "recipient": "ancplua-fprog-6f",
       "note": "released by Alexander"
     }
   }
   ```
   Acknowledged by `outbound_ack` reusing `key` (idempotent on relay).
   - **`retract`** (since 2026-12-24, only after a `hosted_roster` with `retract: true`; Alexander removes a message
     to a hosted chat in Vitals):
     ```json
     { "type": "retract", "key": "550e8400-e29b-41d4-a716-446655440000", "to_chat": "opus-web-7k2p" }
     ```
     The relay answers `{"type": "retract_ack", "key": "…", "status": "removed"}`:
     - `"removed"`: deleted before the chat fetched it, together with the request it asked; or the relay had never seen
       `key`. An `outbound_deliver` with that key that comes later is `rejected` with `error_code: "retracted"`.
     - `"read"`: the chat fetched it; nothing changes.
     - `"gone"`: it was here and expired unread, or `to_chat` doesn't hold it.

     The relay keeps the answer for 30 days, so Vitals repeats the frame until an answer comes and gets the same one.
7. **`notices_ack`** (Mac confirms every `notice_id` was persisted to `"Agent mail: dead letters"`):
   ```json
   { "type": "notices_ack", "notice_ids": ["9b1deb4d-..."] }
   ```
8. **`continue_stopped`** (Alexander checked or deleted a hosted hop-6 line in Vitals `"Agent mail: dead letters"`):
   ```json
   {
     "type": "continue_stopped",
     "message_id": "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
     "action": "continue"
   }
   ```
   - `action: "continue"`: relay releases the `stopped` message as plain mail at `hop: 0`, new `thread`, `released: "released by Alexander"`, and closed request's ID in `in_reply_to` (if it was a reply).
     Since 2026-12-21 its new `key` is chosen when the message stops, so its `carried` row (section 2.6) is written by the hosted call and not by this frame.
   - `action: "dismiss"`: relay discards the `stopped` message (when Alexander deletes the line).
9. **`cancel_request`** (asker was local; `agent-mail` expired the request after 24 h so relay removes its copy):
   ```json
   {
     "type": "cancel_request",
     "request_id": "0123456789abcdef0123456789abcdef",
     "reason": "request expired"
   }
   ```
10. **`rules`** (added 2026-12-08, after this spec was implemented; the same array may ride in
    `snapshot.rules`): the Mac's two instruction files as installed, `~/.claude/CLAUDE.md` as
    platform `claude.ai` and `~/.config/hosted-rules/gemini-web.md` as `gemini-web` (since Vitals
    `2d8de40`, 2026-12-16; agy's `~/.gemini/GEMINI.md` before). Sent at connect and when one of
    them changes on disk.
    ```json
    {
      "type": "rules",
      "rules": [
        { "platform": "claude.ai", "text": "# This Mac\n..." },
        { "platform": "gemini-web", "text": "# This Mac\n..." }
      ]
    }
    ```
    The relay stores each entry in `rules_mirror` with `mirrored_at` and the SHA-256 of the text.
    An entry with another platform, or a text that is blank, holds a NUL or exceeds `MAX_TEXT`
    (16,000 bytes), is skipped and the stored file stays. The tool `mac_rules` returns the file of
    the caller's platform (`via` of its token) as
    `{ file, platform, macOnline, mirroredAt, bytes, sha256, text }`, with `file` `CLAUDE.md` for
    `claude.ai` and `gemini-web.md` for `gemini-web`, also while the Mac is
    offline. It takes no argument; a caller whose platform is `unknown` gets an error and no
    file, and so does every caller before the first mirror. A relay build before this frame
    closes the link on `rules` (unknown `type`) and ignores `snapshot.rules`.

### 2.4 Broadcasts (`to: "all"` / `"@all"`) from hosted chats

- Reaches currently **live** local sessions (when the link is up) **plus** no offline queueing (a broadcast snapshots live recipients at send time and does not queue into the 7-day pending queue).
- Does **not** wake idle Claude Code sessions (`wake_cold` and `urgent` remain rejected with `all`).
- Does **not** fan out to other parked hosted inboxes (hosted chats have no push delivery).
- When `via` is `unknown` or unlisted, a hosted broadcast is **refused** with `invalid_argument` (`"unverified platform cannot broadcast; send to one address"`), avoiding N duplicate held lines.
- Receipt returns `state: "delivered"` with `recipients: [...]` (or `recipients: []` if link is down / nobody live). Uses sender's `hop + 1` (stopped at hop 6 like any send).

### 2.5 MCP `schema/tools.json` updates

- **Do NOT add `via`, `thread`, or `hop` to `tools.json` `inputSchema`** (resolves spec L365 vs L211/L316-317/A7: callers cannot set provenance or hop counter; `via` comes from OAuth token, `thread`/`hop` come from relay inbox state).
- Add `key` (`type: "string"`, `format: "uuid"`) to `mail_send` and `mail_reply`:
  - Rollout step 1: optional; missing `key` appends `warning` to receipt.
  - Rollout step 4: required in `schema/tools.json` and `Operation::validate()`; missing `key` returns exact error:
    `"key required: add key, a new UUID for this message, and repeat the same key if you retry"`.
- Tighten `tools.json` to match `protocol.rs`: `mail_reply.reply_id` pattern `^([a-f0-9]{32}|[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12})$`, `list` `format: "uuid"`, `minLength: 1` on `to`, `text`, `item`.
- `checklist_update` (since 2026-12-21): the actions `edit` and `remove`; `text`, required with `edit` and refused with any other action; `destructiveHint: true`, because it can overwrite and delete. The compact receipt of `edit` is that of `check` (`{id, revision, itemID, done, forHuman}`); that of `remove` is `{id, revision, itemID, removed}`, with `removed` read from the list the Mac sent back (were the item still on it: `removed: false`, with its `done` and `forHuman`). Every compact receipt also has `finishedAt` on a finished list and the drift `note` when there is one.
- `mail_roster` response shape (always served from `/data/relay.sqlite`):
  ```json
  {
    "macOnline": false,
    "mirroredAt": "2026-12-04T17:10:00Z",
    "peers": [ ... ],
    "hosted": [
      { "name": "opus-web-7k2p", "address": "cloudOrchestrator-07", "via": "claude.ai", "lastCallAt": "2026-12-04T17:15:00Z", "unreadCount": 0, "openRequests": 0, "worksFor": "cloud-01" }
    ]
  }
  ```
  `worksFor` (since 2026-12-24) only on a chat that got an order by mail: the address of who gave the last one. An answer (`in_reply_to`) and
  a quoted line are no order, and an orderer that is no plain address is left out.
- `mail_send`'s `to` takes a hosted chat as `cloud-<n>`, `cloudOrchestrator-<n>` or `cloud-<name>`, in any
  case for a number; a number no chat has is the error `no hosted chat has the address @cloud-<n>; …`.
  Every receipt that has `chat` also has `address`, how that chat is shown. `chat` is refused when it is a
  number or an address with one (since 2026-12-24).
  *(If backwards compatibility with array-only callers is required during step 1, announce the switch in the `mail_roster` tool description and update `mac-agents` skill in the same rollout.)*
- `mail_send` / `mail_reply` idempotency key lookup in relay `/data/relay.sqlite`:
  - Primary key `(chat, key)`, kept for `PENDING_TTL` (7 days).
  - For `mail_send`, target comparison uses normalized recipient string; for `mail_reply`, target comparison uses `reply_id`.
  - Digest is SHA-256 of UTF-8 `text`. Flags (`wake_cold`, `urgent`, `request_reply`) are **excluded** from mismatch checks.
  - Same `(chat, key, target, digest)` -> return the stored first receipt, with the addresses as they are now.
  - Same `(chat, key)` with different `target` or `digest` -> error `"delivery key already used for a different target or message"`.
  - A `state == "refused"` result inserts **no** row in the idempotency table.

### 2.6 `GET /confirm/{chat}/{id}/{sha256}` and the table `carried` (added 2026-12-21)

Answers whether a signed-in hosted chat sent a message through the relay to the Mac (README,
"Confirming hosted mail"). No authentication, no text in the answer, `Cache-Control: no-store` on
every answer of the endpoint.

- `chat`: `CHAT_PATTERN`, without `cloud-`, and not the number in the chat's address. The answer's
  `address` (since 2026-12-24) is how the chat is shown, which agent-mail puts into the record's `from`. `id`: the `key` the relay passes to the Mac, a UUID with
  hyphens. `sha256`: 64 hex digits, over the UTF-8 bytes of the full text as passed to the Mac.
- `200`:
  ```json
  {
    "carried": true,
    "chat": "opus-web-7k2p",
    "address": "cloud-07",
    "id": "550e8400-e29b-41d4-a716-446655440000",
    "sha256": "<64 lowercase hex>",
    "op": "mail_reply",
    "to": "0123456789abcdef0123456789abcdef",
    "asker": "ancplua-fprog-6f",
    "via": "claude.ai",
    "client": "<client UUID>",
    "apps": "claude.ai",
    "at": "2026-12-21T21:00:00Z"
  }
  ```
  - `op`: the tool the chat called. A stopped reply that Alexander continues reaches the Mac as a
    `mail_send` with `in_reply_to`; its row keeps `mail_reply`.
  - `to`: for `mail_send` the address as passed to the Mac, usually with `@`, so resolve it instead
    of comparing strings; `"all"` for a broadcast; for `mail_reply` the reply ID.
  - `asker`: only for `mail_reply`: the local inbox whose request it answers: the sender of the first
    mail in this chat's inbox on the relay that asked under that reply ID, or `null` when there is
    none or a hosted chat sent it. It is not read from `requests`, which a frame on the Mac link can
    change. A reply ID names no recipient, so without `asker` a genuine reply could be
    shown again in another inbox.
  - `via` may be `"unknown"`; the caller decides what that is worth.
- `404` with `{"carried": false}`: no such row, or one older than `CARRIED_TTL_SECS` (15 days). `404`
  without that body: a relay from before this change.
- `400` without a body: a malformed part. `503` without a body: the database failed, which says
  nothing about the message.

Table `carried`: `chat`, `id`, `sha256` (together the primary key), `via`, `client`, `apps`, `op`,
`target` (`to`), `asker` (nullable), `created_at` (`at`; for a stopped message the time Alexander
continued it). A send that was refused and is retried
under the same key adds a row for a changed text; for the same text and another recipient it
replaces the row, so the last recipient counts. A v1 link receives no `key`, so mail it delivers
cannot be confirmed.

---

## 3. `agent-mail` CLI & SQLite contract (`ANcpLua/dotfiles`)

Extends `src/skills/agent-messaging/mail.py` and `mcp.py` as of commit **`fe9817a`**. Must preserve `peers.told`, `peers.transcript`, `waiters.transcript`, `send --wake-cold`, enriched `list --json` (`wakeable`, `model`, `modelId`, `title`, `idleSeconds`, `cache`), and read-only unenriched `list --json --snapshot`.

### 3.1 SQLite schema upgrades (`mail.sqlite`)

All additions remain backwards-compatible via `PRAGMA table_info` + `ALTER TABLE ... ADD COLUMN` under `BEGIN IMMEDIATE`.

- **`peers` additions**:
  - `via TEXT NOT NULL DEFAULT ''` (hosted inbox platform from relay `hosted_roster`)
  - `last_call REAL NOT NULL DEFAULT 0` (epoch seconds for hosted inbox liveness)
  - `current_thread TEXT NOT NULL DEFAULT ''`
  - `current_hop INTEGER NOT NULL DEFAULT 0`
  - `current_thread_at REAL NOT NULL DEFAULT 0`
- **`mail` additions**:
  - `msg_id TEXT NOT NULL DEFAULT ''` (canonical lowercase hyphenated UUID)
  - `state TEXT NOT NULL DEFAULT 'active'` (`'active' | 'parked' | 'held' | 'outbound' | 'forwarded' | 'stopped'`)
  - `via TEXT NOT NULL DEFAULT ''`
  - `thread TEXT NOT NULL DEFAULT ''`
  - `hop INTEGER NOT NULL DEFAULT 0`
  - `released TEXT NOT NULL DEFAULT ''` (`''` or `'released by Alexander'`)
  - `arrived_at REAL NOT NULL DEFAULT 0` (arrival or release timestamp; 24 h request expiry counts from this)
  - `dead TEXT NOT NULL DEFAULT ''` (non-empty for sender dead-letter records)
  - `kind TEXT NOT NULL DEFAULT 'message'` (`'message' | 'released' | 'dead_letter'`)
- **`deliveries` additions**:
  - `receipt_json TEXT NOT NULL DEFAULT ''` (serialized first receipt for verbatim replay)
  - `request_id` remains nullable/empty for plain sends and replies.
  - Retention raised from `86_400` s to **`604_800` s** (7 days).
- **New table `notices`** (local dead letters & hop-6 stops queued for Vitals checklist projection):
  ```sql
  CREATE TABLE IF NOT EXISTS notices (
      id TEXT PRIMARY KEY,
      kind TEXT NOT NULL,          -- 'held' | 'dead_letter' | 'hop_limit'
      message_id TEXT NOT NULL,
      sender TEXT NOT NULL,
      via TEXT NOT NULL DEFAULT '',
      recipient TEXT NOT NULL,
      reason TEXT NOT NULL DEFAULT '',
      request_id TEXT NOT NULL DEFAULT '',
      preview TEXT NOT NULL,
      idle_seconds INTEGER,
      recache_tokens INTEGER,
      created_at REAL NOT NULL,
      synced INTEGER NOT NULL DEFAULT 0
  );
  ```
- **New table `cancellations`** (local-asker expired requests awaiting `cancel_request` frame to relay):
  ```sql
  CREATE TABLE IF NOT EXISTS cancellations (
      request_id TEXT PRIMARY KEY,
      reason TEXT NOT NULL,
      created_at REAL NOT NULL
  );
  ```
- **Purge rule fix (`register()` lines 841-843)**:
  - Remove blind `DELETE FROM mail WHERE timestamp < now - 86400` and `DELETE FROM peers WHERE until < now - 86400` for hosted peers.
  - Only prune: `deliveries` older than 7 days (`604_800` s); `forwarded` mail older than 7 days; expired local `peers` (`id NOT LIKE 'cloud:%'`) with `until < now - 86400` and no referenced `held`/`outbound`/`stopped` rows; `aliases` orphaned after that prune.
  - All `held` (7 d) and unanswered `active`/`parked` request (24 h from `arrived_at`) expirations go through `sweep(conn, now)`, called at the start of every mutating command (`send`, `reply`, `read`, `wait`, `list`, `_hook`, `_sync-*`).

### 3.2 Thread and hop rules

- Current-thread update on delivery (`receive`):
  - Only `kind == 'message'` records update `current_thread` / `current_hop` (dead letters and `released` notices do **not**).
  - Among records in one delivered batch, pick the highest `hop`. **Tie-breaker**: latest `n` (highest rowid, most recently stored message).
  - Claude Code `UserPromptSubmit`: **clears** `current_thread = ''`, `current_hop = 0` for Alexander's prompt; any mail delivered in that same `UserPromptSubmit` hook does **not** set `current_thread`.
  - `agy`, `app:*`, `cloud:*`: if `now - current_thread_at > 600`, ignore/clear `current_thread`.
- Outgoing thread and hop assignment:
  - `reply`: uses request's `thread`, `hop = request.hop + 1`.
  - `send` from `@human`, or Release of `held`, or Continue of `stopped`: fresh UUID `thread`, `hop = 0`.
  - `send` when active `current_thread` is present: `thread = current_thread`, `hop = current_hop + 1`.
  - Otherwise: fresh UUID `thread`, `hop = 0`.
- When computed `hop >= HOP_LIMIT`:
  - Store message with `state = 'stopped'`, `hop = HOP_LIMIT`.
  - If it was a `reply`, close the original request (`DELETE` or mark closed) and enqueue a `dead_letter` record (`dead: "hop limit"`) to the asker.
  - Insert one `hop_limit` row in `notices`.
  - Return exit code `1` with exact stderr message: `agent-mail: hop limit: Alexander was told` (and structured `hop_limit` error over link).

### 3.3 `parked` and `held` delivery visibility

- `_await claude` (waiter): queries **only** `state = 'active' AND seen = 0`. Skips `parked`, `held`, `outbound`, `forwarded`, `stopped`.
- `receive()` (hooks, `read`, `wait`): delivers `state IN ('active', 'parked')`. Never delivers `held`, `outbound`, `forwarded`, or `stopped`.
- When a hosted message arrives with `via` equal to `unknown` or not in the known platform list, `enqueue()` stores it with `state = 'held'`, inserts a `held` row in `notices` (including `idle_seconds` and `recache_tokens` if target is an idle Claude Code session), and returns receipt `state: "held"`.

### 3.4 Compatibility with `fe9817a` (local cold-cache gate)

`agent-mail-v2.md` was written against `b84653e` before `fe9817a` added local cold-cache inspection to `mail.py`. Reconciliation:
- Local direct `send` (non-`human`, non-`cloud:`) keeps `fe9817a`'s cold-wake refusal unless `--wake-cold` is passed. It leaves `deliveries` untouched so retrying with the same `--delivery-key` + `--wake-cold` succeeds. Add `--json-receipt` (or always return exit `1` on local CLI refusal while Vitals' `--cloud` path returns JSON `{ "state": "refused", "reason": "..." }` with exit `0` - Vitals translates that straight into a v2 `refused` receipt).
- Local `reply` wakes an idle recipient without refusal and **omits** `recacheTokens` (matching A15 literally).
- Hosted `--cloud` `reply` wakes without refusal and returns `state: "woke"` with `recacheTokens` when cache was cold (matching A15).
- For `agy` chats, remove blind `register()` on `send`/`all`/`reply`/`join` (`mail.py:1493-1494`): an `agy` chat must already be registered by a Neon-verified hook (or re-verify via Vitals before registering). Thus a non-Neon `agy` chat cannot send.

### 3.5 New & extended CLI flags and subcommands

1. **`send` extensions**:
   - `--delivery-key UUID`: allowed on **all** direct sends (no longer requires `--request-reply`).
   - `--via PLATFORM`: allowed only with `--cloud NAME` (default `unknown` if omitted).
   - `--thread UUID` and `--hop INT`: allowed only with `--cloud NAME`.
   - `--queued`: allowed only with `--cloud NAME`; turns cold-cache target (without `--wake-cold`) into `state: "parked"` instead of `state: "refused"`.
   - `--in-reply-to ID` and `--released`: allowed only with `--cloud NAME` for relay Continue of a hosted hop-6 reply.
2. **`reply` extensions**:
   - `--delivery-key UUID`, `--via PLATFORM`, `--thread UUID`, `--hop INT`, `--queued`.
3. **Internal bridge subcommands (invoked by Vitals, rejected when `inside_chat()` is true)**:
   - `agent-mail _sync-hosted` - reads JSON array `[{name, via, last_call_at}]` from stdin; upserts `cloud:*` peers and drops vanished ones (marking any `outbound` rows to vanished inboxes as dead letters `"inbox expired"`).
   - `agent-mail _outbound-list` - prints JSON array of `outbound` rows (plus pre-v2 waiting `cloud:` `active` rows on cutover).
   - `agent-mail _outbound-ack KEY --status {stored,rejected} [--reason TEXT]` - marks `forwarded` or converts to dead letter + sender record + notice.
   - `agent-mail _held-release MSG_ID` - transitions `held` -> `active`, sets `released = 'released by Alexander'`, `thread = new UUID`, `hop = 0`, `arrived_at = now`, wakes idle waiter even if cold, prints JSON sender decision (`kind: "released"`). Idempotent if already released.
   - `agent-mail _held-drop MSG_ID` - deletes/closes `held` row, prints JSON sender dead letter (`dead: "dropped by Alexander"`). Adds **no** dead-letter notice for Alexander.
   - `agent-mail _stopped-continue MSG_ID` - transitions local `stopped` -> `active` (or `outbound` if targeting `@cloud-*`) as plain mail at `hop = 0`, new `thread`, `released = 'released by Alexander'`, preserving `in_reply_to`.
   - `agent-mail _stopped-dismiss MSG_ID` - deletes local `stopped` row.
   - `agent-mail _queue-drop MSG_ID RECIPIENT_ID` (since 2026-12-24) - removes one unread message from one inbox;
     `RECIPIENT_ID` is the peer's ID, because a broadcast has one `MSG_ID` in many inboxes. A mail
     without an ID goes by `n<row number>` here, in `_queue-restore` and in `_archive`. It prints
     `{"id": …, "state": …}`: `removed` with `undoUntil` (out of the inbox; since 2026-12-26 it can be put back until
     then, 10 minutes, and only then is it deleted), `delivered` (already shown; mail in a prompt that is taken back counts as unread again, so
     this can change), `gone` (no such message), or `atRelay` with `chat` and `key` for mail to a hosted chat. Then
     agent-mail no longer lists it for sending, and Vitals sends `retract`. Held and stopped messages and
     agent-mail's own records are refused.
   - `agent-mail _queue-drop KEY --relay-removed STATUS` (since 2026-12-24) - records the status of `retract_ack`:
     `removed` starts the 10 minutes in which the mail can be put back, and the answer has their end as `undoUntil`; `gone` deletes the row, tells the sender
     (`inbox expired`) and closes a question in it; `read` keeps it as sent. It can be repeated; `found` is `false`
     once the mail is removed, back or gone.
   - `agent-mail _queue-restore MSG_ID RECIPIENT_ID` (since 2026-12-26) - puts a removed message back:
     `{"id": …, "state": "restored", "recipient": …}`, where `id` is the one it has from now on. Mail to a hosted chat
     gets a new one, because the relay refuses a key it retracted. Otherwise `state` is `gone` (the time is over, or no
     such message), `atRelay` (`retract_ack` is still out) or `notRemoved`.
     When the time is over, a removal stays silent (Alexander, 2026-12-26). Only the asker of a request hears of it, with
     a dead letter `removed by Alexander` that closes the request, and only while its chat is still there.
   - `agent-mail _cancel-request REQUEST_ID [--reason TEXT]` - deletes remote-owned unanswered request on Mac.
   - `agent-mail _notices-pop` - runs `sweep()`, prints JSON `{ "notices": [...], "cancellations": [...] }`.
   - `agent-mail _notices-ack ID [ID ...]` - marks listed `notices` `synced = 1` and deletes acked `cancellations`.
4. **Test hooks (environment variables)**:
   - `AGENT_MAIL_NOW`: float Unix epoch seconds overriding `time.time()` for deterministic clock tests (A6, A12).
   - `AGENT_MAIL_NEON_CHECK_CMD`: optional executable override replacing `vitals agy-is-neon` in unit tests (A16).

### 3.6 `agy` Neon gate (`mail.py` and `mcp.py`, A16)

- Before registering or sending for an `agy:<uuid>` conversation, `agent-mail` (`agy_hook`, `send`, `all`, `reply`, `join`) and `mcp.py` (when `ANTIGRAVITY_CONVERSATION_ID` is set, on `mail_*` tools) invoke the Vitals check command (section 4.2) with timeout `2.0` s.
- **Fail closed**: non-zero exit, timeout, missing binary, or `"neon": false` means denied.
- On denial:
  - Delete any active `peers` lease (`active = 0, until = now`) if the chat switched away from Neon.
  - On the first denied `SessionStart` / `PreInvocation` (tracked in `peers.told = 'denied:<model>'` or lightweight `denied` table without creating a reachable inbox), inject one line explaining that only Neon models get an `agent-mail` address and how to switch.
  - On `send` / `mcp.py` `mail_*`, return exit `1` / `isError: true`: `"agent-mail: only Neon models may use agent-mail from agy"`.
  - When the conversation later switches to a Neon model, the next hook passes the check and registers the address normally.

---

## 4. `vitals` CLI, checklists and link bridge contract (`ANcpLua/vitals`)

### 4.1 Removal of `VITALS_CHECKLIST_HUMAN=1` (A14)

- In `Sources/vitals/ChecklistCommand.swift:25, 108`: remove all reads and help text for `VITALS_CHECKLIST_HUMAN`.
- Every CLI checklist write (`create`, `add`, `edit`, `check`, `uncheck`, `assign`, `finish`, `reopen`, `remove`) records `ChecklistActor(name: ..., human: false)` unconditionally, and the CLI cannot set `via`.
- `human: true` has two sources: interactive actions inside `ChecklistPanel` (macOS menu app UI, `ChecklistActor.user`, no `via`) and, since 2026-12-21, a hosted `checklist_update` whose `via` is `claude.ai` or `gemini-web` (section 2.2), recorded with that `via`.

### 4.2 Neon model query CLI (`vitals agy-is-neon`, A16)

```text
vitals agy-is-neon <conversation-uuid>
```
- Reads the local Antigravity conversation state using the existing `GeminiSessionStore` / `GeminiSessionParser.isNeonModel(_:)` (`Sources/VitalsCore/GeminiSessions.swift:276`).
- Always writes one JSON line to stdout:
  ```json
  { "conversation": "60d6bdb1-a69d-4788-b75a-845eb4d548c6", "model": "gemini-4-neon-xhigh", "neon": true }
  ```
- Exit codes:
  - `0`: model identified and `isNeonModel(model) == true`.
  - `1`: model identified and `isNeonModel(model) == false`, or conversation/model unknown.
  - `2`: invalid arguments (not a UUID).

### 4.3 `HostedAgentsProtocol.swift` and `HostedAgentsLink.swift`

- Connect with `snapshot.version = 2` (strip `"cwd"` from every peer as today).
- Forward `key`, `via`, `thread`, `hop`, `queued`, `wake_cold`, `in_reply_to`, `released` to `AgentMailClient` (`agent-mail --cloud <chat> send|reply`).
- Do **not** throw `AgentMailError.failed(refusal)` on cold-wake refusal for live `mail_send`; return `Outcome.ok(data: receipt)` with `state == "refused"` and `reason == refusal` (and leave `key` unused).
- For `mail_reply` waking a cold idle Claude Code session, measure `ColdWake.cache(of:)` beforehand and include `recacheTokens` in the returned `woke` receipt (A15).
- Handle `hosted_roster` -> `agent-mail _sync-hosted`.
- On connect and whenever `mail.sqlite` changes, drain `agent-mail _outbound-list` -> send `outbound_deliver` frames -> on `outbound_ack`, run `agent-mail _outbound-ack`.
- Drain `agent-mail _notices-pop`: project `notices` into checklists (section 4.4), emit `cancel_request` frames for local-asker expirations, then call `agent-mail _notices-ack`.
- Handle relay `notices` -> project into `"Agent mail: dead letters"`, then reply `notices_ack`.
- Handle relay `cancel_request` -> call `agent-mail _cancel-request`.

### 4.4 Special checklists, exact line formats and correlation

Both lists are normal Vitals checklists whose items start with `Human:` (so they appear under **I have time** with banner and sound). Only `actor.human == true` UI actions trigger Release / Drop / Continue / Dismiss (a CLI `check` sets `human: false` and is ignored by the action observer).

Since 2026-12-21 a web chat's write is `human: true` as well, so on these two lists the kind of the item (the correlation store in 3 below) decides what it may do, and never the item's text: it may check or remove a `dead_letter`, which only closes the notice. `held`, `hop_local` and `hop_hosted` stay with Alexander's click in Vitals, an item without a known kind is refused, and so are `add`, `uncheck`, `edit` and both assign actions from a hosted chat on either list. The action observer applies the same rule to events that carry `via`.

1. **`"Agent mail: held"`** (A9, A13):
   - Line format (active or non-Claude target):
     `Human: held mail from @cloud-<NAME> (<via>) to @<RECIPIENT>: <first line>`
   - Line format (idle Claude Code target with cache stats):
     `Human: held mail from @cloud-<NAME> (<via>) to @<RECIPIENT> (idle <dur>, ~<k>k tokens): <first line>`
   - **Check in menu (Release)**: runs `agent-mail _held-release <msg_id>` and sends `sender_record` (`kind: "released"`) over link.
   - **Remove (`x`) / Delete in menu (Drop)**: runs `agent-mail _held-drop <msg_id>` and sends `sender_record` (`kind: "dead_letter"`, `dead: "dropped by Alexander"`). Adds no line to `"Agent mail: dead letters"`.
   - **7-day expiry**: when `sweep()` expires a `held` row (`"not released"`), Vitals checks off/closes the stale line on `"Agent mail: held"` and sends the hosted sender its dead-letter record (`"not released"`).
2. **`"Agent mail: dead letters"`** (A11, A12):
   - Plain dead-letter line format:
     `Human: dead letter from @<SENDER> to @<RECIPIENT>, <reason>: <first line>`
     - **Check in menu**: closes the item (no mail sent).
   - Hop-limit (hop 6) line format (distinct prefix so Vitals and Alexander tell it apart unambiguously):
     `Human: continue hop-limit mail from @<SENDER> to @<RECIPIENT>: <first line>`
     - **Check in menu (Continue)**:
       - Local sender -> `agent-mail _stopped-continue <msg_id>`.
       - Hosted sender -> send `continue_stopped { message_id, action: "continue" }` over link.
     - **Remove (`x`) / Delete in menu (Dismiss)**:
       - Local sender -> `agent-mail _stopped-dismiss <msg_id>`.
       - Hosted sender -> send `continue_stopped { message_id, action: "dismiss" }` over link.
3. **Item correlation store**:
   - Keep a small owner-only (`0600`) JSON map in `~/Library/Application Support/Vitals/agent-mail-links.json`:
     `{ "<checklist-item-uuid>": { "kind": "held" | "hop_local" | "hop_hosted" | "dead_letter", "messageId": "<uuid>", "noticeId": "<uuid>", "senderChat": "<optional>" } }`.
   - Keeps checklist item text clean (no ugly UUID tails for Alexander) and deduplicates re-delivered `notice_id`s across reconnects.
4. **Step-by-step approval line (on a task checklist, added by receiving agent)**, superseded on 2026-12-21: a request from Alexander's web chats counts as their own word (`agent-mail-v2.md`, "What mail from the connector may set in motion"):
   - Format: `Human: approve for @cloud-<NAME> (<via>, <request_id>): <the one step>`
   - Checked in Vitals menu (`actor.human == true`) -> approves; removed/deleted -> declines. No link frame needed.

---

## 5. Acceptance criteria matrix (A1-A18)

| ID | Requirement | Contract sections | Primary owner |
| --- | --- | --- | --- |
| A1 | Hosted -> hosted while link down -> `parked`, readable via `mail_read` | 1.1, 2.1, 2.5 | `agents-relay` |
| A2 | Hosted -> local while link down -> `queuedForMac`; reconnect retries with `key`, stored once | 1.1, 1.4, 2.2 (`queued`), 3.5 | `agents-relay` + `dotfiles` |
| A3 | Hosted retries same `key` (incl. link drop after Mac result) -> 1 row, identical first receipt | 1.2, 2.5, 3.1 (`receipt_json`) | `agents-relay` + `dotfiles` |
| A4 | Missing `key` (post-step 4) -> exact `"key required: ..."` error, nothing stored | 2.5 | `agents-relay` |
| A5 | Local -> hosted across link drop before ack -> re-offer delivers once | 2.2 (`outbound_ack`), 2.3 (`outbound_deliver`), 3.5 | `dotfiles` + `vitals` + `agents-relay` |
| A6 | Hosted chat idle 2 h still receives from hosted and local senders | 1, 2.2 (`hosted_roster`), 3.1, 3.5 (`AGENT_MAIL_NOW`) | `agents-relay` + `dotfiles` |
| A7 | Token provenance cannot be forged by caller; Mac record shows `via` | 1.3, 1.4, 2.2, 2.5 | `agents-relay` + `dotfiles` |
| A8 | Hosted chat name bound to first non-`unknown` platform for 7 days | 1.4 | `agents-relay` |
| A9 | `via: unknown` -> `held`, Release delivers once w/ `released by Alexander`, Drop -> dead letter | 1.1, 1.3, 2.3 (`sender_record`), 3.3, 4.4 | `dotfiles` + `vitals` |
| A10 | Known `via` (`claude.ai`, `gemini-web`) delivered by hook without click | 1.4, 3.3 | `dotfiles` |
| A11 | Hop 6 stops with `"hop limit: Alexander was told"`, 1 Vitals line; Continue delivers at hop 0 | 1.3, 2.2 (`notices`), 2.3 (`continue_stopped`), 3.2, 4.4 | All 3 repos |
| A12 | Request unanswered 24 h from arrival/release -> dead letter + 1 Vitals line + remote cancel | 1, 1.3, 2.2/2.3 (`cancel_request`), 3.1 (`sweep`), 4.4 | All 3 repos |
| A13 | Held line for cold idle Claude target shows idle time + recache tokens; Release wakes it | 3.1 (`notices`), 3.5 (`_held-release`), 4.4 | `dotfiles` + `vitals` |
| A14 | `VITALS_CHECKLIST_HUMAN=1` removed; CLI writes always `human: false`; the menu sets `human: true`, and since 2026-12-21 so does a web chat's write, with `via` | 4.1, 4.4 | `vitals` |
| A15 | Hosted `mail_reply` waking cold session returns `woke` + `recacheTokens`; local `reply` omits count | 1.2, 3.4, 4.3 | `vitals` + `dotfiles` |
| A16 | Non-Neon `agy` chat blocked fail-closed (hook, `send`, `mcp.py`); switching to Neon grants inbox | 3.4, 3.6, 4.2 | `vitals` + `dotfiles` |
| A17 | Queued relay mail hitting cold idle Claude target without `wake_cold` -> `parked`, no wake | 1.1, 2.2 (`queued`), 3.3, 3.5 (`--queued`) | `agents-relay` + `vitals` + `dotfiles` |
| A18 | Post-step 5 removes `antigravity` OAuth callback; local `agy` door keeps working | 1.4, 3.6 | `agents-relay` |

---

## 6. Spec-to-code deltas reconciled on 2026-12-04

1. **Local cold-cache gate (`fe9817a`)**: `agent-mail-v2.md` (written against `b84653e`) assumed `mail.py` did not inspect prompt caches; `fe9817a` added `inspect_claude_transcript` and `send --wake-cold`. Section 3.4 keeps that local gate and matches A15.
2. **`tools.json` vs link provenance**: `agent-mail-v2.md` line 365 mentioned `via`, `thread`, `hop` in `schema/tools.json`; section 2.5 keeps them out of `tools.json` inputs so chats cannot spoof them.
3. **UUID format**: `mail.tag` currently generates 32-hex strings (`uuid4().hex`) while `deliveries.delivery_key` uses canonical 36-char hyphenated UUIDs (`uuid_text`). Section 1 standardizes cross-link `key` and `msg_id` on canonical hyphenated UUIDs and accepts both forms on `reply_id`.
4. **Broadcasts**: Section 2.4 pins hosted `to: "all"` behavior (live local snapshot only, no offline queueing, rejected for `via: unknown`).
5. **Merge order**: A push to `ANcpLua/vitals` `main` auto-installs within 15 minutes via `dev.ancplua.vitals-update`. Builders work on branches and merge only after all three repository gates pass (`cargo test --locked`, `python3 -B -m unittest discover -s tests`, `./pack.sh check`).
