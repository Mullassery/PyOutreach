# Integrations

```
PyTagManager ─► PyTagShield ──────────────────────────────┐ webhook (analytics, or events for journeys)
                    │                                       ▼
Squid-CRM ─► PyCustomerHub ─► PyReverseETL ─────────► PyOutreach ─► email, push, SMS, WhatsApp
    │             │   signed webhook                    ▲  ▲  ▲
    │             └─────────────────────────────────────┘  │  └── PyConsent events, PyDSR tasks
    └── signed webhook, when there is no PyCustomerHub ────┘
```

What became of each message goes back the same way, through PyReverseETL, to PyCustomerHub and Squid-CRM ([below](#what-became-of-messages-for-squid-crm-and-pycustomerhub)). Slack, Teams, Instagram, TikTok, web chat and AI agents are in [CONNECT.md](CONNECT.md).

PyCustomerHub owns profiles, identity, events, audiences and consent decisions. PyOutreach owns journeys. Audiences travel PyCustomerHub → PyReverseETL → PyOutreach ([below](#pyreverseetl)); PyOutreach reads profiles and consent back from PyCustomerHub when it sends, and PyCustomerHub's signed webhook brings events, merges and erasures. A `customer_id` here is a PyCustomerHub profile id, or, without PyCustomerHub, the id PyOutreach was given (a Squid-CRM person id when Squid-CRM sends people directly).

| Repository | How it connects | Tested by |
|---|---|---|
| PyCustomerHub | Profiles and consent decisions read on demand; its signed webhook sends events, merges and erasures. Its audience changes come through PyReverseETL | `tests/integration/test_pycustomerhub.py`, against the real API and worker |
| Squid-CRM | Through PyCustomerHub, or directly with its signed webhook | `tests/integration/test_squid_crm.py`, against the real `squid-crm-server` |
| PyReverseETL | PyCustomerHub's audience changes, incrementally; or a journey's own address | `tests/integration/test_pyreverseetl.py`, running the real command; `tests/integration/test_audience_route.py`, from an event in PyCustomerHub to a sent message |
| All of Squid-CRM, PyCustomerHub and PyReverseETL | A person from the CRM to a WhatsApp campaign, and what became of it back to both | `tests/integration/test_whatsapp_loop.py`, with every program real and a stand-in for Meta |
| PyTagShield | Its webhook destination, for website and app events | `tests/integration/test_pytagshield.py`, against the real `pytagshield-server` |
| PyTagManager | Through PyTagShield; no direct link | |
| PyConsent | Signed `consent-event.v1` changes; the same `evaluate` rules | `tests/integration/test_privacy.py`, with the real package |
| PyDSR | Signed tasks for every request type | `tests/integration/test_privacy.py`, with the real package |
| PyPrivacyCore | `privacy/processing.yaml` declares what PyOutreach processes | `pyprivacycore validate privacy/` in CI |
| OmniPilot | Checks on a device that a journey's pushes arrive and taps are reported, through PyOutreach's API | OmniPilot's own tests; run by hand against a real PyOutreach with a stand-in for the phone |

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
| `audience.entered`, `audience.exited` | `tenant_id`, `profile_id`, `audience_id`, `occurred_at`. Only from PyCustomerHub before its migration 0025, which sends audiences through PyReverseETL instead; still accepted |
| `profile.merged` | `tenant_id`, `profile_id` (survivor), `merged_profile_id` |
| `profile.erased` | `tenant_id`, `profile_id` |

## Squid-CRM

With PyCustomerHub, connect Squid-CRM to PyCustomerHub, and PyOutreach hears about people from it. Without PyCustomerHub, Squid-CRM can call PyOutreach directly. Set, on PyOutreach:

```bash
PYOUTREACH_SQUID_CRM_WORKSPACES='{"<squid-crm workspace id>": {"tenant_id": "<uuid>", "secrets": ["<webhook secret>"]}}'
```

(the older name `PYOUTREACH_SQUID_WORKSPACES` still works), and in Squid-CRM add a webhook to `https://outreach.example/v1/webhooks/squid-crm` with the same secret. The two settings `PYOUTREACH_HUB_URL` and `PYOUTREACH_SQUID_CRM_WORKSPACES` cannot be used together. List more than one secret while rotating.

Each delivery is a Squid-CRM envelope (`schemaVersion` `1.0`) signed with `x-squid-crm-signature: sha256=<hex HMAC-SHA256 of the body>`. The older `x-squid-signature` is accepted too. `x-squid-crm-workspace-id` and `x-squid-crm-event-id` are not signed, so when they are sent they must match the body, or the delivery is refused.

| Squid-CRM | PyOutreach |
|---|---|
| `person.created`, `person.updated` | The customer's profile: names, email and phone where PyCustomerHub would put them, so templates work unchanged if it is added later. Also an event of the same name (with `id`, `jobTitle` and `companyId`) that journeys can start on |
| `person.soft_deleted` | The customer is archived and their journeys stop |
| `person.deleted` | The customer is erased, and later changes are ignored |
| `opportunity.*` | An event of the same name for the opportunity's point of contact (`pointOfContactId`), except deletions |
| Companies, tasks, notes | Ignored: not about one customer |

Changes arrive out of order and may repeat: each is dated, so an older change never overwrites a newer one, and a repeat does nothing. Webhooks only send changes, so load existing people once with `Client.load_squid_crm_people(squid_url, squid_token)` (set up the webhook first). Squid-CRM carries no consent: record permission with `PUT /v1/customers/:id` or PyConsent.

## PyReverseETL

This is the incremental route for audiences. PyReverseETL asks PyCustomerHub's API what changed, with a read-only key of one tenant, and no product reads another's database:

```bash
pyreverseetl create-workflow audiences "Audience changes" api audience-changes \
  --source-config '{"url": "https://hub.example/audiences/changes", "id_field": "event_id", "auth": {"type": "bearer", "token": "<read-only Hub key>"}}'
pyreverseetl create-activation to_pyoutreach audiences webhook \
  --dest-config '{"url": "https://outreach.example/v1/sources/pyreverseetl/audience-changes", "auth": {"type": "bearer", "token": "<ingest key>"}}'
pyreverseetl execute to_pyoutreach --idempotency-store sent.db --dlq-store dlq.db
```

Run `execute` on a schedule. The idempotency store makes each run send only new changes, but correctness does not depend on it: PyOutreach checks every row against the last change it recorded for that customer and audience. A repeat is ignored, an older row is stale and dropped (an old `entered` cannot undo a later `exited`), and only a newer row that changes membership starts or exits a journey. If the store is lost, everything is sent again and only real changes take effect. For the first load of an existing audience, add `?seed=true` to the URL: members are recorded and no journey starts.

It takes `customer.audience.entered` and `customer.audience.exited` as [`event.v1`](../schemas/shared/event.v1.json), and flat rows, such as from a warehouse. A row needs `audience_id` (or `?audience_id=`) and `profile_id` or `customer_id`. `kind` is `entered` or `exited`, and `created_at` orders changes. Other columns are ignored and not stored.

When a visitor turns out to be a known customer, PyCustomerHub ends the visitor's membership and enters the customer at the same instant. PyOutreach treats that as one person who stayed: no exit, no second entry.

Both keys belong to one tenant, and a change of another is refused. If PyCustomerHub serves several, give each its own workflow and activation.

### What became of messages, for Squid-CRM and PyCustomerHub

The other way, PyReverseETL reads [`GET /v1/message-outcomes`](API.md#what-became-of-messages) with a `read_only` key and posts each event on:

```bash
pyreverseetl create-workflow outreach_messages "PyOutreach messages" api outcomes \
  --source-config '{"url": "https://outreach.example/v1/message-outcomes", "id_field": "event_id", "auth": {"type": "bearer", "token": "<read-only key>"}}'
```

Squid-CRM shows them on the person's timeline, and makes a task of `engagement.conversation.handed_over`: see its `docs/pyoutreach-activity.md`. PyCustomerHub counts them and builds audiences from them, such as everyone a campaign did not reach: see its `docs/PYOUTREACH.md`. Consent does not go this way. A refusal is told to PyCustomerHub at once.

## PyTagShield

PyTagShield collects website and app events, applies consent, and minimizes them. Add PyOutreach as a webhook destination:

```yaml
destinations:
  - name: outreach
    type: webhook
    purpose: analytics
    webhook:
      url: "https://outreach.example/v1/sources/pytagshield?identity=visitor"
      headers:
        authorization: "Bearer <PyOutreach ingest key>"
routes:
  - name: to-outreach
    match: {events: ["*"]}
    destinations: [outreach]
```

`identity` says what PyTagShield's `distinct_id` is:

- `visitor` (the default): an anonymous visitor. Events are kept for analytics only and never start or move a journey. This is right with PyTagShield's default minimization, which pseudonymizes `distinct_id` (`sha256:...`). An event with a `customer_id` property links the visitor to that customer, earlier events included, so funnels and attribution see the whole path. Keep `customer_id` in `allowlist_properties` if you use an allowlist.
- `customer`: the customer id itself. Events also reach journeys, like `POST /v1/events`. Use it only with `pseudonymize_ids: false`, or every hash becomes a customer. `event_id` must be a UUID (PyTagShield keeps the caller's or makes one), and a repeat of the same id does nothing.

PyTagShield has already applied consent and dropped what it does not forward: PyOutreach keeps only `event`, `event_id`, `distinct_id`, `timestamp` and `properties`, and never sees what was dropped. Consent to be messaged is separate, and is still checked before every message.

## PyTagManager

PyTagManager checks that tags fire and sends its canonical `event.v1` to PyTagShield's `/api/v1/event`. It reaches PyOutreach through PyTagShield, which owns consent and minimization, so there is no direct link.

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

**Visits under a scrambled id.** With PyTagShield's default settings, visits arrive under a salted hash, and an erasure does not find those that were never linked to the customer. Set `PYOUTREACH_PYTAGSHIELD_SALT` to PyTagShield's `minimization.pseudonymize_salt`. Then:

- Erasing someone, by PyDSR or any other way, also deletes the visits under the scrambled form of their ids, including visits from before you set it. Later ones are ignored. `access` and `portability` include them.
- The ids are those in the request and those known for the customer: merged ids, consent subjects, browser ids and the email address in a stored profile.
- A browser known to be another customer's is left alone.
- Visits are not linked to customers by this. Only an event with a `customer_id` property does that.
- An id that only PyTagShield ever saw is not found, nor is one scrambled with an earlier salt.
- Keep the salt secret. With it, anyone can test whether a scrambled id belongs to a known person.

## PyPrivacyCore

[privacy/processing.yaml](../privacy/processing.yaml) is PyOutreach's record of processing: what it holds, why, on what legal basis and for how long. CI runs `pyprivacycore validate privacy/` on every change.

## OmniPilot

OmniPilot drives real devices and simulators and checks what is on screen. Its client has the end-to-end check that unit tests cannot make: `runPushScenario` starts a journey with an event, waits for the notification on the device, taps it, and confirms in PyOutreach that it was displayed and clicked, once. It can also check that a push does not arrive when it must not, such as after an opt-out. It needs an `admin` key of a test tenant. See OmniPilot's `packages/omnipilot-client-js`, and [PUSH.md](PUSH.md) for the SDKs. PyOutreach's tests do not run it.

## Messages without their own provider

Email goes to the configured provider, push to its platform, and WhatsApp to Meta if the tenant has [a number](WHATSAPP.md). Everything else is posted to `PYOUTREACH_DELIVERY_URL` with an `Idempotency-Key` header that is stable across retries:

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

## Email providers' reports

Your provider can say what became of each email: delivered, bounced, complained, opened, clicked. PyOutreach records them as `email.delivered`, `email.bounced` and so on, for journeys to wait for and for reports, and stops writing to addresses that bounced for good or complained. A complaint also counts as an unsubscribe.

1. Put the secret below in `PYOUTREACH_SECRET_<NAME>`, assign it to the tenant in `PYOUTREACH_TENANT_SECRETS`, and name it as `webhook_secret_env` in `PUT /v1/email-provider`.
2. At the provider, send events to `https://<your server>/v1/webhooks/email/<tenant id>`.

| Provider | The secret | Notes |
|---|---|---|
| SendGrid | The public key of the signed event webhook | Turn on "Signed Event Webhook" |
| Mailgun | The HTTP webhook signing key | One webhook per event |
| Resend | The webhook's signing secret, `whsec_...` | |
| Postmark | A long random password of your own | Put it in the address: `https://pyoutreach:<password>@<your server>/...` |
| Amazon SES | A long random password of your own | With `provider: smtp`. An SNS topic with an HTTPS subscription to `https://pyoutreach:<password>@<your server>/...`; the subscription confirms itself. Include the original headers in the notifications, or use event publishing |
| Any other server | A long random password of your own | With `provider: smtp`. Post `{"events": [{"type", "message_id", "recipient", "permanent", "reason", "url", "occurred_at"}]}` with that password as basic auth. `message_id` is in the email's `X-PyOutreach-Message` header |

A request that cannot prove itself is answered 401 and changes nothing. Reports may come twice or late; each counts once, and an open or click that both PyOutreach and the provider count is one. Temporary bounces are recorded with `permanent: false` and suppress nothing. After changing provider, late reports from the old one are refused.

Opens and clicks in the first two minutes, and opens by Apple Mail's preloading, are recorded apart from the reader's own, so neither hides the other. `ignore_scanner_opens` leaves them out of a journey's decisions.

## Delivery reports of other channels

To use `wait_for: "delivered"`, send that channel's delivery reports in as events (not for WhatsApp through Meta, which reports by itself): `POST /v1/events` with `event_type` `sms.delivered`, `push.delivered` or `whatsapp.delivered` and the PyOutreach message id in `data.message_id`. `email.bounced` sent this way is recorded but suppresses nothing: use the address above for email.
