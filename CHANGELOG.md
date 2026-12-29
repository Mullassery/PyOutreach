# Changelog

## [Unreleased]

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
