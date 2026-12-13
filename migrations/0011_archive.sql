-- Archiving: old history leaves the tables the engine works in, and stays
-- readable. Reports read analytics_events, which archiving never touches.

-- A journey being archived takes no one new. Once nobody is left in it, it
-- is archived: hidden, read-only, and its history is moved here.
ALTER TABLE journeys ADD COLUMN archive_requested_at timestamptz;
ALTER TABLE journeys ADD COLUMN archived_at timestamptz;
-- Also archive audiences that only this journey used.
ALTER TABLE journeys ADD COLUMN archive_audiences boolean NOT NULL DEFAULT false;

-- One finished pass through a journey, with its steps folded into history.
-- Kept so re-entry rules, repeated entries and late engagement still see it.
CREATE TABLE archived_executions (
    id            uuid PRIMARY KEY,
    tenant_id     uuid NOT NULL,
    sandbox       boolean NOT NULL DEFAULT false,
    journey_id    uuid NOT NULL,
    version       integer NOT NULL,
    customer_id   text NOT NULL,
    entry_source  text NOT NULL,
    entry_key     text NOT NULL,
    instance_key  text NOT NULL,
    batch_id      text,
    status        text NOT NULL,
    exit_reason   text,
    current_node  text NOT NULL,
    vars          jsonb NOT NULL,
    event         jsonb,
    created_at    timestamptz NOT NULL,
    finished_at   timestamptz NOT NULL,
    -- [{"step_no", "phase", "node_id", "node_kind", "detail", "at"}]
    steps         jsonb NOT NULL,
    archived_at   timestamptz NOT NULL,
    UNIQUE (journey_id, customer_id, entry_key)
);
CREATE INDEX archived_executions_entry_idx ON archived_executions (journey_id, customer_id, instance_key);
CREATE INDEX archived_executions_customer_idx ON archived_executions (tenant_id, customer_id);
CREATE INDEX archived_executions_batch_idx ON archived_executions (tenant_id, batch_id) WHERE batch_id IS NOT NULL;

-- Its messages, without their content: what was sent stays in analytics, and
-- personal content is not kept longer than it is needed.
CREATE TABLE archived_messages (
    id                uuid PRIMARY KEY,
    tenant_id         uuid NOT NULL,
    sandbox           boolean NOT NULL DEFAULT false,
    execution_id      uuid NOT NULL REFERENCES archived_executions (id) ON DELETE CASCADE,
    journey_id        uuid NOT NULL,
    version           integer NOT NULL,
    node_id           text NOT NULL,
    customer_id       text NOT NULL,
    channel           text NOT NULL,
    purpose           text NOT NULL,
    template          text NOT NULL,
    template_version  integer,
    variant           text,
    language          text,
    status            text NOT NULL,
    reason            text,
    created_at        timestamptz NOT NULL,
    finished_at       timestamptz
);
CREATE INDEX archived_messages_execution_idx ON archived_messages (execution_id);
CREATE INDEX archived_messages_customer_idx ON archived_messages (tenant_id, customer_id);

-- Every message, archived or not: unsubscribe and tracking links in an old
-- email keep working, and experiments keep counting what was sent.
CREATE VIEW all_messages AS
    SELECT o.id, o.tenant_id, o.customer_id, o.execution_id, e.journey_id, e.version, o.node_id, o.channel, o.purpose,
        o.template, o.variant, o.status, o.created_at, o.finished_at, false AS archived
    FROM outbox_messages o JOIN executions e ON e.id=o.execution_id
    UNION ALL
    SELECT id, tenant_id, customer_id, execution_id, journey_id, version, node_id, channel, purpose,
        template, variant, status, created_at, finished_at, true
    FROM archived_messages;

-- Members of an archived audience, so restoring it brings them back.
ALTER TABLE audiences ADD COLUMN archived_at timestamptz;
CREATE TABLE archived_audience_members (
    tenant_id    uuid NOT NULL,
    audience_id  text NOT NULL,
    customer_id  text NOT NULL,
    is_member    boolean NOT NULL,
    changed_at   timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, audience_id, customer_id)
);
CREATE INDEX archived_audience_members_customer_idx ON archived_audience_members (tenant_id, customer_id);

-- An event whose data nothing can still need keeps its id, so a repeat is
-- still recognised, and loses its data.
ALTER TABLE event_inbox ADD COLUMN compacted_at timestamptz;

-- {"executions_after_days", "journeys_after_days", "audiences_after_days",
--  "events_after_days"}: what the hourly sweep archives. NULL: nothing.
ALTER TABLE tenant_settings ADD COLUMN archive jsonb;

-- Engagement reported late, for a message already archived, still counts as
-- engagement with that message.
CREATE OR REPLACE FUNCTION analytics_from_event() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    anonymous text := analytics_text(NEW.data, 'anonymous_id');
    verb text := split_part(NEW.event_type, '.', 2);
    m record;
BEGIN
    IF anonymous IS NOT NULL THEN
        PERFORM analytics_link(NEW.tenant_id, anonymous, NEW.customer_id, NEW.received_at);
    END IF;
    -- What a customer did with one of our messages, such as email.clicked.
    IF verb IN ('delivered','displayed','opened','clicked','replied','bounced','complained','unsubscribed')
        AND NEW.data->>'message_id' ~ '^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$' THEN
        SELECT o.id, o.channel, o.node_id, o.execution_id, e.journey_id, e.version INTO m
            FROM outbox_messages o JOIN executions e ON e.id=o.execution_id
            WHERE o.id=(NEW.data->>'message_id')::uuid AND o.tenant_id=NEW.tenant_id AND o.customer_id=NEW.customer_id
              AND o.channel=split_part(NEW.event_type, '.', 1);
        IF NOT FOUND THEN
            SELECT a.id, a.channel, a.node_id, a.execution_id, a.journey_id, a.version INTO m
                FROM archived_messages a
                WHERE a.id=(NEW.data->>'message_id')::uuid AND a.tenant_id=NEW.tenant_id AND a.customer_id=NEW.customer_id
                  AND a.channel=split_part(NEW.event_type, '.', 1);
        END IF;
        IF FOUND THEN
            INSERT INTO analytics_events (tenant_id, event_id, origin, event_name, occurred_at, received_at, customer_id, source,
                channel, journey_id, journey_version, journey_step_id, execution_id, message_id, properties, batch_id)
            VALUES (NEW.tenant_id, NEW.event_id::text, 'pyoutreach', 'message.' || verb, NEW.occurred_at, NEW.received_at,
                NEW.customer_id, 'journey', m.channel, m.journey_id, m.version, m.node_id, m.execution_id, m.id, NEW.data, NEW.batch_id)
            ON CONFLICT DO NOTHING;
            RETURN NULL;
        END IF;
    END IF;
    INSERT INTO analytics_events (tenant_id, event_id, origin, event_name, occurred_at, received_at, customer_id, anonymous_id,
        source, medium, campaign_id, conversion_id, revenue, currency, properties, batch_id)
    VALUES (NEW.tenant_id, NEW.event_id::text, 'events', NEW.event_type, NEW.occurred_at, NEW.received_at, NEW.customer_id, anonymous,
        analytics_text(NEW.data, 'utm_source'), analytics_text(NEW.data, 'utm_medium'), analytics_text(NEW.data, 'utm_campaign'),
        analytics_text(NEW.data, 'conversion_id'), analytics_number(NEW.data->>'revenue'), upper(analytics_text(NEW.data, 'currency')),
        NEW.data, NEW.batch_id)
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;
