# PyOutreach

<!-- badges:start -->
[![PyPI Version](https://img.shields.io/pypi/v/pyoutreach?logo=pypi&logoColor=white)](https://pypi.org/project/pyoutreach/)
[![PyPI Downloads](https://img.shields.io/pypi/dm/pyoutreach?label=downloads%2Fmonth&logo=pypi&logoColor=white)](https://pypistats.org/packages/pyoutreach)
[![Python Versions](https://img.shields.io/badge/python-3.9%2B-blue?logo=python&logoColor=white)](https://pypi.org/project/pyoutreach/)
[![License](https://img.shields.io/github/license/Mullassery/PyOutreach)](https://github.com/Mullassery/PyOutreach/blob/main/LICENSE)

[![CI](https://github.com/Mullassery/PyOutreach/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/Mullassery/PyOutreach/actions/workflows/ci.yml)

[![GitHub Stars](https://img.shields.io/github/stars/Mullassery/PyOutreach?style=social)](https://github.com/Mullassery/PyOutreach/stargazers)
[![GitHub Forks](https://img.shields.io/github/forks/Mullassery/PyOutreach?style=social)](https://github.com/Mullassery/PyOutreach/forks)
[![Last Commit](https://img.shields.io/github/last-commit/Mullassery/PyOutreach)](https://github.com/Mullassery/PyOutreach/commits/main)
[![Open Issues](https://img.shields.io/github/issues/Mullassery/PyOutreach)](https://github.com/Mullassery/PyOutreach/issues)
<!-- badges:end -->

Self-hosted customer journeys, WhatsApp campaigns and a shared inbox, running on nothing but Postgres.

## What it is

PyOutreach moves each customer through journeys you design: it waits, branches, reacts to what they do, calls your other systems, and sends email, push, SMS and [WhatsApp](#whatsapp). When people write back, on WhatsApp, Instagram, TikTok or your website, their messages reach [one inbox](#one-inbox-for-people-and-ai-agents), where your team or an AI agent answers. Every step is a database transaction, so a crash, a restart or a deploy never loses a customer or sends a message twice. Consent is checked just before every send, never earlier.

It is one Rust binary, one Postgres database, and a typed Python client. No Kafka, no Redis, no workflow engine to run beside it. It ships as `pyoutreach` on PyPI: the package holds both the server command and the client.

## Features / Highlights

- **Correct under failure.** A step, its history and the message it causes commit together. Workers hold leases with fencing tokens, and a message whose provider never answered is marked `unknown` instead of being guessed at. The test suite kills the server dozens of times mid-journey and checks that nothing was lost or repeated.
- **Consent is a gate, not a filter.** Restrictions, consent records, topic choices, contact limits and quiet hours are checked under the customer's lock just before sending. A withdrawal stops a message that was already being prepared.
- **Bad data does not reach customers.** Event contracts, quarantine with correct-and-release, entry limits, and undoing a whole bad load. A template value that is missing stops the message rather than sending "Hi ,".
- **Conversations, not only sends.** Answers come back to the same place: they reach your team, can start or steer a journey, and a STOP on WhatsApp ends marketing there.
- **AI agents propose, people approve.** An agent that connects from outside can read, draft and ask for a person, but it has no way to send. Automatic answers are off until you name the topics they may cover.
- **Rehearse before going live.** A sandbox is a copy with its own customers and a clock you move forward. Only the exact version you rehearsed can be promoted.
- **Yours to run.** Apache-2.0, self-hosted, and your customer data stays in your database.

| | |
|---|---|
| **Triggers** | An event (with a condition, and one run per order or appointment if you key it), joining an audience, an API call, the journey's own secret webhook address, a one-time or repeating schedule, or another journey finishing |
| **Steps** | Messages, delays, conditions, weighted splits, waiting for events with a timeout, digests that turn many events into one message, webhook calls, exits |
| **Timing** | A wait before any step: an interval, a local time or weekday in the customer's time zone, or a date in the data with an offset. Go on once a message was sent, delivered, opened or clicked, counting opens reported late and leaving out mail scanners, or ask later in a condition whether an earlier message was opened |
| **Durability** | One transaction per step, leases, retries with backoff, a dead-letter state, and messages created exactly once. Tested over journeys that run for months, with late and repeated events |
| **Archive** | Finished runs, stopped journeys and retired audiences move to an archive, and can be deleted by age, by a policy you set, or when you archive a journey. Re-entry rules, late opens, unsubscribe links and privacy requests still see them. Restore any time |
| **Journey canvas** | Draw journeys at `/studio`: drag steps, connect outputs, set waits and triggers in a side panel, check and publish. See each step's results and any customer's path on the canvas |
| **Email Studio** | A visual email editor: blocks, brands, shared sections with versioned roll-out, translations, variants with an experiment report, link checks, previews per customer, test sends, and approval before publishing |
| **Smart delivery** | Send at the hour each customer usually reads, learned from their opens, clicks and answers for weekdays and weekends apart, and blended with everyone's. Limit it to weekdays or weekends. Adaptive experiments send more people the variant doing best, by Thompson sampling, while still exploring |
| **Email** | SendGrid, Postmark, Mailgun, Resend, or any SMTP server, Amazon SES included. Their bounces, complaints and delivery reports are read, and dead addresses get no more. Open and click tracking, one-click unsubscribe, and a preference page in every email |
| **Push** | Web, Android and iOS, with [SDKs](sdks) that report what was displayed and clicked. SMS through your delivery webhook |
| **WhatsApp** (alpha) | Meta's official Cloud API with your own business account: templates, campaigns, delivery and read reports, opt-outs. [More below](#whatsapp) |
| **Inbox and channels** (alpha) | WhatsApp, web chat, Instagram and TikTok for customers, Slack and Teams for colleagues. [More below](#one-inbox-for-people-and-ai-agents) |
| **AI agents** (alpha) | Drafts by Claude, your own agents over A2A, MCP, LangGraph, CrewAI, chat completions or HTTP, and agents that connect to PyOutreach. [How](docs/CONNECT.md#agents) |
| **Message outcomes** | What became of each message, for Squid-CRM's timeline and PyCustomerHub's audiences, such as everyone a campaign did not reach |
| **Governance** | Consent records, topics customers choose, restrictions, contact limits across journeys, quiet hours, holdouts, and transactional messages kept separate from marketing |
| **Reports** | Screens and an API for funnels, paths, cohorts, retention, attribution, journey and step results, holdout lift and experiments, with confidence intervals. Late data counts as it arrives, history loads by backfill (JSON, NDJSON or CSV), and a freshness report says which days are still filling in |
| **Operations** | Drafts and immutable published versions, inspection of every step a customer took and why, pause, resume, retry and cancel, sandboxes, roles for admins, designers, the inbox, colleagues' questions, agents, ingest and read-only keys, a versioned API, and errors, logs and traces for Datadog or any [OpenTelemetry](docs/OBSERVABILITY.md) tool. After an outage, messages go out by themselves, and a page shows what gave up and starts it again |
| **Privacy** | Access, portability, erasure, restriction and objection requests, with erased people kept only as a fingerprint so a later sync cannot bring them back |

## Who it's for / Use cases

- **Product and growth teams** who want onboarding, abandoned-cart, renewal and win-back journeys without renting a hosted marketing cloud.
- **Engineering teams** who need journeys to survive crashes and deploys without lost customers or duplicate sends, and who already run Postgres.
- **Privacy-minded organizations** that must keep customer data in their own database and prove consent was checked at the moment of sending.
- **Users of the Mullassery MarTech stack**, where PyOutreach is the journey engine fed by PyCustomerHub, PyReverseETL and PyTagShield.

## What it is not

- **Not a hosted service.** You run the server and the database yourself.
- **Not a CDP.** It keeps the customers and events its journeys need. For identity resolution, profile merging and audiences across sources, pair it with [PyCustomerHub](https://github.com/Mullassery/PyCustomerHub).
- **Not an SMS gateway.** SMS goes out through your own delivery webhook. WhatsApp goes to Meta with your own business account, or through the webhook if you have none.
- **Not hardened at scale.** It is tested against real Postgres, but has not been run in production at scale or independently security-reviewed.

## Project status

**Beta.** Version `0.2.1`. The engine, API, journey canvas, Email Studio, report screens and integrations are built and tested against real Postgres (CI runs on Postgres 16). **Still alpha:** WhatsApp, the other channels and agent connections, sending through the real email and push services, and the iOS, Android and web push SDKs, which have only been tested against local stand-ins. [docs/STATUS.md](docs/STATUS.md) says what is done, how each part was tested, and what is missing.

## What is tested

**Well**: automated tests run the real code, including failures, against the real database or service it needs. **Partly**: only some paths are tested, or a local stand-in replaces the outside service. **No**: no automated test runs it. Try anything not marked **Well** with your own setup before you rely on it.

| Area | Tested | How | Not tested |
|---|---|---|---|
| Journeys, waits, schedules, limits | **Well** | Real PostgreSQL, with a crash at each step and waits of up to a year | No known gap |
| Sending each message once | **Well** | The server killed 24 times under load, provider outages of hours, 4 workers at once | A provider that ignores the repeat id can still send twice |
| Audiences from PyCustomerHub through PyReverseETL | **Well** | All three real programs, with merges, erasure and outages | Real Kafka (a built-in test broker is used); several tenants in one hub |
| Consent, restrictions, erasure | **Well** | The real PyConsent, PyDSR and PyCustomerHub | Without `PYOUTREACH_PYTAGSHIELD_SALT`, visits that PyTagShield sent under a scrambled id are not found: name that id in the request too |
| Analytics, experiments, holdouts | **Well** | Real PostgreSQL | Reports of opens run high, because mail scanners open messages |
| Journey canvas and Email Studio | **Partly** | The server side is tested; the pages are not in the automated tests | Phones, and languages other than English |
| Email sending and provider reports (SendGrid, Postmark, Mailgun, Resend, SES) | **Partly** | Local stand-ins, signed the way each provider documents | The providers themselves |
| Seeing what happened to each message elsewhere, and the versioned API | **Well** | Real PostgreSQL; repeats, permissions, and the contracts shared by all four products | No known gap |
| A person from Squid-CRM to a WhatsApp campaign and back, through all four products | **Partly** | All four real programs, with a stand-in for Meta; run by hand, not in CI | WhatsApp itself |
| WhatsApp: campaigns, inbox, webhooks, agents | **Partly** | Real PostgreSQL, with local stand-ins for Meta and Claude; repeats, races, opt-outs and other tenants' keys | Meta and Claude themselves; the pages; the Docker files. [In detail](docs/WHATSAPP.md#what-is-tested) |
| Slack, Teams, Instagram, TikTok, web chat, and AI agents | **Partly** | Real PostgreSQL, with local stand-ins that answer as documented; outages, roles and other tenants' keys | The services and agent platforms themselves. [In detail](docs/CONNECT.md#what-is-tested) |
| Errors, logs and traces over OpenTelemetry | **Partly** | A local collector, once with all four products; nothing personal in what is sent | Datadog itself |
| n8n nodes | **Partly** | Automated tests with a stand-in for n8n | n8n itself |
| Mobile push, and the iOS and Android SDKs | **Partly** | Unit tests, with local stand-ins for Apple and Google | Apple's and Google's services, and real phones |
| Web push and the web SDK | **Partly** | The standard's own encryption example, and a simulated browser | Real browsers and push services |

Last checked: 2026-12-30.

## Installation

```bash
pip install pyoutreach            # the server command and the Python client
uv tool install pyoutreach        # only the server command, in its own environment
```

The package holds the `pyoutreach` server and a typed Python client with no dependencies. Wheels need no Rust: Linux and macOS on x86 and ARM, and Windows on x86, for Python 3.9 or later.

To run unreleased changes from `main`, install from the repository, which builds with Rust 1.94.1 or later:

```bash
pip install git+https://github.com/Mullassery/PyOutreach
uv tool install git+https://github.com/Mullassery/PyOutreach
```

WhatsApp, the other channels, AI agents, message outcomes, the versioned API and OpenTelemetry are not in `0.2.1` on PyPI yet. The [changelog](CHANGELOG.md) lists what is unreleased.

## Quick start

You need a Postgres database.

```bash
export DATABASE_URL=postgres://localhost/pyoutreach
export PYOUTREACH_API_KEYS='{"replace-with-a-long-random-key": {"name": "ops", "tenant_id": "6f1c1c1e-0000-4000-8000-000000000001", "role": "admin"}}'
pyoutreach serve
```

`serve` creates the tables, then runs the API and the workers on port 8088. To scale, run `pyoutreach api` and as many `pyoutreach worker` processes as you need. `pyoutreach --help` lists every setting. Open `http://127.0.0.1:8088/studio` for the Studio: journeys, reports and emails.

```python
from pyoutreach import Client

outreach = Client("http://127.0.0.1:8088", "replace-with-a-long-random-key")
outreach.update_customer("c-42", profile={"first_name": "Ann", "email": "ann@example.com"}, marketing={"email": True})
outreach.save_template("cart", "email",
    "<p>Hi {{ customer.first_name | default: 'there' }}, you left {{ event.items }} items.</p>",
    subject="Still interested?")

journey = outreach.create_journey("Abandoned cart", {
    "trigger": {"kind": "event", "event_type": "cart.updated"},
    "entry": "wait",
    "nodes": [
        {"id": "wait", "kind": "wait_for_event", "timeout_seconds": 3600, "on_timeout": "remind",
         "branches": [{"event_type": "order.placed", "next": "bought"}]},
        {"id": "remind", "kind": "message", "channel": "email", "template": "cart", "next": "done"},
        {"id": "bought", "kind": "exit", "reason": "ordered"},
        {"id": "done", "kind": "end"},
    ],
})
outreach.publish(journey["id"])
outreach.send_event("cart.updated", customer_id="c-42", data={"items": 3})
```

Email goes out once a provider is set with `outreach.set_email_provider(...)`; until then the journey runs and the message waits. [docs/API.md](docs/API.md) has the settings for each provider.

## Usage

A journey is JSON: a trigger, an entry step, and the steps it connects.

```json
{
  "trigger": {"kind": "event", "event_type": "trial.started"},
  "entry": "welcome",
  "nodes": [
    {"id": "welcome", "kind": "message", "channel": "email", "template": "welcome",
     "wait_for": "opened", "within": {"amount": 3, "unit": "days"},
     "on_timeout": "nudge", "next": "crm"},
    {"id": "nudge", "kind": "message", "channel": "push", "template": "nudge", "next": "crm",
     "wait": {"amount": 1, "unit": "days", "at": "09:30", "weekdays": ["mon", "tue", "wed", "thu", "fri"]}},
    {"id": "crm", "kind": "webhook", "url": "https://crm.example/api/leads",
     "body": {"id": "{{ customer.id }}", "plan": "{{ event.plan }}"},
     "signing_secret": "CRM", "save_as": "lead", "next": "renewal"},
    {"id": "renewal", "kind": "delay", "until": "event.trial_ends_at", "offset": -2, "unit": "days", "next": "offer"},
    {"id": "offer", "kind": "message", "channel": "email", "template": "upgrade", "topic": "offers", "next": "end"},
    {"id": "end", "kind": "end"}
  ]
}
```

That journey sends a welcome email and goes on as soon as it is opened, or nudges by push at half past nine on the next weekday where the customer lives. It then tells your CRM and keeps the answer, waits until two days before the trial ends, and sends an offer to customers who have not turned off offers.

Build the same journey on the canvas at `/studio`, or through the Python client or the HTTP API. [docs/API.md](docs/API.md) documents every step kind, trigger and setting.

### WhatsApp

Journeys, campaigns and conversations over WhatsApp's official API. **Alpha:** it is tested against a stand-in that answers as Meta documents, not against Meta itself, so begin with a test number. It is newer than the release on PyPI: [install from the repository](#installation).

| | |
|---|---|
| **Numbers** | Several per tenant, with quality and daily limit checked. Businesses can connect their own on a page, and keep using the WhatsApp Business app on their phone with its past conversations brought in |
| **Templates** | Write, change and delete them here, or fetch those you have at Meta. Each person gets their language if Meta approved it |
| **Messages** | Text, pictures, video, documents, buttons, lists, links, locations, contacts and reactions. Incoming orders, edits, deletions, and which advertisement someone came from |
| **Campaigns** | A check before the start, segments and holdouts, each person's best hour, and a daily number that grows only while it goes well. Pause, cancel, and results |
| **Safeguards** | Consent, quiet hours, contact limits and Meta's 24-hour window, checked before sending. Campaigns stop by themselves when too many opt out or Meta marks the number or template as bad |
| **Failures** | Webhooks are signed, stored before they are answered, and retried. A marketing message Meta held back is tried once more a day later. One that got no answer is marked `unknown`, never repeated by guessing |

1. Make an app with WhatsApp in Meta's developer dashboard, and put its token, app secret and a verify token in the server's environment.
2. Connect the number in the Studio under **WhatsApp**, and enter the address it shows as the webhook at Meta.
3. Write a template there, wait for Meta's approval, and use it:

```python
outreach.connect_whatsapp_template("spring", "spring_sale", "en_US",
    body={"1": "{{ customer.first_name | default: 'there' }}"})

outreach.create_campaign({
    "name": "Spring sale", "template": "spring", "audience_id": "<id>",
    "best_time": {"goal": "reply"},                     # each person at their hour
    "daily": {"first": 500, "grow_percent": 50},        # grows only while it goes well
    "watch": {"opt_out_percent": 3},                    # stops by itself
})
```

A person who writes STOP gets no more WhatsApp marketing. What became of each message shows on their timeline in Squid-CRM, and becomes audiences in PyCustomerHub. [docs/WHATSAPP.md](docs/WHATSAPP.md) has every step, and Docker files to run it.

### One inbox for people and AI agents

PyOutreach Connect brings every conversation into one inbox under one set of rules. Also **alpha**, tested against stand-ins only.

| Who | Where they write | Who can answer |
|---|---|---|
| **Customers** | WhatsApp, Instagram, TikTok, a chat on your website | A person, Claude, or an AI agent of yours |
| **Colleagues** | Slack, Microsoft Teams | A person, or an AI agent of yours |
| **AI agents of others** | MCP or A2A | They read and propose. They never write to a customer |

- **For your team**: assignment, notes, search, quick replies, files, pinning, replies scheduled for later, live updates, and handover to sales, which becomes a task in Squid-CRM.
- **Answers without a person**: only about topics you name, only so many a day, and the first one each day says that it is automatic. An answer to a customer that mentions prices or payment, or has a link you did not give, waits for a person.
- **Kept apart**: customers, colleagues and agents are different identities, with their own roles and permissions. A colleague never becomes a customer who gets marketing.
- **Limits**: messages, looks by Claude and questions to agents are counted by month, and can be capped per tenant.

```python
outreach.add_channel("slack", "Company Slack", "T024BE7LD",
    token_env="PYOUTREACH_SECRET_SLACK_BOT", secret_env="PYOUTREACH_SECRET_SLACK_SIGNING")

outreach.register_agent("orders", "Order help", "a2a", "https://agents.example/orders",
    parties=["customer"], may_answer=False)             # its answers are drafts
```

There are also [nodes for n8n](integrations/n8n-nodes-pyoutreach). [docs/CONNECT.md](docs/CONNECT.md) has every channel and agent platform.

### How it fits

PyOutreach works on its own, keeping its own customers. It is also the journey engine of the [Mullassery MarTech stack](https://github.com/Mullassery/Mullassery), where audiences reach it from the CDP through PyReverseETL:

```
PyCustomerHub ──audience changes──▶ PyReverseETL ──signed webhook, retries, DLQ, replay──▶ PyOutreach
      ▲                                                                                       │
      └──────────────── profile and consent lookups (read on demand, never copied) ──────────┘
```

PyCustomerHub knows who the customer is; PyOutreach decides what happens next. What became of each message goes back through PyReverseETL to PyCustomerHub and to Squid-CRM's timeline. No product reads another's database: they share [versioned contracts](schemas/shared/README.md). Real-time events, merges and erasures come from PyCustomerHub directly, in its signed webhook.

| | |
|---|---|
| [PyCustomerHub](https://github.com/Mullassery/PyCustomerHub) | Optional. Profiles, identity, events, audiences and consent decisions. When it is set, profiles are read from it, never copied |
| [PyReverseETL](https://github.com/Mullassery/PyReverseETL) | Carries PyCustomerHub's audience changes here incrementally, with retries and replay. Also syncs warehouse audiences, or posts to a journey's address |
| [PyConsent](https://github.com/Mullassery/PyConsent) | Consent records, applied by the same rules here as everywhere in the stack |
| [PyDSR](https://github.com/Mullassery/PyDSR) | Data subject requests |
| [Squid-CRM](https://github.com/Mullassery/Squid-CRM) | People and opportunities, through PyCustomerHub or with its own signed webhook. Shows messages and answers on the person's timeline |
| [PyTagShield](https://github.com/Mullassery/PyTagShield) | Website and app events, after consent and minimization, for analytics and journeys |
| [PyTagManager](https://github.com/Mullassery/PyTagManager) | Tag checks; its events reach PyOutreach through PyTagShield |
| [PyPrivacyCore](https://github.com/Mullassery/PyPrivacyCore) | Validates PyOutreach's record of processing |
| [OmniPilot](https://github.com/Mullassery/OmniPilot) | Checks on real devices that a journey's pushes arrive and taps are reported. Not in our automated tests |

## Documentation

- [docs/API.md](docs/API.md): every endpoint, the journey format, waits, best send times, triggers, the Studio, experiments and reports
- [docs/INTEGRATIONS.md](docs/INTEGRATIONS.md): PyCustomerHub, Squid-CRM, PyReverseETL, PyTagShield, PyConsent, PyDSR, PyPrivacyCore, webhooks in and out, and delivery contracts
- [docs/WHATSAPP.md](docs/WHATSAPP.md): setting up WhatsApp at Meta and here, campaigns, the inbox, AI agents, Docker, running it
- [docs/CONNECT.md](docs/CONNECT.md): web chat, Instagram, TikTok, Slack, Teams, and connecting AI agents
- [docs/OBSERVABILITY.md](docs/OBSERVABILITY.md): errors, logs and traces in Datadog or another tool
- [integrations/n8n-nodes-pyoutreach](integrations/n8n-nodes-pyoutreach): nodes for n8n
- [docs/PUSH.md](docs/PUSH.md): web, Android and iOS push
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): how it works, the guarantees it gives, and why
- [docs/STATUS.md](docs/STATUS.md): checklist, test evidence and known limitations

## Known issues and deferred work

- One email provider per tenant. Its bounce and complaint reports need [setting up](docs/INTEGRATIONS.md#email-providers-reports).
- Nothing is deleted by age until you set an archive policy; until then it is kept until the person is erased.
- Opens are counted from an image, which mail scanners and privacy features load too, so opens and clicks run high.
- WhatsApp has no carousel templates, and voice messages are not written down. TikTok carries text only. Posts and comments on Instagram and TikTok are not read.
- The Studio is tested in a desktop browser and is in English only.

The full list is in [docs/STATUS.md](docs/STATUS.md#known-limitations).

## Contributing

Issues and pull requests are welcome on [GitHub](https://github.com/Mullassery/PyOutreach). To run the tests:

```bash
export DATABASE_URL=postgres://localhost/postgres   # each test creates its own database
cargo test
cargo clippy --all-targets -- -D warnings
```

The Python package's tests run the installed server: `pip install .` then `PYOUTREACH_TEST_DATABASE_URL=... python tests/python/test_pyoutreach.py`.

Ideas were studied from other journey, messaging and inbox products. No code was taken from any of them.

## Related projects

- [PyCustomerHub](https://github.com/Mullassery/PyCustomerHub): profiles, identity, audiences and consent decisions that feed PyOutreach's journeys
- [PyReverseETL](https://github.com/Mullassery/PyReverseETL): warehouse audiences synced into journeys
- [PyTagShield](https://github.com/Mullassery/PyTagShield): consent-gated website and app events
- [Squid-CRM](https://github.com/Mullassery/Squid-CRM): people and opportunities
- [Browse all projects](https://github.com/Mullassery)

## Privacy declaration

[`privacy/processing.yaml`](privacy/processing.yaml) declares what this software does with personal data, in [PyPrivacyCore](https://github.com/Mullassery/PyPrivacyCore) format: data categories, purposes, sources, destinations and the legal basis the code enforces. Decisions that belong to whoever deploys it are left for the deployment to fill in. [PyDSR](https://github.com/Mullassery/PyDSR) reads the same file to decide which systems a data-subject request must reach.

## License

This project is licensed under the [Apache License 2.0](LICENSE).
