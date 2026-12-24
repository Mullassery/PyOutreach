-- Delivery reports, limits on calls in and out, deletion by age, and what an
-- operator watches.

-- Addresses that bounced for good or complained. Only a fingerprint of the
-- address is kept, as addresses themselves are never stored here. It outlives
-- the person's erasure (without their id), so that bringing them back does
-- not mail an address that must not be mailed.
CREATE TABLE suppressed_addresses (
    tenant_id    uuid NOT NULL,
    address_hash text NOT NULL,
    -- bounced: no email at all. complained: no marketing.
    reason       text NOT NULL CHECK (reason IN ('bounced','complained')),
    customer_id  text,
    message_id   uuid,
    source       text NOT NULL,
    detail       text,
    created_at   timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, address_hash, reason)
);
CREATE INDEX suppressed_addresses_customer_idx ON suppressed_addresses (tenant_id, customer_id);
CREATE INDEX suppressed_addresses_time_idx ON suppressed_addresses (tenant_id, created_at DESC);

-- Token buckets, shared by every server.
CREATE TABLE rate_limits (
    key     text PRIMARY KEY,
    tokens  double precision NOT NULL,
    -- How many were turned away and have not had time to be let in since.
    waiting double precision NOT NULL DEFAULT 0,
    -- Whether the last one was let in.
    allowed boolean NOT NULL DEFAULT true,
    at      timestamptz NOT NULL
);
ALTER TABLE tenant_settings ADD COLUMN webhook_calls_per_minute integer NOT NULL DEFAULT 600
    CHECK (webhook_calls_per_minute BETWEEN 1 AND 100000);
ALTER TABLE tenant_settings ADD COLUMN hook_posts_per_minute integer NOT NULL DEFAULT 600
    CHECK (hook_posts_per_minute BETWEEN 1 AND 100000);

-- For deleting by age.
CREATE INDEX archived_executions_age_idx ON archived_executions (tenant_id, finished_at);
CREATE INDEX event_inbox_age_idx ON event_inbox (tenant_id, received_at);

-- When each kind of background work last succeeded, for /metrics.
CREATE TABLE worker_heartbeats (
    worker     text PRIMARY KEY,
    ok_at      timestamptz,
    failed_at  timestamptz,
    last_error text
);
