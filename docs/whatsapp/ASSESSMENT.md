# WhatsApp channel: assessment and design

Written on 2026-12-30, before the code, from reading both codebases. How to set
the channel up and run it is in [WHATSAPP.md](../WHATSAPP.md).

PyOutreach does not depend on OpenBSP. Nothing here calls it, installs it or
needs it running. What was useful was rebuilt inside PyOutreach, in Rust, and
is maintained here.

## 1. PyOutreach as it was

One Rust binary (axum, sqlx, tokio) that serves the API and runs the workers.
Postgres is the only infrastructure: it holds the data, the queues and the locks.

| Area | What exists | Where WhatsApp joins |
|---|---|---|
| Campaigns and automation | Journeys, versioned at publishing. A one-off or repeating send is a journey started by a schedule | A WhatsApp campaign is such a journey. There is no second engine |
| Sending | `outbox`: the only way a message leaves. Restrictions, consent, quiet hours, contact limits, then one send under a lease | A new route in `push::Senders`, and one more check before sending |
| Channels | Email providers, push, and one delivery webhook for everything else. `whatsapp` was already a channel name, carried by that webhook | Meta's Cloud API when the tenant has an account; the webhook otherwise, as before |
| Contacts | `customers` here, or PyCustomerHub | A conversation is linked to a customer by phone number, or by the message that started it |
| Segments | Audiences (synced or imported) and conditions on the profile | Used as they are |
| Events | `event_inbox`, idempotent on the event id. Journeys wait on `<channel>.delivered`, `.opened`, `.clicked` | Meta's reports become `whatsapp.delivered`, `whatsapp.opened`, `whatsapp.clicked`, `whatsapp.received` |
| Provider reports | Signed webhooks per tenant, processed while the provider waits | Stored first, then processed by a worker with retries, because Meta sends many at once |
| Access | API keys in the environment; the tenant comes from the key; four roles | Two new roles: `inbox` for people, `ai_agent` for software |
| Secrets | Environment variables assigned to a tenant; settings hold only their names | Used for Meta's token, app secret and verify token |
| Privacy | Export, erasure and restriction per customer; a declaration in `privacy/` | Conversations are added to each |
| Redis, queues | None | None needed, see section 5 |
| AI and MCP | None | New |

Conflicts found, and what was decided:

* **Outbox rows need a journey run.** A reply typed by a person has none. Replies
  get a queue of their own with the same lease rules, rather than invented runs.
* **Templates are free text; Meta's are approved elsewhere.** A PyOutreach
  template can now be tied to an approved Meta template and say what fills each
  variable. Journeys, versions and sandboxes work on it unchanged.
* **An unknown sender is nobody's customer.** Events need a customer id. Their
  conversation is kept without one and raises no events until it is linked.
* **Migrations only went forward.** sqlx does not allow mixing the two kinds, so
  each new migration has its undo in `migrations/down/`, run by hand and tested.

## 2. OpenBSP

Read at commits `9135820` (open-bsp-api), `b4a7205` (open-bsp-ui) and `ab865d3`
(n8n-nodes-openbsp).

| Area | What the source does |
|---|---|
| Shape | Supabase: Postgres with row-level security, about 25 Deno functions, and SQL functions holding much of the logic. React front end |
| Messaging | One dispatcher per service. Postgres queue, leases, account-wide stops when Meta says to slow down |
| WhatsApp | Text, media, templates, interactive, reactions, contacts, location; read receipts; Business-Scoped User IDs; Graph API v24.0 |
| Conversations | Conversations, messages with a status per stage, assignment to people or agents, history import |
| Templates | Copied from Meta, kept fresh by webhook, checked before sending |
| Webhooks | Verification and `X-Hub-Signature-256`. A bad signature is logged and answered with 200 |
| Campaigns | Recipients in a table, a daily messaging limit, pause on quality drops |
| Tenancy | Organizations, enforced by row-level security; tokens are kept in the database |
| Agents | Its own agent loop over several model APIs, with tools; an MCP server that can read, reply and publish |
| A2A | A comment names a file of types for it. No server or client that we found |
| Tests | Mostly SQL and Deno tests of the functions |
| Licence | API and UI: Unlicense (public domain). n8n node: MIT, © 2026 Matías Battocchia |

No OpenBSP file was copied. The MIT-licensed node was read and not used, so no
notice has to be carried. Facts about Meta's API (error codes, limits, payload
shapes) were taken from OpenBSP's source and compared with Meta's own pages
where those could be read.

## 3. What is reused

| Capability | OpenBSP | Decision here |
|---|---|---|
| Cloud API payloads and error classes | Yes | Rebuilt in `channels/meta.rs` |
| Webhook verification and signature | Yes | Rebuilt; a bad signature gets 401, as with our other webhooks |
| Conversations and assignment | Yes | Rebuilt: no groups and no internal chat |
| Service window | Yes | Rebuilt, and checked again at the moment of sending |
| Template copy and checks | Yes | Rebuilt; filled with PyOutreach's own Liquid |
| Campaign tables and runner | Yes | Not taken: journeys do this |
| Daily limit, pause on trouble | Yes | Rebuilt in the check before sending |
| Tokens in the database | Yes | Not taken: they stay in the environment |
| Row-level security | Yes | Not taken: every query names the tenant, as elsewhere here |
| Agent loop with code and SQL tools | Yes | Not taken: too much power for a marketing system. Drafts, answers within allowed topics, MCP tools, and agents of your own that can only answer ([CONNECT.md](../CONNECT.md)) |
| MCP server | Yes | Rebuilt; its tools can propose and never send |
| Other social channels, history import, limits on use | Yes | Rebuilt later: see [OPENBSP_COMPARISON.md](OPENBSP_COMPARISON.md) |
| Billing | Yes | Out of scope |

## 4. Design

```mermaid
flowchart LR
  J[Journeys and campaigns<br/>who, when, which template] --> O[Outbox<br/>consent, limits, one send]
  I[Studio inbox] --> R[Reply queue<br/>restriction, 24-hour window]
  A[AI agent through MCP] --> P[Proposal]
  P -->|a person approves| R
  P -->|a person approves| J
  O --> M[MetaCloudProvider]
  R --> M
  M --> Meta[(Meta Cloud API)]
  Meta -->|signed webhook| W[Stored items<br/>retry, dead letter]
  W --> C[Conversations]
  W --> E[Events]
  E --> J
```

The orchestration side decides who is contacted, when, on which channel and with
what words. The messaging side (`src/channels/`) sends, receives, keeps history
and deals with the provider. They meet in two places only: the outbox hands over
a rendered message, and the channel raises events.

`channels::Provider` is the contract for a two-way messaging provider: send,
upload and fetch media, mark as read, list templates, check a webhook and read
it. Meta's is the only implementation. Email and push keep their own modules;
wrapping them would add a layer and no ability. Meta has no way to fetch past
conversations, so `get_conversation` reads our own tables.

## 5. Database

Migration `0013_whatsapp.sql`, undone by `down/0013_whatsapp.sql`.

| Table | Holds |
|---|---|
| `whatsapp_accounts` | One number per tenant: ids, names of secrets, state |
| `whatsapp_templates` | Copy of Meta's templates and their approval |
| `conversations` | One per contact and number |
| `conversation_messages` | Both directions, notes, and the reply queue |
| `channel_events` | Webhook items: waiting, done, dead |
| `campaigns` | The journey made for a campaign, and whether it is paused |
| `agent_proposals` | What an agent wants to do, and who decided |

`templates` gains one nullable column. No existing row changes.

Redis was considered and left out. The queues take rows with `SKIP LOCKED`, the
rate limit is one row per number, and Meta's default ceiling is 80 messages a
second. Nothing measured says Postgres is in the way.

## 6. Order of work

1. Schema, provider, account settings.
2. Webhooks, conversations, replies, templates.
3. Outbox route, campaigns.
4. Assistant, proposals, MCP.
5. Studio pages.
6. Security review, documentation.

Each stage ends with its tests, clippy and the whole existing suite.
