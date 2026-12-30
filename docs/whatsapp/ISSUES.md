# WhatsApp: known failures and gaps

Found on 2026-12-30 by checking every place where WhatsApp meets the rest of
PyOutreach, and by following a person through all four tools:

```
Squid-CRM ─► PyCustomerHub ─► PyReverseETL ─► PyOutreach ─► WhatsApp
    ▲                                              │
    └────────────── PyReverseETL ◄─────────────────┘  what became of each message
```

Written before anything was fixed. The state is changed as each one is done.
**Open**: not fixed. **Fixed**: fixed, with a test that failed before. **Fixed,
no test**: fixed and only checked by hand. What OpenBSP has and we lack is in
[OPENBSP_COMPARISON.md](OPENBSP_COMPARISON.md).

## 1. Failures in PyOutreach

| | What goes wrong | Effect | State |
|---|---|---|---|
| F1 | Cancelling a campaign leaves its queued messages. A person's run ends as soon as their message is queued, and only messages of unfinished runs were cancelled | **People get messages from a cancelled campaign** | Fixed |
| F2 | An answer from the inbox asks only PyOutreach about restrictions, never PyCustomerHub | **A person restricted in PyCustomerHub can still be written to.** Marketing templates are always refused there, even with permission | Fixed |
| F3 | With PyCustomerHub, a new sender is looked up in PyOutreach's own `customers` table, which is then empty | Their conversation is never linked, so no journey hears of it | Fixed |
| F4 | An opt-out in WhatsApp stays in PyOutreach | PyCustomerHub still says yes to other tools | Fixed |
| F5 | Squid-CRM's calling code is ignored: `+49` and `170 1234567` arrive as `170 1234567` | Wrong number, or none | Fixed |
| F6 | An answer to a message is recorded only as `whatsapp.received` | `message.replied` is never counted: reports, attribution and Squid-CRM show no replies | Fixed |
| F7 | An opt-out does not say which message it followed | No unsubscribe rate for WhatsApp; Squid-CRM does not show it | Fixed |
| F8 | The daily limit is read from `messaging_limit_tier`, which Meta has deprecated in favour of `whatsapp_business_manager_messaging_limit` | No limit is applied here once Meta drops the field | Fixed |
| F9 | A sender is matched only if the stored number has its country code, and only in the default place, ignoring `country_code` and `phone_path` | Conversations stay unlinked | Fixed |
| F10 | `whatsapp` is not accepted as a channel in a customer's preferences | The choice cannot be recorded or withdrawn through that API | Fixed |
| F11 | The preference page offers only email | Nobody can turn WhatsApp off there | Fixed, no test |
| F12 | The journeys report in the Studio shows email numbers only | A WhatsApp journey looks as if it sent nothing | Fixed, no test |
| F13 | A campaign's reasons for failure disappear when its history is archived | Old results are incomplete | Fixed |
| F14 | Messages held by a paused campaign expire after 24 hours | A campaign paused over a weekend loses its people | Fixed |

## 2. Squid-CRM

| | What is missing | Effect | State |
|---|---|---|---|
| S1 | Takes only what happened to a journey's message. Incoming WhatsApp messages and answers from the inbox are not `message.*` events of a journey | The timeline shows half of a conversation | Fixed |
| S2 | Summary fields exist for email only (`emailsSent`, `lastEmailedAt`) | Nobody can filter by WhatsApp outcome | Fixed |
| S3 | `unsubscribed` does not say from which channel | A WhatsApp opt-out reads as an email one | Fixed |
| S4 | The view PyReverseETL reads has to be typed in by hand | Easy to get wrong | Fixed |
| S5 | The person form leaves the calling code empty | See F5 | Fixed |

## 3. PyCustomerHub

| | What is missing | Effect | State |
|---|---|---|---|
| H1 | Ignores Squid-CRM's calling code, as PyOutreach does | See F5 | Fixed |
| H2 | A phone number from Squid-CRM is stored in the profile but is no identity, so `GET /profiles/by-identity` cannot find it. Making it one would merge people who share a phone, so it needs a lookup that reads the profile instead | F3 cannot be fixed for these people | Fixed |
| H3 | With `PCH_CONSENT_MODE=canonical`, PyConsent has no purpose for WhatsApp; the older check by purpose is used | Works, but permission is not in the `consent.v1` record. Needs a purpose in PyConsent first | Open |

It needs nothing new to be told of an opt-out: `POST /consent` already takes the
purpose `whatsapp`.

## 4. PyReverseETL

| | What is missing | Effect | State |
|---|---|---|---|
| R1 | Writing people to Squid-CRM drops the calling code | See F5 | Fixed |
| R2 | The dead-letter queue keeps whole rows | Whoever syncs phone numbers has them there too. The rows for WhatsApp outcomes therefore carry ids only | No change needed for WhatsApp |

Audiences carry ids, not numbers, so that route needs no change for WhatsApp.

## 5. Triggers

How each one starts something, and what happens when it repeats, comes late, or
the other tool is down.

| Trigger | Repeats | Late or down | Finding |
|---|---|---|---|
| Scheduled journey or campaign | One entry per person and run | Missed runs become one | T1, T2 |
| Event (`POST /v1/events`, WhatsApp, email) | Same `event_id` counts once | `max_event_age_hours` | None |
| Journey's own address | Same key or same body counts once | The caller has to retry | T3 |
| PyCustomerHub's signed notices | Same event counts once | Wait in its outbox until taken | None |
| Squid-CRM's signed webhook | Dated, so an older change never wins | Squid-CRM retries, then lists it as failed | T3 |
| PyReverseETL, on a schedule | Idempotency store, and dated rows here | Sent in the next run | T2 |
| Meta's webhooks | Same item counts once | Stored first, then retried 8 times | None |

| | What goes wrong | Effect | State |
|---|---|---|---|
| T1 | "Everyone" means the customers stored in PyOutreach. With PyCustomerHub there are none | The campaign or schedule runs, reaches nobody and reports no problem | Fixed |
| T2 | A campaign's schedule and PyReverseETL's are separate. A campaign at 9:00 uses the audience as it was at the last sync | People who left or joined since are missed, without a hint | Fixed |
| T3 | Squid-CRM's `automation.triggered` is ignored on the signed route. On the journey's own address it works, protected only by the secret in the address | A sales rule cannot safely start a journey | Fixed |

## 6. Repeats and identity

Every person, message and event must keep one id, whichever tools are connected.
Checked by reading each hop; the "State" column says which are also tested.

Sound: events, WhatsApp items and replies take their id from the source, so a
retry counts once. Journeys queue one message per step. PyCustomerHub skips an
`event_id` it has processed. Squid-CRM skips an `event_id` already on a message.

| | What goes wrong | Where | State |
|---|---|---|---|
| D1 | A person is known by their Squid-CRM id when it is connected directly, and by their PyCustomerHub profile id otherwise. Changing the setup makes them two people | PyOutreach, PyCustomerHub | Fixed |
| D2 | Two profiles with one phone number get a campaign twice | PyOutreach | Fixed |
| D3 | An automation run that Squid-CRM tries again has a new event id | Squid-CRM, PyOutreach | Fixed |
| D4 | An opt-out whose answer was lost is written to the consent history twice. The decision itself stays right | PyCustomerHub | Fixed |
| D5 | What was already sent is recognised by a hash that Rust may change between releases. After an upgrade everything could be sent again once | PyReverseETL | Fixed |
| D6 | With both Squid-CRM's own WhatsApp connection and PyOutreach on one number, a message shows twice | Squid-CRM | Documented |

## 7. Outages, restarts and retries

Sound: everything to be sent is in the database before it is tried. Without a
connection it is tried again, at most ten minutes apart. A scheduled run saves
the last person it reached and carries on from there. A worker that dies gives
its work back after a minute.

| | What goes wrong | State |
|---|---|---|
| L1 | A message waits 24 hours and a reply 2, whatever the outage. Neither can be changed | Fixed |
| L2 | A journey gives up on a person after about 45 minutes without PyCustomerHub. It can go on from where it was, but only one person at a time | Fixed |
| L3 | A message that expired, failed or got no answer cannot be sent again | Fixed |
| L4 | No one place shows what waits, why, since when, and what gave up | Fixed |

What stays: WhatsApp has no way to recognise a repeated send. When its answer is
lost, the message is marked `unknown` and not repeated by itself, because the
person could get it twice. A later delivery report settles it.

### Push to iOS, Android and browsers

| | What goes wrong | State |
|---|---|---|
| P1 | Once one of a person's devices takes a push, another whose platform was unreachable is never tried again | Fixed |
| P2 | One lost answer makes the whole push `unknown`, although a repeat replaces the first on the phone | Fixed |
| P3 | A push that is sent again skips devices that failed before, and so reaches nobody | Fixed |
| P4 | A phone that is off gets a push for 24 hours, whatever the tenant's message lifetime | Fixed |
| P5 | "Displayed" and "clicked" are lost when the phone cannot reach PyOutreach at that moment | Fixed |

OmniPilot is the tool for checking on a real or simulated phone that a push
appears once and its tap is reported. That check has not been made: it needs a
phone, an emulator or a simulator, and Apple's and Google's keys.

## 8. Observability

| | What is missing | State |
|---|---|---|
| O1 | None of the four tools can send its errors, logs and traces to Datadog or another tool in one common way | Fixed |
| O2 | A message cannot be followed from one tool to the next | Fixed. A queued message is a trace of its own, found by its id |

## 9. Not verified

| | Why |
|---|---|
| V1 | Meta itself: needs a business account |
| V2 | The Docker files: the Docker service was not running |
| V4 | Studio pages have no automated tests |

No longer on this list: the four tools running together. `tests/integration/test_whatsapp_loop.py` takes one person from Squid-CRM to a WhatsApp campaign and back, with all four real programs and a stand-in for Meta.
