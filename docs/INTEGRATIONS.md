# Integrations

```
Squid-CRM ─► PyCustomerHub ─► PyReverseETL ─► PyOutreach ─► email, push, SMS, WhatsApp
                  │   signed webhook              ▲  ▲
                  └───────────────────────────────┘  └── PyConsent events, PyDSR tasks
```

PyCustomerHub owns profiles, identity, events, audiences and consent decisions. PyOutreach owns journeys. A `customer_id` here is a PyCustomerHub profile id.

## PyCustomerHub

Set `PYOUTREACH_HUB_URL` and `PYOUTREACH_HUB_API_KEY`. PyOutreach calls:

| Call | Used for |
|---|---|
| `GET /profiles/{id}?tenant_id=` | Conditions, templates and the email address. Read when needed, never stored |
| `POST /consent/decisions` `{"tenant_id", "profile_id", "action"}` → `{"allowed", "reasons"}` | Before every message. `action` is `EMAIL_MARKETING`, `SMS_MARKETING`, `PUSH_MARKETING`, `WHATSAPP_MARKETING` or `TRANSACTIONAL` |

If PyCustomerHub does not answer, the message is held and tried again. It is never sent on a guess.

In the other direction, set `PCH_OUTREACH_URL` and `PCH_OUTREACH_SECRET` on PyCustomerHub's worker. It calls `POST /v1/webhooks/pycustomerhub`, signed with `PYOUTREACH_HUB_WEBHOOK_SECRET`:

```
x-pch-signature-version: v1
x-pch-delivery: <id>
x-pch-timestamp: <unix seconds>
x-pch-signature: sha256=<hex HMAC-SHA256 of "<delivery>.<timestamp>.<body>">
```

| `type` | Other fields |
|---|---|
| `event.resolved` | `tenant_id`, `profile_id`, `event: {event_id, event_type, timestamp, data}` |
| `audience.entered`, `audience.exited` | `tenant_id`, `profile_id`, `audience_id`, `occurred_at` |
| `profile.merged` | `tenant_id`, `profile_id` (survivor), `merged_profile_id` |
| `profile.erased` | `tenant_id`, `profile_id` |

## PyReverseETL

This is the incremental route for audiences. PyCustomerHub has the view it reads, `pyoutreach_audience_changes` ([definition](pyreverseetl_source.sql)):

```bash
pyreverseetl create-workflow audiences "Audience changes" postgres pyoutreach_audience_changes \
  --source-config '{"host": "db", "port": 5432, "database": "pch", "username": "reader", "password": "..."}'
pyreverseetl create-activation to_pyoutreach audiences webhook \
  --dest-config '{"url": "https://outreach.example/v1/sources/pyreverseetl/audience-changes", "auth": {"type": "bearer", "token": "<ingest key>"}}'
pyreverseetl execute to_pyoutreach --idempotency-store sent.db --dlq-store dlq.db
```

Run `execute` on a schedule. The idempotency store is what makes each run send only new changes. If it is lost, everything is sent again and nobody enters twice. For the first load of an existing audience, add `?seed=true` to the URL: members are recorded and no journey starts.

A row needs `audience_id` (or `?audience_id=`) and `profile_id` or `customer_id`. `kind` is `entered` or `exited`, and `created_at` orders changes. Other columns are ignored and not stored.

## PyConsent

PyOutreach applies PyConsent's shared `evaluate` rules to the `consent.v1` records it holds. Send changes as signed `consent-event.v1` to:

```
POST /v1/webhooks/pyconsent?tenant_id=<uuid>
Consent-Signature: t=<unix>,v1=<hex>      # pyconsent.sign(PYOUTREACH_CONSENT_SECRET, body)
```

An event names a `subject_id`, not a customer. Link the two once, with `PUT /v1/consent/subjects/:subject` or by storing the first record with `PUT /v1/customers/:id/consent`. Until then, a subject whose id equals a customer id applies to that customer.

Before every message, in this order:

1. A restriction or objection stops it.
2. A PyConsent record that denies, or was withdrawn, stops it. A record with a missing revision holds it.
3. PyCustomerHub is asked, and must allow it.

The strictest answer wins. Steps 1 and 2 run again under the customer's lock just before sending, so a withdrawal stops a message already being prepared. Without PyCustomerHub, only a granted record permits a message, and a message with no record is held.

PyConsent's taxonomy has a purpose for marketing email, but none for SMS, push or WhatsApp. For those, a full withdrawal stops the message, and permission must come from PyCustomerHub.

## PyDSR

In PyDSR's `connectors.json`:

```json
{"PyOutreach": {"url": "https://outreach.example/v1/dsr/tasks?tenant_id=<uuid>", "secret_env": "PYOUTREACH_DSR_SECRET"}}
```

| Request | What happens |
|---|---|
| `access`, `portability` | Journeys, messages with their content, events, audiences, devices, consent records, restrictions and quarantined data |
| `erasure` | All of it is deleted, sandboxes included. A fingerprint of the id stays, so later events, syncs and push registrations are ignored |
| `restriction` | Journeys stop, unsent messages are withdrawn, and none start |
| `objection` | No more marketing. Transactional messages continue |
| `rectification` | `not_found`: profiles are corrected in PyCustomerHub. Past events are a record of what happened |
| `automated_decision_review` | `not_found` |

Include the PyCustomerHub `profile_id` in `identifiers`. A person linked to a PyConsent subject is also found by `subject_id`. PyOutreach holds no searchable email address, so a task with only an email address is answered `failed` (`needs_profile_id`) rather than `not_found`.

## Messages without their own provider

Email goes to the configured provider and push to its platform. Everything else is posted to `PYOUTREACH_DELIVERY_URL` with an `Idempotency-Key` header that is stable across retries:

```json
{"id": "...", "tenant_id": "...", "customer_id": "...", "execution_id": "...", "node_id": "n1", "channel": "sms",
 "purpose": "marketing", "template": "reminder", "template_version": 2, "content": {"subject": null, "body": "Hi Ann", "link": null}}
```

Answer 2xx once accepted, 429 or 503 to be asked again, and 4xx to refuse. Set `PYOUTREACH_DELIVERY_DEDUPLICATES=1` only if a repeated key is delivered once. Otherwise a lost answer leaves the message `unknown` instead of risking a second copy.

## Starting a journey from any system

A journey with the `webhook` trigger has its own address. Make it with `POST /v1/journeys/:id/hook` and give the `path` to the other system: a form, a payment provider, Squid-CRM's automations, or a PyReverseETL activation of type `webhook`. It needs no API key, so treat the address as a secret, and make a new one if it leaks.

```
POST /v1/hooks/jh_...
Idempotency-Key: order-1042

{"customer_id": "c-77", "order": {"id": 1042, "total": 59}}
```

The body becomes the journey's `event`, so templates can use `{{ event.order.total }}`. The answer is `202` with the entry, which is `duplicate` for a repeated key or body.

## Receiving a webhook step

A `webhook` step posts JSON with `Idempotency-Key: <execution>:<step>`, the same on each retry: store it and ignore repeats. With a `signing_secret`, check the signature:

```python
import hashlib, hmac, time

def verify(secret: str, header: str, body: bytes, tolerance: int = 300) -> bool:
    parts = dict(p.split("=", 1) for p in header.split(","))
    signed = f"{parts['t']}.".encode() + body
    expected = hmac.new(secret.encode(), signed, hashlib.sha256).hexdigest()
    return abs(time.time() - int(parts["t"])) <= tolerance and hmac.compare_digest(expected, parts["v1"])
```

Answer 2xx with a JSON object to have it kept in `vars`. Answer 429 or 5xx to be asked again later, and any other 4xx to refuse.

## Delivery reports

To use `wait_for: "delivered"`, send your provider's delivery reports in as events: `POST /v1/events` with `event_type` `email.delivered` (or `sms.delivered`, `push.delivered`, `whatsapp.delivered`) and the PyOutreach message id in `data.message_id`. Opens and clicks are recorded by PyOutreach itself.
