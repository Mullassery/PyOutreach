# Connect: other channels, colleagues and AI agents

People write to you on more than WhatsApp, and answers can come from more than one system. PyOutreach Connect brings them into the same inbox, under the same rules.

| Who | Where they write | Who can answer |
|---|---|---|
| **Customers** | [WhatsApp](WHATSAPP.md), Instagram, TikTok, a chat on your website | A person, Claude, or an AI agent of yours |
| **Colleagues** | Slack, Microsoft Teams | A person, or an AI agent of yours, such as one that knows how the last data sync went |
| **AI agents of others** | MCP or A2A | They read, propose, and ask your agents. They never write to a customer |

**State: alpha.** Everything is tested against stand-ins that answer the way each service documents. None of it has met the real Slack, Teams, Instagram, TikTok, or a real agent platform. Try it with a test account first.

Everything here is in the Studio under **Connect**, and in the API.

## Channels

Add a channel, then enter the address it shows (`webhook_path`) at the other side. Secrets stay in the server's environment, assigned to the tenant as [for WhatsApp](WHATSAPP.md#2-on-the-server); here you only name them.

```bash
curl -X POST https://outreach.example/v1/channels/accounts -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"channel": "slack", "name": "Company Slack", "address": "T024BE7LD",
       "token_env": "PYOUTREACH_SECRET_SLACK_BOT", "secret_env": "PYOUTREACH_SECRET_SLACK_SIGNING"}'
```

| `channel` | `address` | It also needs |
|---|---|---|
| `web_chat` | A name of your own | Nothing. `"anonymous": true` lets visitors write who have not signed in |
| `slack` | Workspace ID | `token_env`: the bot token. `secret_env`: the signing secret |
| `teams` | App ID | `secret_env`: the client secret. `microsoft_tenant`: the ID of your own Microsoft tenant |
| `instagram` | Account ID | `token_env`: the access token. `secret_env`: the app secret. `verify_token_env` |
| `tiktok` | Business account ID | `token_env`: the first refresh token. `secret_env`: the app secret. `app_id`. TikTok's token changes, so the current one is stored, encrypted with `PYOUTREACH_VAULT_KEY` |

All take `messages_per_minute`, `keep_days` and `assistant` (see [Answers without a person](#answers-without-a-person)).

- **Slack**: in the app's settings, turn on event subscriptions with the address, and subscribe to `message.im` and `app_mention`. The bot needs `chat:write`, `im:history`, `app_mentions:read`, and `users:read.email` to recognise colleagues by their work address.
- **Teams**: enter the address as the messaging endpoint of an Azure bot. Only people of your own Microsoft tenant are heard.
- **TikTok** carries text only here. Files that come in on other channels are named in the conversation, not kept.

### Chat on your website

```js
import { PyOutreachChat } from "pyoutreach-web";
const chat = new PyOutreachChat({ url: "https://outreach.example", account: "<account id>", getToken, onMessages });
chat.start();
await chat.send("Where is my order?");
```

`getToken` returns the same one-hour token [as for push](PUSH.md), and says who the customer is. Without it, and with `anonymous` on, the visitor gets an identity of their own in that browser. You draw the window yourself; [sdks/web](../sdks/web) has the types.

## Three kinds of identity

They are kept apart on purpose. A colleague is never a customer, and an agent is neither.

- **Customers** belong to [PyCustomerHub](INTEGRATIONS.md#pycustomerhub), or to PyOutreach's own `customers` without it. Somebody who writes stays unlinked until they are recognised or a person links them.
- **Colleagues** are entered with `PUT /v1/employees/:id`. On Slack, somebody whose profile has the same work address is linked by itself. On Teams an administrator links them. Conversations with colleagues never reach customers' reports, journeys or PyCustomerHub.
- **Agents** are who their API key says.

A key with the role `helpdesk` sees colleagues' conversations and no customers. The role `inbox` sees customers and no colleagues.

## Agents

Register an agent once, and PyOutreach can ask it questions, whatever it was built with:

```bash
curl -X PUT https://outreach.example/v1/agents/orders -H "Authorization: Bearer $KEY" -H "Content-Type: application/json" \
  -d '{"name": "Order help", "protocol": "a2a", "url": "https://agents.example/orders",
       "secret_env": "PYOUTREACH_SECRET_ORDER_AGENT", "parties": ["customer"], "may_answer": true}'
```

| `protocol` | For | `config` |
|---|---|---|
| `a2a` | Any Agent2Agent server, version 1.0 or 0.3. Read from its agent card | |
| `mcp` | A tool of an MCP server | `tool`; `argument`, the name of the one that takes the question; `arguments`, fixed ones |
| `langgraph` | A LangGraph server | `assistant_id` |
| `crewai` | A deployed crew | `input`, the name of the one that takes the question; `inputs`, fixed ones |
| `chat_completions` | Anything that offers `/chat/completions`, OpenBSP's agents included | `model`, `instructions` |
| `http` | Your own server | |
| `lookup` | [Answers read from another product](#answers-from-other-products), with no AI at all | `lookups` |

AutoGen has no web interface of its own: put `a2a` or `http` in front of it. For all, `deadline_seconds` says how long an answer may take (120).

| Setting | Default | |
|---|---|---|
| `parties` | nobody | Whose questions it may see: `customer`, `employee` |
| `may_answer` | no | Its answers may go out without a person. Otherwise each is a draft |
| `sees_history` | no | It also gets the last messages, not only the question |
| `open_to_agents` | no | Other agents may ask it through PyOutreach |

An agent gets the question and the facts you allow, never a phone number, a name or an id of the customer. It can only answer: it reaches no customer, consent or CRM through this. Agents on your own network, or without https, need `PYOUTREACH_PRIVATE_AGENTS=1`.

**The `http` protocol** is one call, `POST <url>` with an `Idempotency-Key`:

```json
{"task_id": "...", "question": "Where is my order?", "context": {}, "note": "..."}
```

Answer `{"answer": "..."}`, or `{"needs_person": true, "reason": "..."}`. If it takes longer, answer 202, and PyOutreach asks `GET <url>/<task_id>` until it is done.

Every question is a task you can look at: `GET /v1/agent-tasks`. It is stored before the agent is asked, tried again when the agent is away, and given to a person after its deadline.

### Answers from other products

"Did last night's customer sync work?" needs no AI. A `lookup` agent reads one fixed address of a product's API and fills in a sentence:

```json
{"name": "Data team", "protocol": "lookup", "url": "https://etl.example", "secret_env": "PYOUTREACH_SECRET_ETL",
 "parties": ["employee"], "may_answer": true,
 "config": {"lookups": [{
   "words": ["sync"], "values": {"customer": "to_pyoutreach"},
   "get": "/api/v1/transport/deliveries?sync_job={value}&limit=1",
   "answer": "The last {{ name }} sync wrote {{ data[0].rows_synced }} rows and ended as {{ data[0].status }}."}]}}
```

`answer` is Liquid with `data`, what the product answered, and `name`, what the person called it. It only reads, and only for colleagues, staff and their agents.

## Answers without a person

Off until you turn it on, for each channel, in `assistant.auto`:

```json
"assistant": {"key_env": "PYOUTREACH_SECRET_CLAUDE", "instructions": "We sell tea. We open at 9 on weekdays.",
  "auto": {"topics": ["opening hours", "delivery times"], "facts": {"plan": ["core/account@1.0", "plan"]}}}
```

| Setting | Default | |
|---|---|---|
| `topics` | none | What may be answered. Everything else becomes a draft, and the conversation waits for a person |
| `agent` | none | A registered agent that is asked instead of Claude. Then `key_env` is not needed |
| `facts` | none | What it may know about the person: a name, and where that is in the profile |
| `answers_a_day` | 10 | After that a person has to look |
| `wait_seconds` | 8 | People often write one thing in several messages |
| `notice` | says that it is automatic | Put before the first answer of the day |
| `strangers` | no | On Slack and Teams, also answer people who are not linked to an employee |

It never answers somebody with a restriction, never outside WhatsApp's 24-hour window, and never when they ask for a person. An answer to a customer that touches prices or money, or that names a link you did not give, is held back for a person. Nothing it writes can change consent, an order or the CRM: all it can do is propose text.

## Agents that come to you

Give an agent a key with the role `ai_agent`.

| | |
|---|---|
| MCP | `POST /v1/mcp`. [The tools](WHATSAPP.md#ai-agents), and `list_agents`, `ask_agent`, `get_agent_task` |
| A2A | The card is at `/.well-known/agent-card.json`, the server at `POST /v1/a2a`. A data part `{"tool", "arguments"}` uses the same tools. Text with `metadata.agent` asks a registered agent. Set `PYOUTREACH_PUBLIC_URL` |

Neither can send or approve. A key with only the permission `engagement.read` cannot even propose.

Agents may ask each other through PyOutreach three steps deep, so two of them cannot keep each other busy.

## What is used, and limits

`GET /v1/usage` counts messages, looks by Claude (`assistant`) and questions to agents (`agent_tasks`) by month. To stop at a number:

```sh
PYOUTREACH_MONTHLY_LIMITS='{"*": {"messages": 10000, "assistant": 500, "agent_tasks": 1000}}'
```

`*` is every tenant; a tenant's id sets its own. Past the limit, messages of journeys and campaigns wait an hour at a time, replies are refused with that reason, and questions go to a person.

## The API

| | |
|---|---|
| `GET`, `POST /v1/channels/accounts`, `GET`, `PUT`, `DELETE /:id` | Channels |
| `POST /v1/channels/accounts/:id/check` | Asks the other side whether it works |
| `PUT /v1/channels/accounts/:id/people/:person` | `{"employee_id"}`: who somebody on Slack or Teams is; `null` unlinks |
| `GET /v1/employees`, `PUT`, `DELETE /:id` | `{"name", "email", "active"}`. Deleting erases their conversations too |
| `GET /v1/employees/links` | People on Slack and Teams, and who they are |
| `GET /v1/agents`, `GET`, `PUT`, `DELETE /:key` | Agents |
| `POST /v1/agents/:key/check`, `/ask` | Whether it works; try it with `{"question"}`. The answer goes nowhere else |
| `GET /v1/agent-tasks`, `GET /:id`, `POST /:id/cancel` | Every question, its state and its answer |
| `GET /v1/usage` | By month |

## What is tested

`tests/connect.rs`, on real Postgres.

| Area | Tested | How | Not tested |
|---|---|---|---|
| Who may see and do what | **Well** | Every role and another tenant's key; customers, colleagues and agents kept apart | No known gap |
| Tasks: repeats, outages, deadlines, loops | **Well** | An agent that is slow, away, or answers twice | No known gap |
| Web chat | **Partly** | The server fully; the SDK in a simulated browser | A real browser |
| Slack, Teams, Instagram, TikTok | **Partly** | Stand-ins that sign and answer as documented | The services themselves |
| A2A, MCP, LangGraph, CrewAI, chat completions | **Partly** | Stand-ins that speak each protocol | The platforms themselves |
| Studio pages | **Partly** | By hand in one desktop browser | Automated tests; phones |

Last checked: 2026-12-30.
