# API

Send `Authorization: Bearer <key>`. Keys have at least 16 characters. Each key belongs to one tenant and has a role:

| Role | May |
|---|---|
| `admin` | Everything |
| `ingest` | Send events, audience changes, products and customers' topic choices |
| `designer` | Read everything, and build emails in the Email Studio. Brands, approving and publishing stay with admins |
| `read_only` | Only `GET` |
| `inbox` | Read everything, answer and assign customers' conversations, and decide on agents' drafted replies |
| `helpdesk` | Read and answer colleagues' conversations on Slack and Teams, and nothing about customers |
| `ai_agent` | Only `POST /v1/mcp`, `POST /v1/a2a` and `GET /v1/me` |

Instead of a role, a key can have `"permissions"`. None includes another, except that `engagement.admin` may do everything:

| Permission | May |
|---|---|
| `engagement.read` | Read everything, also through `/v1/mcp`. It cannot start, send or change anything |
| `engagement.execute` | Write to people: campaigns, conversations, runs, resending, events and `POST /v1/journeys/:id/trigger`, and propose through `/v1/mcp`. It cannot change consent, preferences, suppressions or settings, nor approve an agent's proposal |
| `engagement.admin` | Everything, like the role `admin` |

Every message is still checked against consent, opt-outs, quiet hours and limits, whatever the key may do.

`GET /v1/me` says who a key is. Errors are `{"error": "..."}`. Times are RFC 3339.

**In the shared format.** Every route below that takes an API key is also under `/api/v1/engagement/`, without the `/v1`: `/api/v1/engagement/campaigns` is `/v1/campaigns`, and `/api/v1/engagement/messages` is `/v1/message-outcomes`. Answers are `{"success", "data", "meta": {"request_id", "tenant_id", "api_version"}, "error": {"code", "message", "details"}}`, as in all four products ([contracts](../schemas/shared/README.md)). There, a POST with an `Idempotency-Key` runs once in a day and gives the first answer again, and a key may ask `PYOUTREACH_RATE_LIMIT_PER_MINUTE` times a minute (1200; 0 is no limit).

To work inside a sandbox, add `X-Sandbox: <id>` or `?sandbox=<id>` to any call.

## Journeys

| | |
|---|---|
| `GET`, `POST /v1/journeys` | List, or create with `{"name", "graph"}`. `?archived=true` lists the archived and archiving ones instead |
| `GET /v1/journeys/:id` | One journey with its draft |
| `PUT /v1/journeys/:id/draft` | `{"graph", "expected_revision"}`. 409 if someone else saved first |
| `POST /v1/journeys/validate` | Check a graph without saving it |
| `POST /v1/journeys/:id/publish`, `/unpublish` | Customers already inside finish on the version they started |
| `POST /v1/journeys/:id/duplicate` | `{"name"}` |
| `GET /v1/journeys/:id/versions` | Published versions, which never change |
| `POST /v1/journeys/:id/trigger` | `{"customer_id", "entry_key", "vars"}`. The same `entry_key` enters once |
| `POST`, `DELETE /v1/journeys/:id/hook` | Make, or remove, the journey's own secret address. Making a new one stops the old one |
| `GET /v1/journeys/:id/schedule` | For a scheduled journey: `next_run_at`, a run under way, `last_run_at`, and how many it has `entered` |
| `POST /v1/hooks/:token` | No key: the secret is in the address. Starts the journey for the customer named in the JSON body. Send `Idempotency-Key` so a retry enters once; without it, the same body twice enters once |

### The graph

```json
{
  "trigger": {"kind": "event", "event_type": "appointment.booked", "key": ["appointment_id"]},
  "reentry": {"mode": "after_exit", "cooldown_seconds": 86400},
  "entry_limit": {"max_entries": 5000, "window_seconds": 3600},
  "entry": "first",
  "nodes": []
}
```

| Trigger | |
|---|---|
| `event` | `event_type`, and optionally a `condition`. With `key`, each value in the event gets its own run, and waits only react to events with the same value. With `max_event_age_hours` (1 to 8784), an event that happened longer ago, as when data comes in late or history is loaded, is recorded but starts nothing (`not_eligible`, saying how old it was) |
| `audience_entered` | `audience_id` |
| `api` | Only the trigger call |
| `webhook` | Any system posting to the journey's address. `customer_path` says where the customer's id is in the body, by default `["customer_id"]`. The body is the journey's `event` |
| `schedule` | `audience_id`, or `"everyone": true` for every customer kept here. `start` is the first run; `every` and `unit` (`hours`, `days`, `weeks`, `months`) repeat it, at most hourly, until `until` |
| `journey_finished` | `journey_id`, and optionally `status`: `completed`, `exited` or `failed`. Starts when a customer finishes that journey |

A schedule starts everyone in pages of 500, and runs missed while the server was down become one run. `everyone` means the customers kept in PyOutreach: with PyCustomerHub, use an audience. Journeys that start one another as they finish stop after 20 in a row.

`reentry.mode` is `once`, `after_exit` (the default) or `always`. Entries beyond `entry_limit` are held in quarantine for review.

| Node `kind` | Fields |
|---|---|
| `delay` | A wait (below), `next` |
| `condition` | `condition`, `if_true`, `if_false` |
| `split` | `branches: [{"weight", "next"}]`. A customer always takes the same branch |
| `wait_for_event` | `branches: [{"event_type", "condition"?, "next"}]`, `timeout_seconds`, `on_timeout` |
| `message` | `channel` (`email`, `push`, `sms`, `whatsapp`), `template`, `purpose`, `topic`, `next`. To go on only once it got somewhere: `wait_for`, `within`, `on_timeout` (below) |
| `digest` | `event_type`, `window` (a wait), `max` (default 100), `next`. Collects the customer's events of that type, then goes on once with them in `vars.digest` |
| `webhook` | `url`, `method` (`POST`, `PUT`, `PATCH`), `headers`, `body`, `signing_secret`, `save_as`, `on_failure`, `next` |
| `end` | |
| `exit` | `reason` |

#### Time between steps

Any step can have a `wait`, which passes before it runs. A `delay` step is a wait on its own. A wait is one of:

```json
{"amount": 2, "unit": "days"}
{"amount": 1, "unit": "days", "at": "09:00", "weekdays": ["mon", "tue", "wed", "thu", "fri"]}
{"until": "event.appointment_at", "offset": -1, "unit": "days"}
{"until": "customer.renewal_date", "offset": -7, "unit": "days", "at": "10:00", "timezone": "Europe/Berlin"}
```

`unit` is `minutes`, `hours`, `days`, `weeks` or `months`; `seconds` also works. `at` and `weekdays` are in the customer's time zone, from `timezone` in their profile, then the wait's `timezone`, then UTC. `until` names a time in `event.`, `customer.` or `vars.`; when it is empty or not a time, the step goes on at once and its history says why. A wait is at most 400 days.

#### Sending when each customer reacts

```json
{"amount": 2, "unit": "days", "best_time": {"within_hours": 24, "avoid_hours": [22, 23, 0, 1, 2, 3, 4, 5, 6], "days": "weekdays"}}
```

With `best_time`, the wait works out its planned time as usual, then moves it to the hour, up to `within_hours` (1 to 168, default 24) later, at which this customer has opened, clicked and answered our messages most, in their time zone. A click or an answer counts twice an open. `goal` says what the message is for: with `read`, `click` or `reply`, that counts four times and the rest once (`any` is the default). What happened on another channel than the step's counts half. Their own history (180 days) is blended with everyone's: everyone's pattern counts as 8 engagements, so one open does not decide, and someone with no history gets everyone's best hour. With no history at all, the planned time stays. Opens and clicks of email within two minutes of sending, or marked by the provider as machine opens (`machine_open` or `is_machine_open` true in the event), are left out, as mail scanners. `avoid_hours` are never picked, nor quiet hours for marketing, and `weekdays` still apply. A WhatsApp message in free text goes at least ten minutes before the 24 hours after the customer's last message end. Campaigns take `best_time` and `timezone` too.

Weekdays (Monday to Friday) and weekends (Saturday and Sunday, where the customer is) are learned apart: someone who reads at 8 on weekdays may read at 11 on Sundays, and each candidate hour is judged by its own kind of day. While a kind of day has little data, it leans on the every-day pattern, and the customer's engagements on the other kind count half. `days` is `any` (the default), `weekdays` or `weekends`: only those days are picked. If none falls within `within_hours`, the first allowed day after it is used, at its best hour, so a Monday plan with `"days": "weekends"` goes out that Saturday. It cannot be combined with `at`, and is for the wait before a step or a `delay`, not for `within` or a digest's window. The step's history shows the planned and chosen times and what they came from. Customers who restricted analytics or profiling get everyone's pattern.

`GET /v1/customers/:id/best-time` shows the hours learned for one customer (`own`, `everyone`, `shares` over all days, and the same under `weekday` and `weekend`), and when a best-time wait starting now would send. Takes `timezone`, `within_hours`, `days`, `goal` and `channel`.

#### Going on once a message got somewhere

```json
{"id": "invite", "kind": "message", "channel": "email", "template": "invite",
 "wait_for": "opened", "within": {"amount": 3, "unit": "days"}, "on_timeout": "reminder", "next": "thanks"}
```

`wait_for` is `sent`, `delivered`, `opened` or `clicked`. A click counts as an open, and either as delivery. A message that is not sent at all (no consent, a restriction, a limit, an error) takes `on_timeout` at once. `delivered` needs your provider's [delivery reports](INTEGRATIONS.md#email-providers-reports).

- `ignore_scanner_opens: true` leaves out opens within two minutes of sending, or marked as machine opens. Mail privacy features open every message as it arrives, which would send everyone down the "opened" way.
- `late_minutes` (0 to 1440): opens and clicks reported up to this long after `within` ends still count, if they happened in time. The `on_timeout` way waits that much longer; an open that arrives in time still goes on at once. `wait_for_event` takes `late_minutes` too, for events that happened before its timeout.

Without `late_minutes`, an event counts only if it arrived in time, so the outcome never depends on when a worker ran.

#### Asking later whether a message was opened

A condition step can ask what became of a message an earlier step of the same run sent:

```json
{"id": "check", "kind": "condition",
 "condition": {"engaged": {"step": "welcome", "reached": "opened", "ignore_scanner_opens": true}},
 "if_true": "tips", "if_false": "resend"}
```

`reached` is `sent`, `delivered`, `opened` or `clicked`; a click counts as an open. It looks at the message the step sent last in this run, and the events received by now. It combines with any other condition (`all`, `any`, `not`), and only works in condition steps: a trigger or event wait cannot ask it, and `step` must be a message step of the journey. The step's history shows the answer.

#### Calling another system

`url`, header values and strings in `body` may use Liquid, with `customer`, `event`, `vars` and `journey`. Without a `body`, the customer id, event and variables are sent. Each call carries `Idempotency-Key: <execution>:<step>`, the same on a retry. With `signing_secret: "CRM"`, the body is signed with `PYOUTREACH_SECRET_CRM` in `X-PyOutreach-Signature: t=<unix time>,v1=<hex HMAC-SHA256 of "t.body">`. The name must be assigned to the tenant in `PYOUTREACH_TENANT_SECRETS`.

A JSON answer of up to 64 KB is kept in `vars.<save_as>`, for conditions and templates after it. Timeouts (15 seconds), 408, 429 and 5xx are retried with backoff; other answers, and running out of retries, take `on_failure`, or fail the run without it. Only public addresses are called, unless `PYOUTREACH_PRIVATE_WEBHOOKS=1`. A customer with an `all` or `third_party_sharing` restriction is not sent, and takes `on_failure` (or `next`).

A message's `purpose` is `marketing` (the default) or `transactional`. Transactional messages, such as receipts, need no marketing consent and do not count against contact limits. **Marking marketing as transactional sends it to people who refused it.**

Conditions are `{"all": [...]}`, `{"any": [...]}`, `{"not": ...}`, `{"in_audience": {"audience_id"}}`, `{"engaged": {"step", "reached", "ignore_scanner_opens"}}` (above), or:

```json
{"compare": {"source": "profile", "path": ["core/person@1.0", "country"], "op": "eq", "value": "IN"}}
```

`source` is `profile`, `event` or `vars`. `op` is `eq`, `ne`, `gt`, `gte`, `lt`, `lte`, `contains`, `starts_with`, `in`, `exists`, `not_exists`, `before` or `after`. The last two take a time or `{"now_offset_seconds": -86400}`.

## Executions

| | |
|---|---|
| `GET /v1/executions` | Filter by `journey_id`, `customer_id`, `status`, `limit`. `archived=true` lists archived runs |
| `GET /v1/executions/:id` | Every step with the values it compared, every message with its exact content and why it was not sent, every push device. An archived run has `archived_at` and its messages no content |
| `POST /v1/executions/:id/:action` | `pause`, `resume`, `cancel` or `retry` |

A message is `queued`, `sending`, `sent`, `suppressed` (consent, restriction or limit), `failed`, `expired`, `cancelled`, or `unknown`: the provider never answered, so it may or may not have arrived.

## Events

```http
POST /v1/events
X-Batch-Id: nightly-2026-12-11

{"event_id": "8b0c9a54-54c5-4a3e-9d0b-0a6b7d1b6f10", "event_type": "order.placed",
 "customer_id": "...", "occurred_at": "2026-12-11T10:00:00Z", "data": {"total": 42}}
```

The `event_id` is a UUID, and sending it twice has no further effect. The reply's `status` is:

- `accepted`
- `quarantined` (HTTP 202): it looked wrong and had no effect; `problems` says why
- `erased`: the person was erased, and nothing was stored

## Wrong data

| | |
|---|---|
| `PUT /v1/event-contracts/:type` | `{"fields": [{"path": ["total"], "type": "number", "required": true, "min": 0}]}`. Anything else is quarantined |
| `GET`, `PUT /v1/settings` | `unknown_events` (`accept` or `quarantine`), `max_event_age_seconds`, `require_sandbox`, `quiet_hours` (`{"start": "21:00", "end": "08:00", "timezone", "timezone_path"}`), `require_email_approval`, `test_recipients` (addresses or `@domain`), `webhook_calls_per_minute` (webhook steps' calls to one server, 600 unless set; over it, runs wait their turn), `hook_posts_per_minute` (posts to one journey's address, 600 unless set; over it, 429 with `Retry-After`) |
| `GET /v1/quarantine` | Held items, kept for 30 days |
| `POST /v1/quarantine/:id/release` | `{"payload": <corrected>, "force": false}` |
| `POST /v1/quarantine/:id/discard` | |
| `POST /v1/batches/:id/cancel` | Undo a load: stops what it started and withdraws what is unsent |
| `GET /v1/data-health` | Counts by source and problem |

## Audiences

| | |
|---|---|
| `GET /v1/audiences`, `/:id` | Members, and the journeys that use each one |
| `POST /v1/audiences/import` | JSON, or CSV with a `customer_id` column and the options in the query |
| `POST /v1/audiences/:id/retire` | 409 if journeys use it, unless `force`. `cancel_executions` also stops them |
| `POST /v1/audiences/:id/reactivate` | An archived audience gets its members back first |
| `POST /v1/audiences/:id/archive`, `/restore` | Archiving retires it and sets its members aside; 409 while a published journey uses it. Restoring brings them back, still retired |

Import options are `audience_id`, `name`, `mode` (`add` or `replace`), `dry_run`, `start_journeys` (off by default), `skip_invalid`, and `confirm_removals`, which is needed to remove more than half the members.

## Templates and email

| | |
|---|---|
| `GET /v1/templates`, `/:key` | |
| `PUT /v1/templates/:key` | `{"channel", "subject", "body", "text", "link"}`. Saves a new version |
| `POST /v1/templates/preview` | `{"template", "profile", "event", "vars"}` |
| `GET`, `PUT`, `DELETE /v1/email-provider` | `{"provider", "from", "secret_env", "webhook_secret_env", "unsubscribe_url", ...}` |
| `POST /v1/webhooks/email/:tenant_id` | Your provider's reports of what became of each email: [how to set it up](INTEGRATIONS.md#email-providers-reports) |
| `GET /v1/suppressions` | Addresses that get no email, newest first (`limit`). The address itself is not kept, so it is not shown |
| `POST /v1/suppressions` | `{"addresses": [], "reason": "bounced" or "complained"}`, up to 10,000, such as your previous provider's list |
| `POST /v1/suppressions/remove` | `{"addresses": []}`: they may have email again |

An address that `bounced` for good gets no email at all, transactional included. One that `complained` gets no marketing. A message to one ends as `suppressed` with the reason `address_suppressed`.

A provider that is down or refuses the connection, the key or the rate loses nothing: the message is tried again, at most ten minutes apart, until it is 24 hours old, and then ends as `expired` with the last error.

`secret_env`, `webhook_secret_env` and `signing_secret` name environment variables called `PYOUTREACH_SECRET_<NAME>`. The operator says which tenant may use each, on the API and the workers alike, and the server does not start without it when there are any:

```sh
PYOUTREACH_SECRET_MAIL=...
PYOUTREACH_TENANT_SECRETS='{"<tenant id>": ["MAIL"]}'
```

Publishing a journey fixes the template versions it uses. Editing a template later affects only the next publish.

Templates are Liquid with `profile`, `event`, `vars` and `customer_id`. A value that is missing and has no `| default:` stops the message. Guard a list that may be absent with `{% if event.items %}`. In an email body, values are HTML-escaped.

## WhatsApp

[WHATSAPP.md](WHATSAPP.md) explains the setup, the rules and the events.

| | |
|---|---|
| `GET`, `PUT`, `DELETE /v1/channels/whatsapp` | The number: `{"phone_number_id", "waba_id", "token_env", "app_secret_env", "verify_token_env", ...}`. `GET` also gives `problems`, `webhook_path` and `events`. The three `_env` names are left out for a number connected on a page |
| `GET`, `POST /v1/channels/whatsapp/numbers`, `DELETE /:number`, `POST /:number/main` | More numbers, and which is the main one |
| `POST /v1/channels/whatsapp/signup` | `{"another", "phone_app", "hours", "settings"}`. A link on which a business connects its own number |
| `POST /v1/channels/whatsapp/import` | Fetches past conversations of a number that is also in the phone app |
| `GET`, `PUT /v1/channels/whatsapp/profile` | What people see about the business: `about`, `address`, `description`, `email`, `websites`, `vertical` |
| `POST /v1/channels/whatsapp/check` | Asks Meta whether it works |
| `GET /v1/channels/whatsapp/templates`, `POST .../sync` | Meta's templates, with the `slots` that need a value |
| `POST /v1/channels/whatsapp/templates` | Writes a new one and sends it to Meta: `{"name", "language", "category", "header", "body", "examples", "footer", "buttons", "code_minutes"}` |
| `POST .../templates/sample` | The file as the body: an example for a header. Returns what to put in `header` |
| `PUT .../templates/:name/:language`, `DELETE .../:name`, `/:name/:language` | Changes or deletes it at Meta |
| `PUT /v1/channels/whatsapp/templates/:key` | `{"name", "language", "header", "body": {"1": "{{ ... }}"}, "buttons": {"0": "..."}}`. Saves a template version that journeys can use |
| `POST /v1/channels/whatsapp/templates/preview` | `{"template", "profile", "event", "vars"}` |
| `GET /v1/channels/whatsapp/events`, `POST .../retry` | What Meta reported (`status`, `limit`), without contents; retry the dead ones |
| `POST /v1/channels/whatsapp/media?filename=` | The file as the body, with its content type. Returns `media_id` and `media` for a reply |
| `GET`, `POST /v1/webhooks/whatsapp/:tenant_id` | For Meta. No key: the signature proves it |

### Conversations

| | |
|---|---|
| `GET /v1/conversations` | `status`, `assigned_to` (or `none`), `customer_id`, `q`, `unread`, `handover`, `number`, `channel`, `party` (`customer` or `employee`), `before`, `limit` |
| `GET /v1/conversations/live` | A stream (server-sent events) that says which conversation changed |
| `GET`, `PATCH /v1/conversations/:id` | `{"status": "open", "pending" or "closed", "assigned_to", "customer_id", "pinned", "muted"}`; `null` clears |
| `GET /v1/conversations/:id/messages` | Newest first. `before` is a message id |
| `POST /v1/conversations/:id/messages` | `{"content", "reply_to", "send_at"}`, with an `Idempotency-Key`. 202: it is queued. 409 if the rules do not allow it. `send_at` is up to 30 days ahead |
| `DELETE /v1/conversations/:id/messages/:message` | Cancels one that has not gone yet |
| `GET /v1/conversations/:id/messages/:message/file` | The file in a message |
| `POST /v1/conversations/:id/notes`, `/read`, `/assist` | `{"body"}` for the team only; mark as read; ask the assistant for a draft |
| `POST /v1/conversations/:id/handover` | `{"reason", "to": "inbox" or "sales"}`. Marks it as waiting for a person. With `sales`, the CRM is told too and makes a follow-up task of it. `reason` is in your words, not the customer's |
| `GET /v1/quick-replies`, `PUT`, `DELETE /:name` | `{"content"}`, as below |

`content` is one of:

```json
{"type": "text", "body": "Hello"}
{"type": "template", "name": "spring_sale", "language": "en_US", "body": [{"text": "Ann"}]}
{"type": "media", "media": "image", "media_id": "...", "caption": "..."}
{"type": "buttons", "body": "Black or red?", "buttons": [{"id": "b", "title": "Black"}]}
{"type": "list", "body": "Which one?", "button": "Choose", "rows": [{"id": "1", "title": "Green tea"}]}
{"type": "link", "body": "Your invoice", "button": "Open", "url": "https://..."}
{"type": "location", "latitude": 52.5, "longitude": 13.4, "name": "Our shop"}
{"type": "ask_location", "body": "Where shall we deliver?"}
{"type": "contacts", "contacts": [{"name": "Ann Lee", "phone": "+4917012345"}]}
{"type": "reaction", "message_id": "...", "emoji": "👍"}
```

Buttons, lists and links also take a `header` and a `footer`. A text of more than 4096 characters goes out as several messages. On other channels, buttons and lists become plain text where the channel has none.

### What became of messages

`GET /v1/message-outcomes?after=<cursor>&limit=500` gives other products what was sent, delivered, read, clicked, answered, failed or opted out of, on every channel, and requests for sales: `{"items", "cursor", "more"}`, oldest first, each an [`engagement.event.v1`](../schemas/shared/engagement.event.v1.json). It never says what was written. Left out are people whose data may not be passed on, erased people, and people not recognised yet, whose events come once they are. An event can come twice with the same `event_id`. A reader that stays away for more than 90 days misses what was in between.

### Campaigns

| | |
|---|---|
| `GET`, `POST /v1/campaigns` | `{"name", "template", "audience_id" or "everyone": true, "segment", "start", "purpose", "topic", "holdout_percent", "best_time", "timezone", "daily", "watch"}`, with an `Idempotency-Key`. `segment` is a condition on the profile. [The last four](WHATSAPP.md#campaigns) |
| `POST /v1/campaigns/check` | The same body. Says what is wrong and how many people it is for, and sends nothing |
| `GET /v1/campaigns/:id` | With `results`: sent, delivered, read, clicked, replied, failed, and why |
| `POST /v1/campaigns/:id/pause`, `/resume`, `/cancel` | |

### Agents

| | |
|---|---|
| `POST /v1/mcp` | A Model Context Protocol server (JSON-RPC, no sessions). See [the tools](WHATSAPP.md#ai-agents) |
| `POST /v1/a2a` | The same for agents that speak Agent2Agent |
| `GET /v1/proposals` | `status`, `conversation_id` |
| `POST /v1/proposals/:id/approve`, `/reject` | To change a reply first, approve with `{"reply": {"content"}}`. Campaigns need an admin |

### Other channels and your own agents

Web chat, Instagram, TikTok, Slack, Teams, employees, agents, their tasks, and what was used: [CONNECT.md](CONNECT.md#the-api).

### After an outage

| | |
|---|---|
| `GET /v1/backlog` | What still waits and why, and what gave up |
| `POST /v1/executions/retry` | `{"journey_id"}`. Starts failed runs again from the step where they stopped |
| `POST /v1/messages/resend` | `{"message_ids"}` or `{"journey_id"}`, `"statuses"`. For `unknown` ones also `"may_arrive_twice": true` |

## The Studio

The Studio is at `/studio` on the server. Sign in with an admin or designer key; it is kept in the browser tab only. Everything it does is also an API call.

- **Journeys**: a canvas for the graph. Drag steps from the palette, drag from a step's outputs onto the next step, and set each step in the side panel, including waits, best send times (any day, weekdays or weekends), late windows, scanner opens, and conditions on whether an earlier message was opened. Check, save (409 if someone else saved first), publish, stop, look at published versions, and make a webhook journey's address. Results lays the `steps` report on the canvas; Runs lists executions and lights up one customer's way through it. Step positions are kept in the draft as `layout`, which the runner ignores.
- **Reports**: overview by day with unusual days marked and days still filling in noted, journeys, funnel, attribution, paths, cohorts, retention, lift, overlap, frequency, experiments with the adaptive split, each customer's send times on weekdays and weekends, late data, and goals.
- **Emails** and the pages below.

### Emails

| | |
|---|---|
| `GET /v1/studio/schema` | Blocks, their settings, starters and the default brand |
| `GET /v1/studio/fields` | Fields to personalise with, from contracts and recent data |
| `GET`, `POST /v1/studio/emails` | List, or create `{"key", "name", "starter"?, "copy_of"?, "template"?, "design"?, "brand"?}` |
| `GET`, `PUT /v1/studio/emails/:key` | `PUT {"design", "expected_revision"}`. Locked sections stay as they were for designers |
| `GET /v1/studio/emails/:key/versions` | Published versions |
| `GET /v1/studio/emails/:key/translation` | Text to translate, by block |
| `POST /v1/studio/emails/:key/:action` | `check`, `check-links`, `preview`, `test`, `submit`, `approve`, `reject` (with a note), `publish` (`{"target": "live"}`), `keep-variant`, `archive`, `unarchive`, `restore` |
| `POST /v1/studio/render`, `/convert` | Render a design without saving it, or turn HTML into one |
| `GET /v1/studio/brands`, `PUT`, `DELETE /:key` | Colours, fonts, logo, header and footer. A brand in use cannot be removed |
| `GET /v1/studio/components`, `GET`, `PUT /:key`, `/versions`, `/usage`, `POST /roll-out` | Shared sections. Each save is a new version; `roll-out` moves emails onto it |
| `GET`, `POST /v1/studio/assets`, `DELETE /:id` | Images, up to 5 MB, checked by content. Served at `/v1/media/:id/:name` |
| `GET`, `PUT /v1/products`, `DELETE /:id` | The catalogue for product blocks |

Approval, when `require_email_approval` is on, needs someone other than the submitter. Publishing makes an ordinary template version, so journeys use studio emails like any other. Test sends go only to `test_recipients`, at most 5 at a time, and never from a sandbox. Variants are chosen per customer, the same every time; the `experiment` report says which wins.

An experiment's `mode` is `fixed` (the default: the weights hold) or `adaptive`. An adaptive experiment starts with the weights, then, once every variant has 30 people whose message is at least 12 hours old, gives each new customer a variant by its chance of being the best (Thompson sampling over opens or clicks, scanner opens left out). `explore_percent` (default 20) of people stay spread evenly over all variants, so a variant that started badly can recover. Each customer keeps the variant they were first given. Adaptive experiments steer by `opened` or `clicked`; conversions come too late. The `experiment` report adds `adaptive`: each variant's counted people, rate, chance of being best and share of new people. Because people are shifted, its groups are no longer equal random samples: take its confidence intervals as a guide.

## Topics and preferences

| | |
|---|---|
| `GET /v1/topics`, `PUT`, `DELETE /v1/topics/:key` | `{"name", "description", "opt_in"}`. Delete retires it. An opt-in topic cannot become opt-out |
| `GET`, `PUT /v1/customers/:id/preferences` | `{"channels": {"email": false}, "topics": {"news": true}}` |

A marketing message with a `topic` goes only to customers who have not declined it, and for an opt-in topic only to those who chose it. Every email can link to a preference page for its customer, at `/v1/t/p/:token`.

## Customers

Without PyCustomerHub, PyOutreach keeps its own customers.

| | |
|---|---|
| `GET`, `PATCH /v1/customers/:id` | `{"profile": {...}, "changed_at", "marketing": {"email": true}, "source", "decided_at"}`. Profile keys merge; `null` removes one. An older change than the last is ignored |
| `DELETE /v1/customers/:id` | Erase, as below |

With PyCustomerHub set, profiles come from it, and only marketing answers can be changed here.

## Analytics

| | |
|---|---|
| `POST /v1/analytics/events` | Website and app events, with an anonymous id until the person is known. Up to 1,000 |
| `POST /v1/analytics/backfill` | History or late data: JSON, NDJSON (`application/x-ndjson`) or CSV (`text/csv`), up to 100,000 rows, with a batch id (`X-Batch-Id` or `?batch_id=`) |
| `GET /v1/analytics/goals`, `PUT`, `DELETE /:key` | `{"name", "event", "match", "unique_by", "revenue_path", "revenue_scale", "currency_path"}` |
| `GET /v1/analytics/:report` | `overview`, `funnel`, `paths`, `cohorts`, `retention`, `velocity`, `attribution`, `journeys`, `steps`, `lift`, `overlap`, `frequency`, `experiment`, `event-names`, `freshness` |

#### Late data and backfill

Reports count by when things happened, and are worked out when they are read, so an event that arrives late changes the past and is in every report from then on. Nothing has to be rebuilt.

- **Engagement reported late or loaded afterwards** (`email.opened`, `push.clicked` and the like, with the `message_id`) is recorded as that message's `message.opened`, with its journey and step, through either endpoint. It counts in open rates, experiments and best send times. Only `POST /v1/events` reaches a journey that is still waiting for it.
- **Backfill** loads history for analytics only: it never starts, wakes or moves a journey, whatever the events are. CSV needs a header row with `event_id`, `event_name`, `event_timestamp` and `customer_id` or `anonymous_id`. `source`, `medium`, `campaign_id`, `channel`, `conversion_id`, `revenue` and `currency` columns are used as such, and any other column goes into `properties` (`properties.plan` or `plan`). The reply counts `accepted`, `duplicates` (event ids already there: a backfill is safe to send again), `erased` and `rejected` (the first 1,000 with why, and `rejected_total`), and gives the `earliest` and `latest` times loaded. `POST /v1/batches/:id/cancel` takes the whole load back.
- **`freshness`** says how late events arrive: per event name over the last 30 days of arrivals, `count`, `p50_late_seconds`, `p95_late_seconds`, `max_late_seconds`, `late_over_1h_share`, and `history_loaded` (events more than 30 days late, counted apart). `provisional_since` is now minus the 95th percentile: numbers after it are still filling in. `overview` gives the same `provisional_since` and does not call those days unusual. The engine's own records (entries, sends) are never late and are left out.

Reports take `goal`, `from`, `to` (90 days by default), `by` (up to three dimensions), `where`, `journey_id`, `version`, `template`, and their own options: `steps` for funnels, `touch`, `lookback_days`, `half_life_days` and `weights` for attribution, `window_days` and `start` for cohorts. `lift` compares a journey's holdout with the rest. Differences come with a confidence interval, and none is called a winner below the minimum sample.

## Sandboxes

| | |
|---|---|
| `GET`, `POST /v1/sandboxes` | `{"name"}` |
| `POST /v1/sandboxes/:id/copy-journey` | `{"journey_id"}`: copy a live journey in |
| `POST /v1/sandboxes/:id/customers` | `{"customer_id", "profile", "opted_out": ["email"]}` |
| `POST /v1/sandboxes/:id/advance` | `{"seconds"}`: move its clock, running what falls due |
| `POST /v1/sandboxes/:id/promote` | `{"journey_id"}`: publish the rehearsed version live |
| `DELETE /v1/sandboxes/:id` | |

Nothing in a sandbox reaches a real customer or provider. Promotion needs a finished rehearsal of the exact version, and refuses to overwrite a live journey that changed since it was copied.

## Archive

Journeys can run for months, so history builds up. Archiving moves what is finished out of the working tables, where it slows nothing down, while keeping it readable and keeping every promise made to customers.

| | |
|---|---|
| `POST /v1/journeys/:id/archive` | `{"running": "finish" or "cancel", "audiences": false}`. Stops entries at once. With `finish` the journey is `archiving` until the last person inside finishes, then `archived`; with `cancel` everyone inside stops now. `audiences` also archives audiences no other journey uses. A journey being archived cannot be edited or published |
| `POST /v1/journeys/:id/restore` | Listed and editable again, and still stopped. Its finished runs stay archived |
| `GET /v1/archive` | How much is archived, and what the policy would archive now |
| `GET`, `PUT /v1/archive/policy` | `executions_after_days`, `journeys_after_days`, `audiences_after_days`, `events_after_days`, and for deleting `delete_history_after_days`, `delete_analytics_after_days`. Leave one out and that is never done automatically |

A worker sweeps each tenant hourly, by the policy:

- **Finished runs** older than `executions_after_days` (at least 30, and at least the longest contact limit window) move to the archive with their steps and messages. A run with a message still being sent, or still due to signal another journey, waits for the next sweep. Failed runs are archived too, so retry them first.
- **Stopped journeys** not changed for `journeys_after_days` are archived once nobody is in them.
- **Retired audiences** not changed for `audiences_after_days`, and used by no published journey, are archived.
- **Events** older than `events_after_days` (at least 7) keep their id, so a repeat is still recognised, but lose their data. An event is kept whole while any run of that customer that started after it is still going, because conditions can look back at it.

**Deleting** is off unless you ask for it, cannot be undone, and starts at 90 days, because unsubscribe links need the message they came with:

- `delete_history_after_days` deletes archived runs with their messages, and events, past that age. It needs `executions_after_days`. An event a running journey can still look back at stays. Where a journey lets each person in once, or a cooldown is still running, who and when stay, and the rest of the run goes.
- `delete_analytics_after_days` deletes the events reports are made from. Reports, experiments and best send times then see only what is left.

`GET /v1/archive` says how much would go before it does. After deletion, unsubscribe links in those emails say they no longer work, and a repeat of a deleted event counts as new unless `max_event_age_seconds` refuses it.

Archived history still counts everywhere it matters. Re-entry rules (`once`, cooldowns) and entry keys see archived runs, so archiving never lets someone in twice. Opens, clicks and unsubscribes reported months later still reach the right message and journey, and links in old emails keep working. Reports read analytics, which archiving does not touch. Access requests include the archive, erasure and merges reach it, and undoing a load removes archived entries from reports.

Archived messages keep their status, template and variant, not their rendered content. Archived runs cannot be paused, retried or cancelled.

## Watching it

`GET /healthz` answers when the API can reach the database. `GET /metrics` is for Prometheus: set `PYOUTREACH_METRICS_TOKEN` and send it as a bearer token. It has totals only, no tenants and no customers.

| | Worth an alert when |
|---|---|
| `pyoutreach_late_seconds{work}` | Over a few minutes: too few workers, or none |
| `pyoutreach_worker_ok_seconds_ago{worker}` | `journeys` or `messages` over a minute; `cleanup` or `archive` over two hours |
| `pyoutreach_retrying_messages` | Rising: a provider is down or refuses your key |
| `pyoutreach_messages_last_hour{channel,status}` | `failed`, `unknown` or `expired` are more than usual |
| `pyoutreach_email_reports_last_hour{report}` | `bounced` over about 5% or `complained` over 0.1% of `delivered`: providers suspend accounts for it |
| `pyoutreach_channel_events{status}` | `dead` is not 0: WhatsApp reports that could not be processed |
| `pyoutreach_whatsapp_accounts_in_error` | Not 0: a number cannot send |
| `pyoutreach_failed_journeys_last_hour`, `pyoutreach_queued_messages{channel}` | |

## Contact limits

`GET`, `POST /v1/contact-limits` with `{"channel": null, "max_messages": 3, "window_seconds": 604800}`, and `DELETE /v1/contact-limits/:id`. Limits hold across all journeys.

## Consent and privacy

| | |
|---|---|
| `GET /v1/customers/:id/privacy` | Consent records, restrictions, and what may be sent by channel |
| `PUT /v1/customers/:id/consent` | A PyConsent `consent.v1` record; links its subject to this customer |
| `PUT /v1/consent/subjects/:subject` | `{"customer_id"}`: link only |
| `PUT`, `DELETE /v1/customers/:id/restrictions/:scope` | `all`, `direct_marketing`, or `third_party_sharing` (no webhook steps) |
| `DELETE /v1/customers/:id` | Erase everything, and ignore later data |
| `DELETE /v1/customers/:id/erasure` | The person came back: accept their data again |

Signed webhooks are in [INTEGRATIONS.md](INTEGRATIONS.md), and push calls in [PUSH.md](PUSH.md).
