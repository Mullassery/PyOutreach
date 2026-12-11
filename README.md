# PyOutreach

Self-hosted customer journey orchestration on Postgres. A journey waits, branches, reacts to what customers do, and sends email, push, SMS and WhatsApp messages. It survives crashes and restarts, and it never sends a message that consent does not allow.

PyOutreach is the journey engine of the [Mullassery MarTech stack](https://github.com/Mullassery/Mullassery), and the only one in it. It also works on its own.

> **Status: alpha.** The engine, API, push SDKs and integrations are built and tested. There is no visual designer or analytics yet. [docs/STATUS.md](docs/STATUS.md) lists what is done, what has been tested and how, and what is missing.

## Install

```bash
pip install git+https://github.com/Mullassery/PyOutreach     # needs Rust
uv tool install git+https://github.com/Mullassery/PyOutreach  # the server command only
```

The package holds the `pyoutreach` server command and a typed Python client with no dependencies. The Wheels workflow builds wheels for Linux, macOS and Windows that need no Rust. It is not on PyPI yet.

## Start

```bash
export DATABASE_URL=postgres://localhost/pyoutreach
export PYOUTREACH_API_KEYS='{"replace-with-a-long-random-key": {"name": "ops", "tenant_id": "6f1c1c1e-0000-4000-8000-000000000001", "role": "admin"}}'
pyoutreach serve
```

`serve` creates the tables, then runs the API and the workers. To scale, run `pyoutreach api` and as many `pyoutreach worker` processes as you need. `pyoutreach --help` lists every setting.

```python
from pyoutreach import Client

outreach = Client("http://127.0.0.1:8088", "replace-with-a-long-random-key")
outreach.save_template("cart", "email",
    '<p>Hi {{ profile["core/person@1.0"].first_name | default: "there" }}, you left {{ event.items }} items.</p>',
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
outreach.send_event("cart.updated", customer_id="...", data={"items": 3})
```

## What it does

| | |
|---|---|
| **Journeys** | Event, audience and API triggers; delays, conditions, splits, waiting for events with a timeout; re-entry rules; drafts and immutable published versions |
| **Durability** | One database transaction per step, leases, retries with a dead-letter state, and no message created twice |
| **Sandboxes** | Rehearse a journey against test customers with a clock you control. Promote exactly what was rehearsed |
| **Wrong data** | Event contracts, quarantine with correct-and-release, entry limits, and undoing a whole bad load |
| **Audiences** | Sync or import, share between journeys, retire safely |
| **Templates** | Versioned [Liquid](https://shopify.github.io/liquid/) templates for every channel. A missing value stops the message instead of sending "Hi ," |
| **Email** | SendGrid, Postmark, Mailgun, Resend, or any SMTP server (Amazon SES included) |
| **Push** | Web, Android and iOS, with [SDKs](sdks) that report what was displayed and clicked |
| **Consent** | [PyConsent](https://github.com/Mullassery/PyConsent) records and PyCustomerHub decisions, checked just before every send |
| **Data requests** | [PyDSR](https://github.com/Mullassery/PyDSR) access, portability, erasure, restriction and objection |

## Documentation

- [docs/API.md](docs/API.md): journeys, endpoints and payloads
- [docs/INTEGRATIONS.md](docs/INTEGRATIONS.md): PyCustomerHub, PyReverseETL, PyConsent, PyDSR and delivery contracts
- [docs/PUSH.md](docs/PUSH.md): setting up web, Android and iOS push
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md): how it works, and why
- [docs/STATUS.md](docs/STATUS.md): checklist, test evidence and known limitations

## Development

```bash
export DATABASE_URL=postgres://localhost/postgres   # tests create their own databases
cargo test
```

Licensed under Apache-2.0.
