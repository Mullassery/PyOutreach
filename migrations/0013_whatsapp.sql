-- WhatsApp through Meta's Cloud API: accounts, conversations, webhook items,
-- campaigns and what AI agents propose. Undone by down/0013_whatsapp.sql.

-- One number per tenant. Secrets are named here, never stored.
CREATE TABLE whatsapp_accounts (
    tenant_id           uuid PRIMARY KEY,
    -- Belongs to one tenant only, whoever else knows the id.
    phone_number_id     text NOT NULL UNIQUE,
    waba_id             text NOT NULL,
    config              jsonb NOT NULL,
    status              text NOT NULL DEFAULT 'unchecked' CHECK (status IN ('unchecked','connected','error')),
    -- What is wrong, in words for the operator.
    issue               text,
    -- Nothing is sent before this: Meta asked to slow down or stop.
    held_until          timestamptz,
    display_phone       text,
    verified_name       text,
    quality             text,
    -- People who may be written to first in 24 hours. NULL: unknown or no limit.
    daily_limit         integer,
    checked_at          timestamptz,
    templates_synced_at timestamptz,
    last_webhook_at     timestamptz,
    updated_by          text NOT NULL,
    updated_at          timestamptz NOT NULL
);

CREATE TABLE whatsapp_templates (
    tenant_id        uuid NOT NULL,
    name             text NOT NULL,
    language         text NOT NULL,
    meta_id          text NOT NULL,
    status           text NOT NULL,
    category         text NOT NULL,
    quality          text,
    parameter_format text NOT NULL DEFAULT 'POSITIONAL',
    components       jsonb NOT NULL,
    synced_at        timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, name, language)
);

-- Which Meta template a version stands for, and what fills its variables.
ALTER TABLE templates ADD COLUMN whatsapp jsonb;

CREATE TABLE conversations (
    id                   uuid PRIMARY KEY,
    tenant_id            uuid NOT NULL,
    channel              text NOT NULL CHECK (channel IN ('whatsapp')),
    phone_number_id      text NOT NULL,
    -- The phone number in digits. Meta may leave it out and send only its own
    -- id of the person.
    contact              text,
    contact_user_id      text,
    contact_name         text,
    customer_id          text,
    status               text NOT NULL DEFAULT 'open' CHECK (status IN ('open','pending','closed')),
    assigned_to          text,
    -- Why a person has to look at it, when an agent handed it over.
    handover_reason      text,
    unread               integer NOT NULL DEFAULT 0,
    -- Free text may be sent until then: 24 hours after they last wrote.
    window_until         timestamptz,
    -- They asked for no more marketing.
    marketing_stopped_at timestamptz,
    summary              text,
    intent               text,
    created_at           timestamptz NOT NULL,
    last_message_at      timestamptz NOT NULL,
    CHECK (contact IS NOT NULL OR contact_user_id IS NOT NULL)
);
CREATE UNIQUE INDEX conversations_contact_idx ON conversations (tenant_id, phone_number_id, contact) WHERE contact IS NOT NULL;
CREATE UNIQUE INDEX conversations_user_idx ON conversations (tenant_id, phone_number_id, contact_user_id) WHERE contact_user_id IS NOT NULL;
CREATE INDEX conversations_list_idx ON conversations (tenant_id, status, last_message_at DESC, id);
CREATE INDEX conversations_customer_idx ON conversations (tenant_id, customer_id) WHERE customer_id IS NOT NULL;

CREATE TABLE conversation_messages (
    id                uuid PRIMARY KEY,
    tenant_id         uuid NOT NULL,
    conversation_id   uuid NOT NULL REFERENCES conversations ON DELETE CASCADE,
    direction         text NOT NULL CHECK (direction IN ('in','out','note')),
    kind              text NOT NULL,
    body              text NOT NULL DEFAULT '',
    -- What was received, or what is to be sent.
    content           jsonb NOT NULL DEFAULT '{}',
    -- Meta's id.
    provider_id       text,
    -- Set for a journey's message; the outbox sent it.
    outbox_message_id uuid,
    author            text,
    -- The sender's own key, so a repeated request is one message.
    request_key       text,
    status            text NOT NULL CHECK (status IN ('received','note','queued','sending','sent','delivered','read','failed','unknown')),
    error             text,
    attempts          integer NOT NULL DEFAULT 0,
    next_attempt_at   timestamptz,
    lease_until       timestamptz,
    created_at        timestamptz NOT NULL,
    -- Meta's times are whole seconds, so this orders messages of one second.
    seq               bigint GENERATED ALWAYS AS IDENTITY,
    sent_at           timestamptz,
    delivered_at      timestamptz,
    read_at           timestamptz,
    failed_at         timestamptz
);
CREATE UNIQUE INDEX conversation_messages_provider_idx ON conversation_messages (tenant_id, provider_id) WHERE provider_id IS NOT NULL;
CREATE UNIQUE INDEX conversation_messages_outbox_idx ON conversation_messages (outbox_message_id) WHERE outbox_message_id IS NOT NULL;
CREATE UNIQUE INDEX conversation_messages_request_idx ON conversation_messages (tenant_id, conversation_id, request_key) WHERE request_key IS NOT NULL;
CREATE INDEX conversation_messages_thread_idx ON conversation_messages (conversation_id, created_at DESC, seq DESC);
CREATE INDEX conversation_messages_queue_idx ON conversation_messages (next_attempt_at) WHERE status IN ('queued','sending');
-- For the daily limit, and for reports.
CREATE INDEX conversation_messages_sent_idx ON conversation_messages (tenant_id, sent_at) WHERE direction='out';
CREATE INDEX conversation_messages_search_idx ON conversation_messages USING gin (to_tsvector('simple', body));

-- One row per thing a webhook reported. The payload goes once it is done.
CREATE TABLE channel_events (
    id              uuid PRIMARY KEY,
    tenant_id       uuid NOT NULL,
    channel         text NOT NULL,
    kind            text NOT NULL,
    -- The same thing reported twice has the same key.
    event_key       text NOT NULL,
    payload         jsonb,
    status          text NOT NULL DEFAULT 'queued' CHECK (status IN ('queued','done','ignored','dead')),
    attempts        integer NOT NULL DEFAULT 0,
    next_attempt_at timestamptz NOT NULL,
    lease_until     timestamptz,
    error           text,
    received_at     timestamptz NOT NULL,
    finished_at     timestamptz,
    UNIQUE (tenant_id, channel, event_key)
);
CREATE INDEX channel_events_queue_idx ON channel_events (next_attempt_at) WHERE status='queued';
CREATE INDEX channel_events_log_idx ON channel_events (tenant_id, received_at DESC);

-- A campaign is a journey made from a form. This remembers the form.
CREATE TABLE campaigns (
    id           uuid PRIMARY KEY,
    tenant_id    uuid NOT NULL,
    name         text NOT NULL,
    journey_id   uuid NOT NULL UNIQUE REFERENCES journeys ON DELETE CASCADE,
    channel      text NOT NULL,
    request      jsonb NOT NULL,
    request_key  text,
    -- Queued messages wait while this is set.
    paused_at    timestamptz,
    pause_reason text,
    cancelled_at timestamptz,
    created_by   text NOT NULL,
    created_at   timestamptz NOT NULL
);
CREATE UNIQUE INDEX campaigns_request_idx ON campaigns (tenant_id, request_key) WHERE request_key IS NOT NULL;
CREATE INDEX campaigns_list_idx ON campaigns (tenant_id, created_at DESC);

CREATE TABLE agent_proposals (
    id              uuid PRIMARY KEY,
    tenant_id       uuid NOT NULL,
    kind            text NOT NULL CHECK (kind IN ('reply','campaign')),
    conversation_id uuid REFERENCES conversations ON DELETE CASCADE,
    body            jsonb NOT NULL,
    reason          text,
    status          text NOT NULL DEFAULT 'pending' CHECK (status IN ('pending','approved','rejected')),
    proposed_by     text NOT NULL,
    created_at      timestamptz NOT NULL,
    decided_by      text,
    decided_at      timestamptz,
    -- The message or campaign that came of it.
    result_id       uuid
);
CREATE INDEX agent_proposals_list_idx ON agent_proposals (tenant_id, status, created_at DESC);
CREATE INDEX agent_proposals_conversation_idx ON agent_proposals (conversation_id) WHERE conversation_id IS NOT NULL;

-- Whose number a message came from. The expression must stay the same as in
-- `recognise` in src/channels/inbound.rs.
CREATE INDEX customers_phone_idx ON customers
    (tenant_id, regexp_replace(COALESCE(profile #>> '{core/contact@1.0,phone}', profile ->> 'phone'), '\D', '', 'g'))
    WHERE COALESCE(profile #>> '{core/contact@1.0,phone}', profile ->> 'phone') IS NOT NULL;
