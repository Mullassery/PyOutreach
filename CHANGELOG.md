# Changelog

## [Unreleased]

The database is updated when the server starts (`0013_whatsapp.sql` and
`0014_connect.sql`). To undo it, see the files of the same name in
`migrations/down/`.

### Added

- WhatsApp through Meta's Cloud API (alpha: not yet tried against Meta itself).
  Without a number, WhatsApp messages go to the delivery webhook as before.
  - Approved templates in journeys, written here or at Meta, and campaigns with
    a check before the start, pausing, and results.
  - Campaigns can send to each person at their best hour, grow day by day while
    it goes well, and stop by themselves when too many opt out.
  - An inbox in the Studio: search, assignment, notes, files, quick replies,
    pinning, replies sent later, live updates, and handover to the team or to
    sales in Squid-CRM.
  - Several numbers per tenant, and a page on which a business connects its own.
  - A signed webhook with retries and a list of what could not be processed.
- Connect (alpha): web chat, Instagram and TikTok for customers, Slack and Teams
  for colleagues, and AI agents over A2A, MCP, LangGraph, CrewAI, chat
  completions or plain HTTP, all in the same inbox. See `docs/CONNECT.md`.
- An optional assistant that drafts answers and, within topics you allow, gives
  them. AI agents can come in over MCP (`/v1/mcp`) or A2A (`/v1/a2a`); they only
  propose, and a person approves.
- `GET /v1/message-outcomes`: what became of each message, for Squid-CRM and
  PyCustomerHub through PyReverseETL.
- `/api/v1/engagement/`: the API in the format all four products share, with
  request ids, `Idempotency-Key` on every POST, and a limit per key.
- Keys with `permissions` (`engagement.read`, `.execute`, `.admin`) instead of a
  role; the roles `inbox`, `helpdesk` and `ai_agent`; and `GET /v1/me`.
- `best_time` takes a `goal` (read, click or reply) and learns from answers too.
- A backlog page after an outage: what waits, what gave up, and starting it
  again from where it was.
- Monthly limits per tenant, and what was used.
- Errors, logs and traces over OpenTelemetry, such as to Datadog. Off until set.
- A chat in the web SDK, n8n nodes, a Dockerfile and a compose file.

### Changed

- Audience changes come from PyCustomerHub's API through PyReverseETL, no longer
  from a view in its database.
- The iOS, Android and web SDKs keep reports of displayed and clicked pushes
  until there is a connection, and a repeated push makes no second sound.

### Fixed

- The server did not stop while a browser had the inbox open.

## [0.2.1] - 2026-12-29

### Fixed

- An erasure left the visits that PyTagShield had sent under the person's
  scrambled id. Set `PYOUTREACH_PYTAGSHIELD_SALT` to PyTagShield's salt, and
  they are deleted, and later ones ignored.

## [0.2.0] - 2026-12-24

The database is updated when the server starts (`0012_delivery.sql`).

### Added

- Email providers' delivery reports, `delivered` in `wait_for`, and a list of
  addresses that bounced or complained and get no more email.
- Limits on webhook calls and on posts to a journey's own address, per tenant.
- Deleting archived runs, messages and analytics by age. Off unless a tenant asks.
- `GET /metrics` for Prometheus.
- A test of the whole route from PyCustomerHub through PyReverseETL to a message.

### Changed

- When a provider is down or refuses the key, messages are tried again for up to
  24 hours, then end as `expired`.
- Development status is beta. Sending through real email and push services, and
  the mobile and web push SDKs, stay alpha.

### Fixed

- Merging two customers who arrive through PyReverseETL.

## [0.1.0] - 2026-12-14

First release.
