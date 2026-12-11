# Status

## Checklist

| Stage | State |
|---|---|
| 1. Audit and architecture | Done |
| 2. Core runtime | Done |
| 3. Visual designer | **Not started.** Journeys are JSON, with a validation endpoint |
| 4. Behavioural orchestration | Done: event waits, keys, re-entry, audiences, sandboxes, data safety |
| 5. Messaging and governance | Done: templates, email, push, consent, restrictions, limits. SMS and WhatsApp go through a webhook. No quiet hours |
| 6. Analytics and debugger | **Partly.** Each run can be inspected through the API. No reports and no screens |
| 7. Fragments, experiments, holdouts, simulation, AI copilot | **Partly.** Splits and sandbox rehearsal only |

## What has been tested

| | How |
|---|---|
| Engine, races, a crash at each step, four scenarios (abandoned cart, onboarding, renewal, frequency control) | `cargo test` on real Postgres |
| Server killed again and again under load | 150 customers, 300 messages, 24 kills, 83 deliveries cut off before the answer: every message created once and sent, repeats carry the same id |
| PyCustomerHub | Its real API and worker in both directions: events, audiences, merges, consent and erasure, and with each part down in turn. Kafka was librdkafka's built-in test broker |
| PyReverseETL | The real command, syncing incrementally from a real table |
| PyConsent | Its 31 conformance vectors, and random histories compared with its own ledger |
| PyDSR | Its real orchestrator over HTTP |
| Package | Wheels built and installed with pip and uv in CI, on Linux and macOS (x86 and ARM) and Windows |
| Web SDK | Node, with a simulated browser |
| Android SDK | Compiled, and run under Robolectric (Android 6 and 14) |
| iOS SDK | Compiled, and unit tested on macOS |
| Web push encryption | The worked example in RFC 8291 |

**Not tested with the real service:** Apple, Google, browser push services and the email providers. The tests use local stand-ins, because real ones need your accounts. Try each with a test customer first.

## Known limitations

- Bounces and spam complaints from email providers are not read. Rely on the provider's own suppression list.
- One email provider per tenant.
- PyConsent records cannot permit SMS, push or WhatsApp, because its taxonomy has no purpose for them. PyCustomerHub must.
- `transactional` is trusted: nothing checks that such a message really is.
- Event data, rendered messages and executions are kept until the person is erased. There is no automatic retention period yet.
- A template loop over a very long list is not limited. Only admins can save templates.
- PyCustomerHub support needs a version with `docs/PYOUTREACH.md` in it. Earlier ones have no `POST /consent/decisions`, so every message would be held.
