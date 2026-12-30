-- WhatsApp through Meta's Cloud API: accounts, conversations, webhook items,
-- campaigns and what AI agents propose. Undone by down/0013_whatsapp.sql.

-- A tenant's numbers, all of one WhatsApp Business Account. Secrets are named
-- here, never stored.
CREATE TABLE whatsapp_accounts (
    tenant_id           uuid NOT NULL,
    -- What is sent from this one unless something says otherwise.
    main                boolean NOT NULL DEFAULT true,
    -- Belongs to one tenant only, whoever else knows the id.
    phone_number_id     text NOT NULL UNIQUE,
    waba_id             text NOT NULL,
    config              jsonb NOT NULL,
    -- Of a number connected on a page: encrypted, with the key only in the
    -- environment.
    token_sealed        text,
    status              text NOT NULL DEFAULT 'unchecked' CHECK (status IN ('unchecked','connected','error')),
    -- What is wrong, in words for the operator, and which kind of thing.
    issue               text,
    issue_kind          text,
    -- Until then Meta lets the number answer, but not write first.
    restricted_until    timestamptz,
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
    updated_at          timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, phone_number_id)
);
CREATE UNIQUE INDEX whatsapp_accounts_main_idx ON whatsapp_accounts (tenant_id) WHERE main;

-- Addresses at which a number can be connected, once each.
CREATE TABLE signup_links (
    token_hash bytea PRIMARY KEY,
    tenant_id  uuid NOT NULL,
    another    boolean NOT NULL,
    phone_app  boolean NOT NULL,
    settings   jsonb NOT NULL,
    created_by text NOT NULL,
    expires_at timestamptz NOT NULL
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
    -- Kept at the top of the list.
    pinned               boolean NOT NULL DEFAULT false,
    -- Its messages do not count as unread.
    muted                boolean NOT NULL DEFAULT false,
    -- Free text may be sent until then: 24 hours after they last wrote.
    window_until         timestamptz,
    -- They asked for no more marketing.
    marketing_stopped_at timestamptz,
    -- The refusal PyCustomerHub knows about.
    hub_told_at          timestamptz,
    summary              text,
    intent               text,
    -- When the assistant looks at what came in, if it may answer by itself.
    auto_due_at          timestamptz,
    auto_tries           integer NOT NULL DEFAULT 0,
    created_at           timestamptz NOT NULL,
    last_message_at      timestamptz NOT NULL,
    CHECK (contact IS NOT NULL OR contact_user_id IS NOT NULL)
);
CREATE UNIQUE INDEX conversations_contact_idx ON conversations (tenant_id, phone_number_id, contact) WHERE contact IS NOT NULL;
CREATE UNIQUE INDEX conversations_user_idx ON conversations (tenant_id, phone_number_id, contact_user_id) WHERE contact_user_id IS NOT NULL;
CREATE INDEX conversations_list_idx ON conversations (tenant_id, status, last_message_at DESC, id);
CREATE INDEX conversations_auto_idx ON conversations (auto_due_at) WHERE auto_due_at IS NOT NULL;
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
    status            text NOT NULL CHECK (status IN
        ('received','note','queued','sending','sent','delivered','read','failed','unknown','cancelled')),
    error             text,
    -- Not before then.
    scheduled_for     timestamptz,
    -- Meta held it back, so it goes once more a day later.
    held_back_at      timestamptz,
    -- `app`: written in the phone app. `history`: from before the number was
    -- connected here.
    origin            text CHECK (origin IN ('app','history')),
    edited_at         timestamptz,
    -- The sender took it back. Its content is gone.
    deleted_at        timestamptz,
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
-- Opt-outs PyCustomerHub has not heard of, when there is one.
CREATE INDEX conversations_hub_idx ON conversations (marketing_stopped_at)
    WHERE marketing_stopped_at IS NOT NULL AND customer_id IS NOT NULL;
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
    -- When its first message was about to go.
    began_at     timestamptz,
    -- Somebody let it go on after a pause: only what follows is judged.
    judged_from  timestamptz,
    created_by   text NOT NULL,
    created_at   timestamptz NOT NULL
);
CREATE UNIQUE INDEX campaigns_request_idx ON campaigns (tenant_id, request_key) WHERE request_key IS NOT NULL;
CREATE INDEX campaigns_list_idx ON campaigns (tenant_id, created_at DESC);

-- One message per phone number, however many profiles share it.
CREATE TABLE campaign_recipients (
    campaign_id uuid NOT NULL REFERENCES campaigns ON DELETE CASCADE,
    -- A hash of the number, or of WhatsApp's own id for the person.
    contact     bytea NOT NULL,
    message_id  uuid NOT NULL REFERENCES outbox_messages ON DELETE CASCADE,
    -- The campaign's day it counts for, and the group it is judged in.
    day         integer,
    part        text,
    PRIMARY KEY (campaign_id, contact)
);
CREATE INDEX campaign_recipients_message_idx ON campaign_recipients (message_id);
CREATE INDEX campaign_recipients_day_idx ON campaign_recipients (campaign_id, day);

-- How many people on each of its days, and why.
CREATE TABLE campaign_days (
    campaign_id uuid NOT NULL REFERENCES campaigns ON DELETE CASCADE,
    day         integer NOT NULL,
    allowance   integer NOT NULL,
    note        text NOT NULL,
    decided_at  timestamptz NOT NULL,
    PRIMARY KEY (campaign_id, day)
);

-- Groups of people it was stopped for, because too many wanted no more.
CREATE TABLE campaign_groups (
    campaign_id uuid NOT NULL REFERENCES campaigns ON DELETE CASCADE,
    name        text NOT NULL,
    reason      text NOT NULL,
    paused_at   timestamptz NOT NULL,
    PRIMARY KEY (campaign_id, name)
);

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
-- `with_phone` in src/channels/inbound.rs.
CREATE INDEX customers_phone_idx ON customers
    (tenant_id, regexp_replace(COALESCE(profile #>> '{core/contact@1.0,phone}', profile ->> 'phone'), '\D', '', 'g'))
    WHERE COALESCE(profile #>> '{core/contact@1.0,phone}', profile ->> 'phone') IS NOT NULL;

-- How long a message may wait, for a connection or anything else, before it
-- is too old to send.
ALTER TABLE tenant_settings ADD COLUMN message_lifetime_hours integer NOT NULL DEFAULT 24
    CHECK (message_lifetime_hours BETWEEN 1 AND 720);

-- Meta held this one back to protect the person from too much marketing. It
-- goes once more a day later.
ALTER TABLE outbox_messages ADD COLUMN held_back_at timestamptz;

-- Answers people use again and again.
-- Files people sent, for tenants that keep them.
CREATE TABLE conversation_files (
    message_id  uuid PRIMARY KEY REFERENCES conversation_messages ON DELETE CASCADE,
    mime        text,
    bytes       bytea,
    tries       integer NOT NULL DEFAULT 0,
    next_try_at timestamptz
);
CREATE INDEX conversation_files_due_idx ON conversation_files (next_try_at) WHERE next_try_at IS NOT NULL;

CREATE TABLE quick_replies (
    tenant_id  uuid NOT NULL,
    name       text NOT NULL,
    content    jsonb NOT NULL,
    updated_by text NOT NULL,
    updated_at timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, name)
);

-- Pages that show conversations hear of every change at once.
CREATE FUNCTION tell_conversation() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    of uuid;
BEGIN
    IF TG_TABLE_NAME='conversations' THEN of := NEW.id; ELSE of := NEW.conversation_id; END IF;
    -- The same twice in one transaction is told once.
    PERFORM pg_notify('pyoutreach_conversations', NEW.tenant_id || ' ' || of);
    RETURN NULL;
END $$;
CREATE TRIGGER tell_conversation AFTER INSERT OR UPDATE ON conversations FOR EACH ROW EXECUTE FUNCTION tell_conversation();
CREATE TRIGGER tell_conversation AFTER INSERT OR UPDATE ON conversation_messages FOR EACH ROW EXECUTE FUNCTION tell_conversation();

-- Somebody asked for a person to take a conversation further, in the CRM.
CREATE TABLE conversation_handovers (
    id              uuid PRIMARY KEY,
    tenant_id       uuid NOT NULL,
    conversation_id uuid NOT NULL REFERENCES conversations ON DELETE CASCADE,
    -- Why, in the words of who asked. Never the customer's.
    note            text NOT NULL,
    created_by      text NOT NULL,
    created_at      timestamptz NOT NULL
);
CREATE INDEX conversation_handovers_idx ON conversation_handovers (conversation_id, created_at DESC);

-- What other products are told, in the order it was committed: read by
-- `GET /v1/message-outcomes`. Only where to find it. What it says is read when
-- it is asked for, so whatever was erased meanwhile is not told.
CREATE TABLE engagement_feed (
    tenant_id  uuid NOT NULL,
    -- Rows of transactions still running are not given yet, so none is passed over.
    xid        xid8 NOT NULL DEFAULT pg_current_xact_id(),
    seq        bigint GENERATED ALWAYS AS IDENTITY,
    kind       text NOT NULL CHECK (kind IN ('event','message','opt_out','handover')),
    ref        text NOT NULL,
    verb       text,
    created_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (tenant_id, xid, seq)
);
CREATE INDEX engagement_feed_age_idx ON engagement_feed (created_at);

-- Messages of journeys: from the reports' own events.
CREATE FUNCTION engagement_feed_event() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO engagement_feed (tenant_id, kind, ref) VALUES (NEW.tenant_id, 'event', NEW.event_id);
    RETURN NULL;
END $$;
CREATE TRIGGER engagement_feed_event AFTER INSERT ON analytics_events FOR EACH ROW
    WHEN (NEW.origin='pyoutreach' AND NEW.customer_id IS NOT NULL AND NEW.message_id IS NOT NULL AND NEW.event_name IN
        ('message.sent','message.delivered','message.displayed','message.opened','message.clicked','message.replied',
         'message.failed','message.bounced','message.complained','message.unsubscribed'))
    EXECUTE FUNCTION engagement_feed_event();

-- What people and the inbox wrote: from the conversations.
CREATE FUNCTION engagement_feed_message() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    old_row conversation_messages;
BEGIN
    IF TG_OP='UPDATE' THEN old_row := OLD; END IF;
    INSERT INTO engagement_feed (tenant_id, kind, ref, verb)
        SELECT NEW.tenant_id, 'message', NEW.id, s.verb FROM (VALUES
            (1, 'received', NEW.direction='in' AND TG_OP='INSERT'),
            (2, 'sent', NEW.direction='out' AND NEW.sent_at IS NOT NULL AND old_row.sent_at IS NULL),
            (3, 'delivered', NEW.delivered_at IS NOT NULL AND old_row.delivered_at IS NULL),
            (4, 'opened', NEW.read_at IS NOT NULL AND old_row.read_at IS NULL),
            (5, 'failed', NEW.failed_at IS NOT NULL AND old_row.failed_at IS NULL)) s(n, verb, happened)
        WHERE s.happened ORDER BY s.n;
    RETURN NULL;
END $$;
CREATE TRIGGER engagement_feed_message AFTER INSERT OR UPDATE OF sent_at, delivered_at, read_at, failed_at ON conversation_messages
    FOR EACH ROW WHEN (NEW.outbox_message_id IS NULL AND NEW.direction IN ('in','out') AND NEW.origin IS DISTINCT FROM 'history') EXECUTE FUNCTION engagement_feed_message();

CREATE FUNCTION engagement_feed_conversation() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.marketing_stopped_at IS NOT NULL AND (TG_OP='INSERT' OR NEW.marketing_stopped_at IS DISTINCT FROM OLD.marketing_stopped_at) THEN
        INSERT INTO engagement_feed (tenant_id, kind, ref) VALUES (NEW.tenant_id, 'opt_out', NEW.id);
    END IF;
    -- Now it is known whose it is: what was held back can be told.
    IF TG_OP='UPDATE' AND OLD.customer_id IS NULL AND NEW.customer_id IS NOT NULL THEN
        INSERT INTO engagement_feed (tenant_id, kind, ref, verb)
            SELECT f.tenant_id, f.kind, f.ref, f.verb FROM (
                SELECT m.tenant_id, 'message' AS kind, m.id::text AS ref, s.verb, s.at
                FROM conversation_messages m CROSS JOIN LATERAL (VALUES
                    ('received', CASE WHEN m.direction='in' THEN m.created_at END),
                    ('sent', CASE WHEN m.direction='out' THEN m.sent_at END),
                    ('delivered', m.delivered_at), ('opened', m.read_at), ('failed', m.failed_at)) s(verb, at)
                WHERE m.conversation_id=NEW.id AND m.outbox_message_id IS NULL AND m.direction IN ('in','out')
                    AND m.origin IS DISTINCT FROM 'history' AND s.at IS NOT NULL
                UNION ALL
                SELECT h.tenant_id, 'handover', h.id::text, NULL, h.created_at FROM conversation_handovers h WHERE h.conversation_id=NEW.id
                UNION ALL
                SELECT NEW.tenant_id, 'opt_out', NEW.id::text, NULL, NEW.marketing_stopped_at WHERE NEW.marketing_stopped_at IS NOT NULL
            ) f ORDER BY f.at;
    END IF;
    RETURN NULL;
END $$;
CREATE TRIGGER engagement_feed_conversation AFTER INSERT OR UPDATE OF customer_id, marketing_stopped_at ON conversations
    FOR EACH ROW EXECUTE FUNCTION engagement_feed_conversation();

CREATE FUNCTION engagement_feed_handover() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO engagement_feed (tenant_id, kind, ref) VALUES (NEW.tenant_id, 'handover', NEW.id);
    RETURN NULL;
END $$;
CREATE TRIGGER engagement_feed_handover AFTER INSERT ON conversation_handovers FOR EACH ROW EXECUTE FUNCTION engagement_feed_handover();

-- What happened before this, as far back as the feed goes.
INSERT INTO engagement_feed (tenant_id, kind, ref)
    SELECT tenant_id, 'event', event_id FROM analytics_events
    WHERE origin='pyoutreach' AND customer_id IS NOT NULL AND message_id IS NOT NULL AND received_at > now() - interval '90 days'
        AND event_name IN ('message.sent','message.delivered','message.displayed','message.opened','message.clicked','message.replied',
            'message.failed','message.bounced','message.complained','message.unsubscribed')
    ORDER BY occurred_at, event_id;

-- Requests to /api/v1/engagement with an Idempotency-Key, and their answers,
-- for a day.
CREATE TABLE api_requests (
    caller      bytea NOT NULL,
    request_key text NOT NULL,
    asked       bytea NOT NULL,
    status      integer,
    answer      jsonb,
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (caller, request_key)
);
CREATE INDEX api_requests_age_idx ON api_requests (created_at);
