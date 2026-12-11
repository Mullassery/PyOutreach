# Architecture

One Rust binary and one Postgres database. There is no Kafka, Redis or separate workflow engine: Postgres already provides the transactions, locks and queues that a journey needs, and one system is easier to run and to recover.

```
events, audiences ─► intake ─► executions ─► runner ─► outbox ─► gate ─► email, push, webhook
                       │                                          │
                   quarantine                     restrictions, PyConsent, PyCustomerHub, limits
```

## Guarantees

**A step happens once.** A worker claims an execution with a lease and a fencing token. Each step is one transaction that records the step, moves the execution and queues any message. If the worker dies, nothing of that step happened and another worker repeats it. A worker that lost its lease cannot commit.

**A message is created once.** It is queued in the same transaction as the step that caused it.

**A message is not sent twice by guessing.** It is marked `sending` before the network call. If the answer is lost, it is resent only where the route that message took discards duplicates: a delivery address with `PYOUTREACH_DELIVERY_DEDUPLICATES=1`, never an email provider or a push platform. Otherwise it becomes `unknown`, which is visible and never reported as sent.

**Events are not missed.** An event that arrives just before a wait begins still counts, because each customer's events are numbered and a step looks back to where the previous one read.

**Published versions never change.** The database refuses updates to them. Customers finish on the version they entered.

**One customer is handled in order.** Intake, entry, merges, contact limits, restrictions and erasure take the same per-customer lock.

## Decisions

| Decision | Why |
|---|---|
| Sole owner of journeys | Two engines could message one person about the same thing. PyCustomerHub's was temporary |
| A sandbox is its own tenant | Tenant isolation is already enforced on every query, and live workers skip sandboxes |
| Profiles are fetched, not copied | PyCustomerHub stays the one copy to correct or erase |
| PyConsent's rules run here too | A withdrawal works even if PyCustomerHub is slow, and the stack gives one answer. The Rust port must pass PyConsent's own conformance vectors |
| Erased people are kept as fingerprints | Without this, the next sync would bring them back |
| Suspicious data is kept aside, not refused | A sender that gets an error retries or drops the data. Quarantine lets someone fix it |
| Missing template values are errors | "Hi ," reaches customers; a failed message reaches you |

Dittofeed, Adobe Journey Optimizer, Braze Canvas, Iterable and Customer.io were studied for concepts. No code was taken from any of them.

## Code

`src/lib.rs` describes each module. `migrations/` holds the schema. `tests/runtime.rs` covers the engine, `tests/features.rs` data safety, audiences, sandboxes, templates and delivery, `tests/privacy.rs` consent and erasure, `tests/python` the installed package, and `tests/integration` the other repositories' real packages.
