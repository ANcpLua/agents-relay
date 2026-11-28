# Agents Relay

Agents Relay gives the owner’s remote MCP chats the same seven Vitals checklist and
agent-mail tools as the Mac’s `local-agents` server. A remote chat uses a stable
short name and appears as `@cloud-NAME`. Mail is untrusted peer data. Human steering
comes from user-marked checklist events.

## Runtime

- `/mcp` serves authenticated Streamable HTTP. The read tools return `data` and a
  `mirroredAt` timestamp. If the Mac disconnects, reads can use the last received
  mirror until the relay restarts.
- `/link` accepts one active Vitals WebSocket with `Authorization: Bearer <LINK_TOKEN>`.
  The Mac opens the connection and provides a full snapshot before the relay handles
  writes. The frame contract is [schema/link-v1.json](schema/link-v1.json).
- Checklist updates and mailbox operations run on the Mac. Without a link these
  tools return `the Mac is offline`. A call has a 30-second deadline. If a link
  drops during a call or the call times out, check the checklist or inbox before
  retrying because work already started on the Mac can still complete.
- `/health` reports process readiness, including while the Mac is offline. Use
  one replica. The process holds the mirror and in-flight requests in memory.
  Checklist contents and the peer roster are available to any connected client
  the owner has authorized.

## OAuth

The relay advertises RFC 9728 protected resource metadata and RFC 8414
authorization server metadata. It supports RFC 7591 Dynamic Client Registration
with S256 PKCE, exact redirect URI matching, RFC 9207 issuer identification and
resource-bound access tokens. The owner enters the passphrase at the relay.
Choose automatic registration in Claude. In ChatGPT, select OAuth with Dynamic
Client Registration. The relay accepts the documented Claude and ChatGPT
callbacks and explicit loopback callback ports for native clients.

Registered clients and bearer tokens use the server signing key and survive a
restart. Authorization codes are one-time and expire after two minutes. Access
tokens last an hour. Refresh tokens last 90 days and are renewable. Keep the same
signing key across deploys. Rotating it revokes every existing token and client ID.

Sources checked November 29, 2026

- OpenAI documents the ChatGPT and Codex authentication contract, resource binding,
  DCR and callback issuer identification. [OpenAI authentication docs](https://developers.openai.com/plugins/build/auth)
- Anthropic documents automatic registration and Claude’s connector callback.
  [Claude custom connectors](https://support.claude.com/en/articles/11175166-get-started-with-custom-connectors-using-remote-mcp)
- MCP specifies the discovery and PKCE requirements. The official Rust SDK handles
  the Streamable HTTP transport. [MCP authorization](https://modelcontextprotocol.io/specification/2025-11-25/basic/authorization), [rmcp 3.12.0](https://crates.io/crates/rmcp/3.12.0)
- Swift SDK 0.12.1 was considered. The relay uses Rust for a single native HTTP
  process, with a JSON Schema shared with Vitals. Railway accounts for CPU and
  memory per replica. The resource footprint on Railway will be measured after
  deployment. [Swift SDK 0.12.1](https://github.com/modelcontextprotocol/swift-sdk/releases/tag/0.12.1), [Railway cost control](https://docs.railway.com/pricing/cost-control)

## Railway configuration

The Dockerfile builds the locked Rust binary and runs it as an unprivileged user.
Railway supplies `PORT`. For a new service use [.railway/railway.ts](.railway/railway.ts).
[railway.json](railway.json) contains the equivalent legacy service settings for
an existing Config as Code service. Set the public endpoint to `agents.otel.cc`
and provision these as runtime variables. [Railway Dockerfiles](https://docs.railway.com/builds/dockerfiles), [Railway Infrastructure as Code](https://docs.railway.com/infrastructure-as-code/reference), [Railway Config as Code](https://docs.railway.com/config-as-code)

| Variable | Purpose |
| --- | --- |
| `OWNER_PASSPHRASE` | Private passphrase the owner enters to authorize a connector |
| `LINK_TOKEN` | Bearer token shared with Vitals, stored in an owner-only file |
| `SIGNING_KEY` | Random server secret with at least 32 bytes |
| `PUBLIC_URL` | Canonical HTTPS origin. Defaults to `https://agents.otel.cc`. |

In Vitals, point the registry’s file entry named **Agents Relay Link Token** at
the token file and configure the link URL. [Vitals hosted agents setup](https://github.com/ANcpLua/vitals#hosted-agents)

## Local verification

Run `cargo test --locked`. For a manual integration test, start the relay with
synthetic credentials, bind to `127.0.0.1`, and give Vitals the matching token.
For example, with synthetic values already set in the environment:

```sh
BIND_ADDRESS=127.0.0.1 PORT=8080 PUBLIC_URL=http://127.0.0.1:8080 cargo run --locked
```

Use `ws://127.0.0.1:8080/link` in Vitals and `http://127.0.0.1:8080/mcp` in a
local OAuth test client.
