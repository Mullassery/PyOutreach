-- ---- Guarding against wrong data ----

CREATE TABLE tenant_settings (
    tenant_id              uuid PRIMARY KEY,
    -- What to do with event types that have no contract.
    unknown_events         text NOT NULL DEFAULT 'accept' CHECK (unknown_events IN ('accept','quarantine')),
    -- Older events are held: a backfill must not message people about last year.
    max_event_age_seconds  bigint NOT NULL DEFAULT 604800 CHECK (max_event_age_seconds > 0),
    -- Live journeys may then only be published by promoting from a sandbox.
    require_sandbox        boolean NOT NULL DEFAULT false
);

CREATE TABLE event_contracts (
    tenant_id     uuid NOT NULL,
    event_type    text NOT NULL,
    fields        jsonb NOT NULL,
    updated_at    timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, event_type)
);

-- Input that looked wrong. Nothing here has had any effect.
CREATE TABLE quarantine (
    id           uuid PRIMARY KEY,
    tenant_id    uuid NOT NULL,
    source       text NOT NULL,
    kind         text NOT NULL CHECK (kind IN ('event','audience_change','entry')),
    dedupe_key   text NOT NULL,
    customer_id  text NOT NULL,
    payload      jsonb NOT NULL,
    problems     jsonb NOT NULL,
    status       text NOT NULL DEFAULT 'open' CHECK (status IN ('open','released','discarded')),
    created_at   timestamptz NOT NULL,
    resolved_at  timestamptz,
    resolved_by  text,
    UNIQUE (tenant_id, kind, dedupe_key)
);
CREATE INDEX quarantine_open_idx ON quarantine (tenant_id, created_at DESC) WHERE status='open';
CREATE INDEX quarantine_customer_idx ON quarantine (tenant_id, customer_id);

-- Which load something came from, so a bad one can be undone as a whole.
ALTER TABLE event_inbox ADD COLUMN batch_id text;
ALTER TABLE executions ADD COLUMN batch_id text;
CREATE INDEX executions_batch_idx ON executions (tenant_id, batch_id) WHERE batch_id IS NOT NULL;

-- ---- Audiences ----

CREATE TABLE audiences (
    tenant_id    uuid NOT NULL,
    audience_id  text NOT NULL,
    name         text NOT NULL,
    -- 'sync': defined in PyCustomerHub. 'import': a list uploaded here.
    origin       text NOT NULL CHECK (origin IN ('sync','import')),
    retired_at   timestamptz,
    created_at   timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, audience_id)
);

-- ---- Templates ----

CREATE TABLE templates (
    tenant_id   uuid NOT NULL,
    key         text NOT NULL,
    version     integer NOT NULL,
    channel     text NOT NULL,
    subject     text,
    body        text NOT NULL,
    text        text,
    link        text,
    created_by  text NOT NULL,
    created_at  timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, key, version)
);
CREATE FUNCTION templates_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'template versions are immutable; save a new version';
END $$;
CREATE TRIGGER templates_no_update BEFORE UPDATE ON templates
    FOR EACH ROW EXECUTE FUNCTION templates_immutable();

-- {"<template key>": <version>}, fixed when the journey is published.
ALTER TABLE journey_versions ADD COLUMN template_versions jsonb NOT NULL DEFAULT '{}';
ALTER TABLE outbox_messages ADD COLUMN template_version integer;
ALTER TABLE outbox_messages ADD COLUMN rendered jsonb;

-- ---- Email providers ----

-- One per tenant. Secrets stay out of the database: `secret_env` names an
-- environment variable that holds the key.
CREATE TABLE email_providers (
    tenant_id   uuid PRIMARY KEY,
    config      jsonb NOT NULL,
    updated_by  text NOT NULL,
    updated_at  timestamptz NOT NULL
);

-- ---- Sandboxes ----

-- A sandbox's id is used as the tenant_id of everything inside it, so the
-- isolation that keeps tenants apart also keeps it away from live data.
CREATE TABLE sandboxes (
    id               uuid PRIMARY KEY,
    tenant_id        uuid NOT NULL,
    name             text NOT NULL,
    clock_offset_ms  bigint NOT NULL DEFAULT 0,
    created_by       text NOT NULL,
    created_at       timestamptz NOT NULL,
    UNIQUE (tenant_id, name)
);
CREATE TABLE sandbox_customers (
    sandbox_id   uuid NOT NULL REFERENCES sandboxes (id) ON DELETE CASCADE,
    customer_id  text NOT NULL,
    profile      jsonb NOT NULL DEFAULT '{}',
    -- Channels this test customer has refused.
    opted_out    text[] NOT NULL DEFAULT '{}',
    PRIMARY KEY (sandbox_id, customer_id)
);

-- Live workers only ever touch rows where this is false. It is set by the
-- database from `sandboxes`, not by whoever inserts the row.
ALTER TABLE executions ADD COLUMN sandbox boolean NOT NULL DEFAULT false;
ALTER TABLE outbox_messages ADD COLUMN sandbox boolean NOT NULL DEFAULT false;
CREATE FUNCTION mark_sandbox() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.sandbox := EXISTS (SELECT 1 FROM sandboxes WHERE id = NEW.tenant_id);
    RETURN NEW;
END $$;
CREATE TRIGGER executions_mark_sandbox BEFORE INSERT ON executions FOR EACH ROW EXECUTE FUNCTION mark_sandbox();
CREATE TRIGGER outbox_mark_sandbox BEFORE INSERT ON outbox_messages FOR EACH ROW EXECUTE FUNCTION mark_sandbox();

-- For a sandbox copy: the live journey it came from, and at which revision.
ALTER TABLE journeys ADD COLUMN origin_id uuid;
ALTER TABLE journeys ADD COLUMN origin_revision integer;

-- ---- Push ----

CREATE TABLE devices (
    id             uuid PRIMARY KEY,
    tenant_id      uuid NOT NULL,
    customer_id    text NOT NULL,
    platform       text NOT NULL CHECK (platform IN ('web','android','ios')),
    -- FCM or APNs token, or the web push endpoint.
    token          text NOT NULL,
    -- Web push encryption keys.
    keys           jsonb,
    created_at     timestamptz NOT NULL,
    last_seen_at   timestamptz NOT NULL,
    disabled_at    timestamptz,
    UNIQUE (tenant_id, platform, token)
);
CREATE INDEX devices_customer_idx ON devices (tenant_id, customer_id) WHERE disabled_at IS NULL;

-- What happened to one push on one device, from the provider's answer to the
-- SDK reporting that it was shown and tapped.
CREATE TABLE push_deliveries (
    message_id    uuid NOT NULL REFERENCES outbox_messages (id) ON DELETE CASCADE,
    device_id     uuid NOT NULL REFERENCES devices (id) ON DELETE CASCADE,
    status        text NOT NULL CHECK (status IN ('accepted','rejected','retry','unknown')),
    detail        text,
    updated_at    timestamptz NOT NULL,
    displayed_at  timestamptz,
    clicked_at    timestamptz,
    PRIMARY KEY (message_id, device_id)
);
