-- Email Studio. A published email is a row in `templates`, like any other
-- template, so journeys, consent and analytics treat them all the same.

ALTER TABLE templates ADD COLUMN studio jsonb;
ALTER TABLE outbox_messages ADD COLUMN variant text, ADD COLUMN language text, ADD COLUMN topic text;
ALTER TABLE tenant_settings
    ADD COLUMN require_email_approval boolean NOT NULL DEFAULT false,
    -- Addresses, or @domains, that test emails may go to.
    ADD COLUMN test_recipients jsonb NOT NULL DEFAULT '[]';

-- The one working copy of each email.
CREATE TABLE email_designs (
    tenant_id         uuid NOT NULL,
    key               text NOT NULL,
    name              text NOT NULL,
    design            jsonb NOT NULL,
    revision          integer NOT NULL DEFAULT 1,
    state             text NOT NULL DEFAULT 'draft' CHECK (state IN ('draft','in_review','approved','published')),
    published_version integer,
    submitted_by      text,
    reviewed_by       text,
    review_note       text,
    archived_at       timestamptz,
    updated_by        text NOT NULL,
    updated_at        timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, key)
);

CREATE TABLE email_brands (
    tenant_id  uuid NOT NULL,
    key        text NOT NULL,
    config     jsonb NOT NULL,
    updated_by text NOT NULL,
    updated_at timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, key)
);

CREATE TABLE email_components (
    tenant_id  uuid NOT NULL,
    key        text NOT NULL,
    version    integer NOT NULL,
    config     jsonb NOT NULL,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, key, version)
);
CREATE TRIGGER email_components_immutable BEFORE UPDATE ON email_components FOR EACH ROW EXECUTE FUNCTION templates_immutable();

CREATE TABLE email_assets (
    id         uuid PRIMARY KEY,
    tenant_id  uuid NOT NULL,
    name       text NOT NULL,
    media_type text NOT NULL,
    bytes      bytea NOT NULL,
    created_by text NOT NULL,
    created_at timestamptz NOT NULL
);
CREATE INDEX email_assets_tenant_idx ON email_assets (tenant_id, created_at);

CREATE TABLE products (
    tenant_id  uuid NOT NULL,
    id         text NOT NULL,
    title      text NOT NULL,
    url        text,
    image      text,
    price      numeric,
    was        numeric,
    currency   text,
    categories text[] NOT NULL DEFAULT '{}',
    -- Higher is shown first.
    rank       double precision NOT NULL DEFAULT 0,
    available  boolean NOT NULL DEFAULT true,
    updated_at timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, id)
);
CREATE INDEX products_shown_idx ON products (tenant_id, rank DESC, id) WHERE available;

-- What people can choose to get, beyond a whole channel.
CREATE TABLE topics (
    tenant_id   uuid NOT NULL,
    key         text NOT NULL,
    name        text NOT NULL,
    description text NOT NULL DEFAULT '',
    -- Opt in: only for those who said yes. Otherwise for all who did not say no.
    opt_in      boolean NOT NULL DEFAULT false,
    created_at  timestamptz NOT NULL,
    -- Retired topics are no longer offered, and their messages are not sent.
    retired_at  timestamptz,
    PRIMARY KEY (tenant_id, key)
);
CREATE TABLE topic_choices (
    tenant_id   uuid NOT NULL,
    customer_id text NOT NULL,
    topic       text NOT NULL,
    wanted      boolean NOT NULL,
    source      text NOT NULL,
    decided_at  timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, customer_id, topic)
);
