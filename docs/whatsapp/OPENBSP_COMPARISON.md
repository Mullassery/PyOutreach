# OpenBSP and PyOutreach, feature by feature

Compared on 2026-12-30 from OpenBSP's source: open-bsp-api `9135820`,
open-bsp-ui `b4a7205`, n8n-nodes-openbsp `ab865d3`. PyOutreach does not use or
need OpenBSP. Everything below is PyOutreach's own code.

**Yes**: built and tested, but only against stand-ins for Meta, Slack,
Microsoft and TikTok. Nothing here has met the real services yet.
**Part**: some of it. **No**: missing. **Other way**: done differently, on
purpose.

## The number

| Feature | OpenBSP | PyOutreach |
|---|---|---|
| Connect with ids and token, check, quality, daily limit | Yes | Yes |
| Hold sending when Meta says so | Yes | Yes |
| Embedded Signup, and links to send to a client for it | Yes | Yes. Needs your own approved Meta app |
| Use a number that is also in the phone app (coexistence) | Yes | Yes |
| Several numbers per tenant | Yes | Yes |
| Business profile: read and change | Reads | Yes |
| Account problems by kind: payment, restricted until, removed, reinstated | Yes | Yes |
| Disconnect at Meta | Yes | Yes |

## Templates

| Feature | OpenBSP | PyOutreach |
|---|---|---|
| Copy from Meta, keep fresh, check before sending | Yes | Yes |
| Create, change, delete | Yes | Yes. Changing one only over the API |

## Messages

| Feature | OpenBSP | PyOutreach |
|---|---|---|
| Text, media, templates, buttons, lists, reactions, read receipts | Yes | Yes |
| Location, contacts, link button, ask for a location | Yes | Yes |
| Header on buttons and lists | Yes | Yes |
| Long texts split into several messages | Yes | Yes |
| Send later, and cancel | Yes | Yes |
| Incoming orders, edits, deletions, ad referrals | Yes | Yes |
| One more try a day after Meta held marketing back (131049) | Yes | Yes |
| Import of past conversations | Yes | Yes |
| Keep the files people send | Yes | Yes |
| Look at pictures and PDFs | Yes, with Google Gemini | Yes, with Claude |
| Write down voice messages | Yes, with Google Gemini | No. Claude takes no audio |

## Campaigns

| Feature | OpenBSP | PyOutreach |
|---|---|---|
| Schedule, pause, cancel, results | Yes | Yes |
| Segments and holdout groups | No | Yes |
| Daily batch, growing by a percentage | Yes | Yes |
| Pause when too many people opt out | Yes | Yes |
| Pause when the number's or the template's quality drops | Yes | Yes |
| Send to each person at their best hour | No | Yes |
| Own list of recipients with values for each | Yes | Other way: imported audiences and profile fields |

## Inbox

| Feature | OpenBSP | PyOutreach |
|---|---|---|
| Conversations, assignment, notes, handover | Yes | Yes |
| Hand over to sales in the CRM | No | Yes |
| Quick replies | Yes | Yes |
| Pin, archive, mute | Yes | Yes. Closing takes the place of archiving |
| Live updates | Yes | Yes |
| Address book | Yes | Other way: PyCustomerHub or `customers` |
| Several languages, dark mode | Yes | No |
| Groups and internal chat | Yes | No |

## Agents

| Feature | OpenBSP | PyOutreach |
|---|---|---|
| Drafts for a person to approve | Yes | Yes |
| MCP server | Reads and sends | Reads, proposes, asks agents |
| Answers by itself | Yes | Yes, within topics you allow |
| Other agents | Chat completions | Yes: chat completions, A2A, MCP, LangGraph, CrewAI, plain HTTP |
| SQL and code tools for the agent | Yes | Other way: fixed, read-only lookups |

## Platform

| Feature | OpenBSP | PyOutreach |
|---|---|---|
| Signed webhooks to other systems, with retries | Yes | Other way: others read `GET /v1/message-outcomes`; PyReverseETL carries it on |
| n8n nodes | Yes | Yes |
| Accounts, invitations, API keys in the database | Yes | Other way: keys with roles in the environment |
| Counting use, monthly limits | Yes | Yes |
| Plans, payments, invoices | Yes | No. A billing tool's job |
| Consent, quiet hours, contact limits, erasure, audit | Part | Yes |

## Other channels

| Feature | OpenBSP | PyOutreach |
|---|---|---|
| Direct messages on Instagram and TikTok | Yes | Yes. Text only on TikTok; files that come in are named, not kept |
| Posts, comments and figures of Instagram and TikTok | Yes | No |
| Connecting Instagram or TikTok on a page | Yes | No. Their ids and variables are entered |
| Slack | Yes | Yes |
| Microsoft Teams, chat on your own website | No | Yes |
| Telegram and WhatsApp Web, through an unofficial bridge | Yes | No. WhatsApp may ban numbers used this way |

## Refine: where OpenBSP's own version is weak

Matching these would have copied the weakness, so PyOutreach does more.

| Feature | Weak in OpenBSP | PyOutreach |
|---|---|---|
| Agent that answers by itself | Answers anyone, with no check of consent or restrictions, and no approval | Only inside the 24-hour window, never someone restricted, within topics you allow, a few times a day. Everything else becomes a draft |
| Agent's SQL tool | Runs any SQL the model writes, for text that strangers send | No SQL. Lookups are fixed in advance |
| Bad webhook signature | Logged and answered with 200 | Refused with 401 |
| Pause on opt-outs | Counts the whole campaign | Takes off those the holdout group also had, and can stop one group alone |
| Growing daily batch | Grows by a fixed percentage | Grows only after a day with good quality and few opt-outs |
| Opt-out | Kept with the contact | Reaches PyCustomerHub and Squid-CRM at once |
| Replies in results | Only per message | Counted for journeys, attribution and the CRM's timeline |
| Looking at files | Every file goes to one AI provider | Off unless you turn it on, never for someone restricted |
| Tokens | Kept in the database as they are | In the environment. Two exceptions are stored encrypted: numbers connected on a page, and TikTok, whose token changes |
