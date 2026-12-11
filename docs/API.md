# API

Send `Authorization: Bearer <key>`. Keys have at least 16 characters. Each key belongs to one tenant and has a role: `admin` (everything), `ingest` (only sends events and audience changes) or `read_only` (only `GET`). Errors are `{"error": "..."}`. Times are RFC 3339.

To work inside a sandbox, add `X-Sandbox: <id>` or `?sandbox=<id>` to any call.

## Journeys

| | |
|---|---|
| `GET`, `POST /v1/journeys` | List, or create with `{"name", "graph"}` |
| `GET /v1/journeys/:id` | One journey with its draft |
| `PUT /v1/journeys/:id/draft` | `{"graph", "expected_revision"}`. 409 if someone else saved first |
| `POST /v1/journeys/validate` | Check a graph without saving it |
| `POST /v1/journeys/:id/publish`, `/unpublish` | Customers already inside finish on the version they started |
| `POST /v1/journeys/:id/duplicate` | `{"name"}` |
| `GET /v1/journeys/:id/versions` | Published versions, which never change |
| `POST /v1/journeys/:id/trigger` | `{"customer_id", "entry_key", "vars"}`. The same `entry_key` enters once |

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
| `event` | `event_type`, and optionally a `condition`. With `key`, each value in the event gets its own run, and waits only react to events with the same value |
| `audience_entered` | `audience_id` |
| `api` | Only the trigger call |

`reentry.mode` is `once`, `after_exit` (the default) or `always`. Entries beyond `entry_limit` are held in quarantine for review.

| Node `kind` | Fields |
|---|---|
| `delay` | `seconds`, `next` |
| `condition` | `condition`, `if_true`, `if_false` |
| `split` | `branches: [{"weight", "next"}]`. A customer always takes the same branch |
| `wait_for_event` | `branches: [{"event_type", "condition"?, "next"}]`, `timeout_seconds`, `on_timeout` |
| `message` | `channel` (`email`, `push`, `sms`, `whatsapp`), `template`, `purpose`, `next` |
| `end` | |
| `exit` | `reason` |

A message's `purpose` is `marketing` (the default) or `transactional`. Transactional messages, such as receipts, need no marketing consent and do not count against contact limits. **Marking marketing as transactional sends it to people who refused it.**

Conditions are `{"all": [...]}`, `{"any": [...]}`, `{"not": ...}`, `{"in_audience": {"audience_id"}}`, or:

```json
{"compare": {"source": "profile", "path": ["core/person@1.0", "country"], "op": "eq", "value": "IN"}}
```

`source` is `profile`, `event` or `vars`. `op` is `eq`, `ne`, `gt`, `gte`, `lt`, `lte`, `contains`, `starts_with`, `in`, `exists`, `not_exists`, `before` or `after`. The last two take a time or `{"now_offset_seconds": -86400}`.

## Executions

| | |
|---|---|
| `GET /v1/executions` | Filter by `journey_id`, `customer_id`, `status`, `limit` |
| `GET /v1/executions/:id` | Every step with the values it compared, every message with its exact content and why it was not sent, every push device |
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
| `GET`, `PUT /v1/settings` | `unknown_events` (`accept` or `quarantine`), `max_event_age_seconds`, `require_sandbox` |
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
| `POST /v1/audiences/:id/reactivate` | |

Import options are `audience_id`, `name`, `mode` (`add` or `replace`), `dry_run`, `start_journeys` (off by default), `skip_invalid`, and `confirm_removals`, which is needed to remove more than half the members.

## Templates and email

| | |
|---|---|
| `GET /v1/templates`, `/:key` | |
| `PUT /v1/templates/:key` | `{"channel", "subject", "body", "text", "link"}`. Saves a new version |
| `POST /v1/templates/preview` | `{"template", "profile", "event", "vars"}` |
| `GET`, `PUT`, `DELETE /v1/email-provider` | `{"provider", "from", "secret_env", "unsubscribe_url", ...}` |

Publishing a journey fixes the template versions it uses. Editing a template later affects only the next publish.

Templates are Liquid with `profile`, `event`, `vars` and `customer_id`. A value that is missing and has no `| default:` stops the message. Guard a list that may be absent with `{% if event.items %}`. In an email body, values are HTML-escaped.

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

## Contact limits

`GET`, `POST /v1/contact-limits` with `{"channel": null, "max_messages": 3, "window_seconds": 604800}`, and `DELETE /v1/contact-limits/:id`. Limits hold across all journeys.

## Consent and privacy

| | |
|---|---|
| `GET /v1/customers/:id/privacy` | Consent records, restrictions, and what may be sent by channel |
| `PUT /v1/customers/:id/consent` | A PyConsent `consent.v1` record; links its subject to this customer |
| `PUT /v1/consent/subjects/:subject` | `{"customer_id"}`: link only |
| `PUT`, `DELETE /v1/customers/:id/restrictions/:scope` | `all` or `direct_marketing` |
| `DELETE /v1/customers/:id` | Erase everything, and ignore later data |
| `DELETE /v1/customers/:id/erasure` | The person came back: accept their data again |

Signed webhooks are in [INTEGRATIONS.md](INTEGRATIONS.md), and push calls in [PUSH.md](PUSH.md).
