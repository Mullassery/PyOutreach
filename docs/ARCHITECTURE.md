# Architecture

One Rust binary and one Postgres database. There is no Kafka, Redis or separate workflow engine: Postgres already provides the transactions, locks and queues that a journey needs, and one system is easier to run and to recover.

```
events, audiences,          ─► intake ─► executions ─► runner ─► outbox ─► gate ─► email, push, WhatsApp, webhook
journey addresses, schedules,    │                       │                   │
finished journeys            quarantine             webhook steps   restrictions, consent, topics, limits, quiet hours
```

## Guarantees

**A step happens once.** A worker claims an execution with a lease and a fencing token. Each step is one transaction that records the step, moves the execution and queues any message. If the worker dies, nothing of that step happened and another worker repeats it. A worker that lost its lease cannot commit.

**A message is created once.** It is queued in the same transaction as the step that caused it.

**A message is not sent twice by guessing.** It is marked `sending` before the network call. If the answer is lost, it is resent only where the route that message took discards duplicates: a delivery address with `PYOUTREACH_DELIVERY_DEDUPLICATES=1`, never an email provider or a push platform. Otherwise it becomes `unknown`, which is visible and never reported as sent.

**Events are not missed.** An event that arrives just before a wait begins still counts, because each customer's events are numbered and a step looks back to where the previous one read.

**Published versions never change.** The database refuses updates to them. Customers finish on the version they entered.

**A wait is decided once.** The time a step's own wait ends is stored when it begins, so a change to the profile or a restart does not move it.

**A follow-on journey is never missed.** Finishing a journey records a signal in the same transaction, and the signal is only removed once the journeys that follow it have been offered the customer.

**A call to another system is made outside the transaction.** It carries the same idempotency key on every retry, so the receiver can drop repeats, and its answer is only kept if the step then commits.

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
| Schedules page through customers in the worker | No cron service to run, and a run that stops part way carries on where it stopped |
| Journey addresses are random secrets, stored hashed | Another system needs no API key, and a leaked database does not leak the addresses |
| Missing template values are errors | "Hi ," reaches customers; a failed message reaches you |
| The Studio is plain JavaScript embedded in the binary | Nothing to build or host separately, and it can only do what the API allows its key |
| A WhatsApp campaign is a journey | One engine decides who gets what and that each gets it once. A campaign only adds pausing and its own results |
| Replies have their own queue | A person's answer has no journey run, and must not wait behind a campaign. The same lease and "never send twice by guessing" rules apply |
| Agents propose, people approve | A language model can be talked into things. It has no tool that sends, so there is nothing to talk it into. Answering without a person is off by default, and fixed rules decide which answers may go |
| Every channel and every agent platform sits behind one small interface | Rules, inbox, retries and limits are written once. What is particular to Slack or to A2A stays in its adapter (`src/connect`) |
| Customers, colleagues and agents are different kinds of identity | A colleague asking about a data sync must not become a customer who gets marketing |
| Others read what became of messages; nothing reads our tables | `GET /v1/message-outcomes` has a stable order and ids, so a reader can stop and carry on |
| The versioned API wraps the existing one | One set of rules for both, and nothing that used `/v1` breaks |
| Webhook items are stored, then processed | Meta sends many at once and gives up on a slow answer. A stored item can be retried and looked at |
| Canvas positions live in the draft as `layout` | One document to save and version; the runner ignores it |
| Best send time blends a customer's hours with everyone's | Most customers have a handful of opens. Their own pattern takes over as it grows |
| Adaptive experiments use Thompson sampling with a floor | It moves people to the likely winner smoothly, and the floor keeps every variant learning. Assignments are stored so nobody switches |
| Weekdays and weekends are learned apart, leaning on every day | Many people read at different hours at the weekend. Splitting the data halves it, so a kind of day with little data falls back first on the customer's own every-day habits, then on everyone's. Otherwise someone else's weekday habit could outscore a customer's own Sunday hour |
| Late events count only inside a stated window | By default an event counts only if it arrived in time, so a decision never depends on when a worker ran. `late_minutes` waits a known time longer instead of changing past decisions |
| Reports stay computed on read; late data needs no rebuild | There is nothing to backfill into: a late event is in every report the moment it is stored. A freshness report says how far behind data runs, and the overview stops calling still-filling days unusual |
| Finished history moves to archive tables in the same database | Months-long journeys pile up runs that are never read again. Moving them keeps the working tables small without a second store to run. Every check that must see the past (re-entry, entry keys, late opens, unsubscribe links, privacy) reads both |
| Archiving a journey lets people finish by default | Stopping someone half way through a sequence is a decision, not housekeeping. `cancel` is there when it is wanted |
| Old events lose their data but keep their id | The id is what recognises a repeat delivery months later. The data is only needed while a run that might look back at it is going |
| Backfill never touches journeys | A history load that started journeys would message people about the past. Only `POST /v1/events` moves journeys, and triggers can refuse old events with `max_event_age_hours` |

Dittofeed, Adobe Journey Optimizer, Braze Canvas, Iterable, Customer.io, Laudspeaker, Novu and OpenBSP were studied for concepts. No code was taken from any of them.

## Code

`src/lib.rs` describes each module. `migrations/` holds the schema. `tests/runtime.rs` covers the engine, `tests/features.rs` data safety, audiences, sandboxes, templates and delivery, `tests/privacy.rs` consent and erasure, `tests/studio.rs` the Email Studio and adaptive experiments, `tests/analytics.rs` the reports, `tests/timing.rs` waits, best send times, digests, webhook steps and the scheduled, webhook and journey-finished triggers, `tests/whatsapp.rs` WhatsApp, conversations, campaigns and agents, `tests/connect.rs` the other channels and agent platforms, `tests/telemetry.rs` what is sent to observability tools, `tests/python` the installed package, and `tests/integration` the other repositories' real packages.
