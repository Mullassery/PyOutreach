-- For running without PyCustomerHub: the profiles and permissions it would
-- otherwise hold. Empty when PyCustomerHub is configured.
CREATE TABLE customers (
    tenant_id   uuid NOT NULL,
    customer_id text NOT NULL,
    profile     jsonb NOT NULL DEFAULT '{}',
    -- When the source last changed this person. Older changes are ignored.
    changed_at  timestamptz,
    -- Archived at the source: no journeys and no messages until restored.
    archived    boolean NOT NULL DEFAULT false,
    updated_at  timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, customer_id)
);
CREATE INDEX customers_contact_email_idx ON customers (tenant_id, lower(profile #>> '{core/contact@1.0,email}'));
CREATE INDEX customers_email_idx ON customers (tenant_id, lower(profile ->> 'email'));

-- Whether marketing may be sent to this person on this channel, and where
-- that answer came from.
CREATE TABLE channel_permissions (
    tenant_id   uuid NOT NULL,
    customer_id text NOT NULL,
    channel     text NOT NULL CHECK (channel IN ('email','push','sms','whatsapp')),
    allowed     boolean NOT NULL,
    source      text NOT NULL,
    decided_at  timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, customer_id, channel)
);
