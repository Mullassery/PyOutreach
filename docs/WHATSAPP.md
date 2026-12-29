# WhatsApp

PyOutreach sends and receives WhatsApp messages through Meta's official Cloud API: journeys and campaigns with approved templates, an inbox for your team, and drafts by AI agents that a person approves.

**State: alpha.** It is built and tested against a stand-in that answers the way Meta documents. It has not been run against Meta itself, because that needs a business account. Try it with a test number first. What is tested and what is not is [at the end](#what-is-tested).

It needs nothing beyond PyOutreach and Postgres. The design, and what was learned from OpenBSP, is in [whatsapp/ASSESSMENT.md](whatsapp/ASSESSMENT.md).

## Set it up

### 1. At Meta

1. In the [Meta developer dashboard](https://developers.facebook.com/apps), make a business app and add the WhatsApp product. Meta gives you a test number, or you add your own.
2. Note the **phone number ID** and the **WhatsApp Business Account ID**.
3. In the Business settings, make a system user with access to the app and the WhatsApp account, and create a token for it with `whatsapp_business_messaging` and `whatsapp_business_management`. The dashboard's temporary token lasts a day.
4. Note the **app secret**, under the app's basic settings.
5. Write your templates in WhatsApp Manager and wait for their approval.

### 2. On the server

Secrets stay in the environment, on the API and the workers alike. The database, the API and the Studio only know their names.

```sh
PYOUTREACH_SECRET_WA_TOKEN=...      # the system user's token
PYOUTREACH_SECRET_WA_APP=...        # the app secret; it proves that a webhook is Meta's
PYOUTREACH_SECRET_WA_VERIFY=...     # any long random text of your own
PYOUTREACH_TENANT_SECRETS='{"<tenant id>": ["WA_TOKEN", "WA_APP", "WA_VERIFY"]}'
```

The server must be reachable by Meta over HTTPS. Restart it, then connect the number in the Studio under **WhatsApp**, or:

```python
outreach.set_whatsapp("<phone number id>", "<account id>",
    token_env="PYOUTREACH_SECRET_WA_TOKEN",
    app_secret_env="PYOUTREACH_SECRET_WA_APP",
    verify_token_env="PYOUTREACH_SECRET_WA_VERIFY",
    country_code="49")
```

The answer says `connected`, or what is wrong. A tenant has one number, and a number belongs to one tenant.

| Setting | Default | |
|---|---|---|
| `phone_path` | `["core/contact@1.0", "phone"]` | Where the number is in the customer's profile |
| `country_code` | none | Completes numbers written without one |
| `messages_per_minute` | 600 | Shared by journeys, campaigns and replies |
| `stop_words` | `stop`, `unsubscribe` | A message with only one of these ends marketing |
| `read_receipts` | off | Tell people that their message was read |
| `keep_days` | for ever | Older messages are deleted |
| `assistant` | off | See [The assistant](#the-assistant) |

### 3. The webhook

In the Meta app, under WhatsApp, Configuration, enter:

- **Callback URL**: `https://<your server>/v1/webhooks/whatsapp/<tenant id>`
- **Verify token**: the text in `PYOUTREACH_SECRET_WA_VERIFY`

Subscribe to `messages`, `message_template_status_update`, `message_template_quality_update`, `template_category_update`, `phone_number_quality_update`, `account_update` and `user_preferences`.

### 4. Templates

Fetch them under **WhatsApp**, Templates. Connect one to say what fills each variable, in Liquid. It then has a key, and journeys and campaigns use it like any template:

```python
outreach.sync_whatsapp_templates()
outreach.connect_whatsapp_template("spring", "spring_sale", "en_US",
    body={"1": "{{ customer.first_name | default: 'there' }}"})
```

Customers get the template in their own language if Meta approved one, else in the one you connected.

## Docker

The [Dockerfile](../Dockerfile) builds the server from source, and [compose.yaml](../compose.yaml) runs it with Postgres. Put the settings in a file named `.env` beside it, which git ignores:

```sh
POSTGRES_PASSWORD=...
PYOUTREACH_API_KEYS={"<long random key>": {"name": "ops", "tenant_id": "<uuid>", "role": "admin"}}
PYOUTREACH_TENANT_SECRETS={"<uuid>": ["WA_TOKEN", "WA_APP", "WA_VERIFY"]}
PYOUTREACH_SECRET_WA_TOKEN=...
PYOUTREACH_SECRET_WA_APP=...
PYOUTREACH_SECRET_WA_VERIFY=...
```

```bash
docker compose up --build
```

It listens on port 8088 of this machine only. Put a proxy with a certificate in front of it. These two files have not been built in an automated test.

## How a message goes out

```mermaid
flowchart TB
  C[Campaign: audience, segment, template, start] --> J[Journey with a schedule]
  J -->|one run per person| X[Execution]
  X -->|same transaction| O[Outbox message]
  O --> G{Restriction, consent,<br/>limits, quiet hours}
  G -->|no| S[suppressed, with the reason]
  G -->|yes| W{Paused? On hold? Stopped marketing?<br/>Template approved? 24-hour window?<br/>Daily limit? Rate?}
  W -->|not now| O
  W -->|never| S
  W -->|yes| M[Marked sending, then one call to Meta]
  M -->|accepted| T[sent]
  M -->|refused| F[failed, with Meta's reason]
  M -->|busy, or token refused| O
  M -->|no answer| U[unknown: never sent again]
  T --> R[Meta's reports: delivered, read, failed]
  U --> R
  R --> E[Events for journeys and reports]
```

- **Once each.** A campaign is a journey, so a person enters it once, and a message is created in the same transaction. Creating a campaign with the same `Idempotency-Key` again gives the first one. A message Meta never answered is not repeated; if Meta reports on it later, its state is put right.
- **Windows.** Free text goes only to someone who wrote within 24 hours. Otherwise the message needs an approved template.
- **Consent.** Marketing needs the person's agreement for WhatsApp. A stop word, the switch in WhatsApp, or Meta saying that they stopped, ends it. Turning the switch back on in WhatsApp is not taken as consent; they have to agree to you again.
- **Categories.** If Meta counts a template as marketing, a step that uses it must be marketing too. This is checked when publishing and again when sending.
- **Trouble.** A refused token or a rate limit holds all messages of the number, and loses none for 24 hours. When Meta flags or restricts the number, running campaigns pause and wait for you.

## Conversations

Every message, both ways, is in the inbox with its state. A new sender is linked to the one customer with that number. If nobody or several have it, the conversation stays unlinked until someone links it, and starts no journeys. WhatsApp can hide a number; then the person is known by the id Meta gives instead.

A reply is queued, sent in order, and checked again just before it goes. Journeys can start from or wait for these events:

| Event | Data |
|---|---|
| `whatsapp.received` | `conversation_id`, `kind`, `text`, and `in_reply_to` for an answer to a journey's message |
| `whatsapp.clicked` | `message_id`, `journey_id`, `node_id`, `button` |
| `whatsapp.delivered`, `whatsapp.opened`, `whatsapp.failed` | `message_id`, `journey_id`, `node_id` |
| `whatsapp.unsubscribed` | `source` |

Files are not stored. They are fetched from Meta when someone opens them, and Meta deletes them after a time.

## AI agents

An agent uses a key with the role `ai_agent` and the MCP server at `POST /v1/mcp`. The role can reach nothing else.

| Tool | |
|---|---|
| `list_conversations`, `get_conversation` | Without phone numbers, and without people whose data may not be shared |
| `list_templates`, `list_campaigns`, `campaign_report`, `channel_status` | |
| `describe_conversation`, `request_handover` | Save a summary and intent; ask for a person |
| `propose_reply`, `propose_campaign` | Leave a draft for a person |

**No tool sends or approves.** An `inbox` or `admin` key approves a reply; only an `admin` key approves a campaign. The rules above are applied again at that moment. Text written by customers is marked as information, not instructions, but the safeguard is that an agent has no way to send.

### The assistant

Optional, and off until you set it up. "Suggest an answer" sends the last 40 messages of that conversation to Anthropic's Claude, without name or number, and saves a summary, the intent and a draft. It needs `PYOUTREACH_SECRET_<NAME>` with a Claude API key, assigned to the tenant:

```json
"assistant": {"key_env": "PYOUTREACH_SECRET_CLAUDE", "instructions": "We sell tea. Be brief."}
```

The default model, `claude-opus-5-6`, needs an Anthropic account with 30-day data retention; set `model` to use another. If Claude declines, Anthropic's server-side fallback tries another of its models. Nothing is sent for someone with an `all` or `third_party_sharing` restriction.

## Roles

| | `admin` | `inbox` | `read_only`, `designer` | `ai_agent` |
|---|---|---|---|---|
| Read conversations and campaigns | Yes | Yes | Yes | Through MCP |
| Answer, assign, close, decide on replies | Yes | Yes | No | No |
| Set up the number and templates | Yes | No | No | No |
| Run, pause or approve campaigns | Yes | No | No | No |

`read_only` and `designer` keys can read conversations, as they can read customers.

## Running it

- **Update**: back up, then start the new version; it applies `0013_whatsapp.sql`. It adds tables, one empty column on `templates`, and an index on `customers`, which blocks writes to that table while it is built.
- **Undo**: `migrations/down/0013_whatsapp.sql` says how. It deletes conversations and campaign records.
- **Workers**: `whatsapp-reports`, `replies` and `whatsapp-upkeep` run in every worker process. Start more processes for more throughput; they share the work.
- **Watch** `pyoutreach_channel_events{status="dead"}` and `pyoutreach_whatsapp_accounts_in_error`; both should be 0. A webhook item that fails 8 times is `dead`: see it under **WhatsApp**, Events, and try it again there.
- **Token expired or changed**: replace the environment variable, restart, and press Check now. Messages wait meanwhile.
- **Another API version**: `PYOUTREACH_META_API_VERSION`.

## Security

| | |
|---|---|
| Credentials | Only in the environment, each assigned to a tenant. Never in the database, the API, the Studio or the log; if Meta repeats the token in an error, it is cut out. They are not encrypted by PyOutreach: use your platform's secret store |
| Webhooks | Checked with the app secret over the exact body before anything is read. Unknown tenants and wrong signatures get the same answer |
| Isolation | The tenant comes from the key, and every query names it. Items about another account or number are dropped |
| Files | The token goes only to Meta's own addresses. Files are served as downloads, so nothing a stranger sends runs in the browser |
| Audit | Settings, templates, replies, handovers, campaigns and approvals are in the audit log, without message text |
| Privacy | Conversations are part of access requests, merges and erasure. Handled webhook items lose their contents at once |

## Known limits

- One number per tenant. Meta's Embedded Signup is not built: you enter the ids yourself.
- Templates are written at Meta, not here. Carousels, and location or other rare headers, are not supported.
- A customer whose number is stored without a country code gets messages if `country_code` is set, but their own messages are not linked by themselves.
- With consent kept only in PyCustomerHub, journeys work, but a person cannot send a marketing template from the inbox.
- Messages held by a paused campaign expire after 24 hours, like any message.
- The daily limit is counted here up to 10,000 people. Beyond that Meta refuses, and the messages wait.
- What a campaign "check" counts is before segment and consent.
- SMS still goes through the delivery webhook. Telegram is not built.
- Two fields are taken from OpenBSP's source rather than from a page of Meta's we could confirm: the reference that comes back with a report, and the shape of button answers.

## What is tested

`tests/whatsapp.rs`, on real Postgres with a local stand-in for Meta and for Claude. No real message is ever sent.

| Area | Tested | How | Not tested |
|---|---|---|---|
| Consent, stop words, windows, limits | **Well** | Every rule, for journeys and for replies | No known gap |
| Tenants and roles | **Well** | Another tenant's key on every kind of conversation call; each role on what it may not do | No known gap |
| Campaigns, once per person | **Well** | Three workers and three identical requests at once | Many thousands of people |
| Webhook storage, repeats, retry, dead letter | **Well** | Twelve deliveries and four workers at once; reports out of order; items that keep failing | No known gap |
| Undoing the migration | **Well** | Down and up again with data | No known gap |
| Sending, templates and files at Meta | **Partly** | The stand-in, with accepted, refused, busy and missing answers | Meta itself |
| Assistant and MCP | **Partly** | The stand-in, with refusals and cut-off answers; every kind of proposal | Claude itself, and how good its drafts are |
| Studio pages | **Partly** | By hand in one desktop browser | Automated tests; phones |
| Docker files | **No** | | |

Last checked: 2026-12-30.
