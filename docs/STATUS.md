# Status

Beta, except what is listed under "Not tested with the real service", which is alpha.

## Checklist

| Stage | State |
|---|---|
| 1. Audit and architecture | Done |
| 2. Core runtime | Done |
| 3. Visual designer | Done: a journey canvas and the Email Studio at `/studio`. Validation, publishing, versions, results and runs on the canvas |
| 4. Behavioural orchestration | Done: event, webhook, schedule and journey-finished triggers; event waits, keys, re-entry, audiences; waits on any step, by interval, local time, weekday or a date in the data; going on once a message was sent, delivered, opened or clicked, with late reports counted and scanner opens left out; condition steps that ask whether an earlier message was opened; digests; webhook steps; sandboxes; data safety |
| 5. Messaging and governance | Done: templates, the Email Studio with brands, shared sections, approval and test sends, email, push, consent, topics and a preference page, restrictions, limits, quiet hours. WhatsApp through Meta's Cloud API, with campaigns and an inbox, and web chat, Instagram, TikTok, Slack and Teams (alpha). SMS goes through a webhook |
| 6. Analytics and debugger | Done: report screens for every report, step results on the canvas, and each run's path lit up with its steps. Late data counts as it comes; history loads by backfill; a freshness report says from when numbers are still filling in |
| 7. Fragments, experiments, holdouts, simulation, AI copilot | **Partly.** Shared email sections, email variants with fixed or adaptive (Thompson sampling) splits, send times learned per customer for weekdays and weekends, journey holdouts, splits and sandbox rehearsal. For WhatsApp conversations, drafts by an assistant or by agents over MCP or A2A, which a person approves, and answers without a person within topics you allow. No AI copilot for journeys |

## What has been tested

| | How |
|---|---|
| Engine, races, a crash at each step, four scenarios (abandoned cart, onboarding, renewal, frequency control) | `cargo test` on real Postgres |
| Journeys over months | Waits of up to a year across month ends and clock changes; a worker dying at month 2; a new version published mid-way; events reported days late or replayed months later; 300 customers waking together after three months under four workers; pauses longer than a wait; archiving running beside busy workers. Each message is sent once and no one enters twice |
| Server killed again and again under load | 150 customers, 300 messages, 24 kills, 83 deliveries cut off before the answer: every message created once and sent, repeats carry the same id |
| PyCustomerHub | Its real API and worker in both directions: events, audiences, merges, consent and erasure, and with each part down in turn. Kafka was librdkafka's built-in test broker |
| PyReverseETL | The real command, syncing incrementally from a real table; and the whole route, from an event in PyCustomerHub to a sent message, with a merge, an erasure and PyOutreach being away |
| PyConsent | Its 31 conformance vectors, and random histories compared with its own ledger |
| PyDSR | Its real orchestrator over HTTP |
| WhatsApp | A local stand-in for Meta and Claude: [in detail](WHATSAPP.md#what-is-tested) |
| Other channels and AI agents | Local stand-ins for each: [in detail](CONNECT.md#what-is-tested) |
| Errors, logs and traces | A local stand-in for a collector |
| Package | Wheels built and installed with pip and uv in CI, on Linux and macOS (x86 and ARM) and Windows |
| Web SDK | Node, with a simulated browser |
| Android SDK | Compiled, and run under Robolectric (Android 6 and 14) |
| iOS SDK | Compiled, and unit tested on macOS |
| Web push encryption | The worked example in RFC 8291 |

**Not tested with the real service, so alpha:** Apple, Google, browser push services, the email providers, Meta's WhatsApp and Instagram, TikTok, Slack, Teams, Claude, and other agent platforms. The tests use local stand-ins, because real ones need your accounts. Try each with a test customer first.

## Known limitations

- WhatsApp has [its own list](WHATSAPP.md#known-limits).
- Email providers' reports need `webhook_secret_env`; without it bounces and complaints are not known here. They were tested with requests signed the way each provider documents, not by the providers themselves.
- An address suppressed here is kept as a fingerprint, so it can be checked and removed but not listed. Suppressing an address does not tell PyCustomerHub.
- One email provider per tenant.
- PyConsent records cannot permit SMS, push or WhatsApp, because its taxonomy has no purpose for them. PyCustomerHub must.
- `transactional` is trusted: nothing checks that such a message really is.
- Archiving is off until a tenant sets an archive policy. Then finished runs move to the archive without their rendered content, and old event data is cleared, but archived runs, their message status and event ids are kept until the person is erased or `delete_history_after_days` deletes them. The audit log is never deleted.
- Archiving moves at most 500 runs per tenant per batch and 50 tenants per hourly sweep. A first sweep over years of history takes several hours to catch up.
- A template loop over a very long list is not limited. Only admins can save templates.
- Scheduled journeys for `everyone` reach only the customers kept in PyOutreach. With PyCustomerHub, schedule an audience.
- Waiting for `delivered` needs the provider's reports. Opens are counted from an image, which mail scanners and privacy features load too. Those in the first two minutes and Apple Mail's are recorded apart and can be left out of journeys, but reports of opens still include them and run high.
- A webhook step calls one address per step and keeps up to 64 KB of its answer. Calls to one server are limited per tenant and minute; the limit is per server name, so two names for one server count apart.
- A journey's own address takes 600 posts a minute unless set otherwise, whoever sends them. Keep it secret, and make a new one if it leaks.
- Erasing a person removes them from past reports too.
- Best send times learn by hour, for weekdays and weekends apart, not for each day of the week. Weekend is Saturday and Sunday everywhere. They learn from opens, clicks and answers, which mail apps and scanners can blur; scanner opens are left out only when they come within two minutes of sending or the provider marks them. Everyone's pattern is worked out at most hourly per time zone, per server.
- A backfill records history for analytics only. To replay late events into journeys that are still waiting, send them to `POST /v1/events`; a journey that already decided does not change its mind. A backfill of 100,000 rows takes minutes, row by row.
- Asking whether an earlier message was opened looks at the last message that step sent in this run. A step that sends again in a loop is asked about its latest message.
- An adaptive experiment shifts people between variants, so its report's confidence intervals are a guide, not a test. It steers by opens or clicks, not conversions.
- The Studio is tested in a desktop browser. On a phone the canvas works but is cramped. It is in English only.
- An email variant with its own content can only be edited in the code view.
- PyCustomerHub support needs a version with `docs/PYOUTREACH.md` in it. Earlier ones have no `POST /consent/decisions`, so every message would be held.
