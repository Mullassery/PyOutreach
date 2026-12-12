-- Analytics: one row per thing that happened, whoever reported it. Reports
-- read only this table, never the engine's own, so the engine can change or
-- be cleaned up without changing a number.
--
-- Journeys and messages are recorded by triggers: in the same transaction as
-- the work itself, so neither can exist without the other.

CREATE TABLE analytics_events (
    tenant_id       uuid NOT NULL,
    event_id        text NOT NULL,
    -- 'pyoutreach': journeys and messages. 'events': also reached journeys.
    -- Anything else names the sender, and is for analytics only.
    origin          text NOT NULL,
    event_name      text NOT NULL,
    occurred_at     timestamptz NOT NULL,
    received_at     timestamptz NOT NULL,
    customer_id     text,
    anonymous_id    text,
    person          text NOT NULL GENERATED ALWAYS AS (COALESCE(customer_id, 'anonymous:' || anonymous_id)) STORED,
    source          text,
    medium          text,
    campaign_id     text,
    channel         text,
    journey_id      uuid,
    journey_version integer,
    journey_step_id text,
    execution_id    uuid,
    message_id      uuid,
    -- Names the conversion itself, such as an order number. Two events with
    -- the same one count once.
    conversion_id   text,
    revenue         numeric,
    currency        text,
    -- As received.
    properties      jsonb NOT NULL DEFAULT '{}',
    batch_id        text,
    PRIMARY KEY (tenant_id, event_id)
);
CREATE INDEX analytics_events_name_idx ON analytics_events (tenant_id, event_name, occurred_at);
CREATE INDEX analytics_events_person_idx ON analytics_events (tenant_id, person, occurred_at);
CREATE INDEX analytics_events_customer_idx ON analytics_events (tenant_id, customer_id);
CREATE INDEX analytics_events_anonymous_idx ON analytics_events (tenant_id, anonymous_id) WHERE customer_id IS NULL;
CREATE INDEX analytics_events_execution_idx ON analytics_events (execution_id) WHERE execution_id IS NOT NULL;
CREATE INDEX analytics_events_batch_idx ON analytics_events (tenant_id, batch_id) WHERE batch_id IS NOT NULL;

-- Which customer an anonymous visitor turned out to be.
CREATE TABLE analytics_identities (
    tenant_id    uuid NOT NULL,
    anonymous_id text NOT NULL,
    customer_id  text NOT NULL,
    linked_at    timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, anonymous_id)
);
CREATE INDEX analytics_identities_customer_idx ON analytics_identities (tenant_id, customer_id);

-- What counts as a conversion. Applied when a report is read, so a new goal
-- also covers the past.
CREATE TABLE analytics_goals (
    tenant_id   uuid NOT NULL,
    key         text NOT NULL,
    config      jsonb NOT NULL,
    updated_by  text NOT NULL,
    updated_at  timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, key)
);

-- What reports may read: not people whose data may only be stored.
CREATE VIEW analytics AS SELECT * FROM analytics_events e WHERE customer_id IS NULL OR NOT EXISTS
    (SELECT 1 FROM processing_restrictions r WHERE r.tenant_id=e.tenant_id AND r.customer_id=e.customer_id
        AND r.scope IN ('all','analytics','profiling'));

-- The first of these fields that has a value.
CREATE FUNCTION analytics_text(data jsonb, VARIADIC keys text[]) RETURNS text LANGUAGE sql IMMUTABLE AS $$
    SELECT left(btrim(data->>k), 200) FROM unnest(keys) WITH ORDINALITY u(k, n)
    WHERE jsonb_typeof(data->k) IN ('string','number') AND btrim(data->>k) <> '' ORDER BY n LIMIT 1
$$;
CREATE FUNCTION analytics_number(t text) RETURNS numeric LANGUAGE sql IMMUTABLE AS $$
    SELECT CASE WHEN t ~ '^-?\d{1,18}(\.\d{1,12})?$' THEN t::numeric END
$$;

-- From now on, and for what they did before, this visitor is this customer.
CREATE FUNCTION analytics_link(tenant uuid, anonymous text, customer text, at timestamptz) RETURNS void LANGUAGE plpgsql AS $$
BEGIN
    PERFORM pg_advisory_xact_lock(hashtextextended(tenant || ':anonymous:' || anonymous, 0));
    INSERT INTO analytics_identities VALUES (tenant, anonymous, customer, at)
        ON CONFLICT (tenant_id, anonymous_id) DO UPDATE SET customer_id=customer, linked_at=at;
    UPDATE analytics_events SET customer_id=customer WHERE tenant_id=tenant AND anonymous_id=anonymous AND customer_id IS NULL;
END $$;

CREATE FUNCTION analytics_from_event() RETURNS trigger LANGUAGE plpgsql AS $$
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
CREATE TRIGGER event_inbox_analytics AFTER INSERT ON event_inbox FOR EACH ROW EXECUTE FUNCTION analytics_from_event();

CREATE FUNCTION analytics_from_execution() RETURNS trigger LANGUAGE plpgsql AS $$
DECLARE
    what text := CASE WHEN TG_OP='INSERT' THEN 'entered' ELSE NEW.status END;
BEGIN
    INSERT INTO analytics_events (tenant_id, event_id, origin, event_name, occurred_at, received_at, customer_id, source,
        journey_id, journey_version, journey_step_id, execution_id, properties, batch_id)
    VALUES (NEW.tenant_id, 'journey:' || NEW.id || ':' || what, 'pyoutreach', 'journey.' || what,
        COALESCE(NEW.finished_at, NEW.created_at), NEW.updated_at, NEW.customer_id, 'journey', NEW.journey_id, NEW.version,
        NEW.current_node, NEW.id, jsonb_strip_nulls(jsonb_build_object('entry_source', NEW.entry_source, 'reason', NEW.exit_reason)),
        NEW.batch_id)
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER executions_analytics_enter AFTER INSERT ON executions FOR EACH ROW EXECUTE FUNCTION analytics_from_execution();
CREATE TRIGGER executions_analytics_finish AFTER UPDATE OF status ON executions FOR EACH ROW
    WHEN (NEW.status IS DISTINCT FROM OLD.status AND NEW.status IN ('completed','exited','failed','cancelled'))
    EXECUTE FUNCTION analytics_from_execution();

CREATE FUNCTION analytics_from_step() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO analytics_events (tenant_id, event_id, origin, event_name, occurred_at, received_at, customer_id, source,
        journey_id, journey_version, journey_step_id, execution_id, properties)
    SELECT e.tenant_id, 'step:' || NEW.id, 'pyoutreach', CASE NEW.phase WHEN 'done' THEN 'journey.step_finished' ELSE 'journey.step_waiting' END,
        NEW.created_at, NEW.created_at, e.customer_id, 'journey', e.journey_id, e.version, NEW.node_id, e.id,
        jsonb_strip_nulls(jsonb_build_object('kind', NEW.node_kind, 'next', NEW.detail->'next'))
    FROM executions e WHERE e.id=NEW.execution_id
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER execution_steps_analytics AFTER INSERT ON execution_steps FOR EACH ROW
    WHEN (NEW.phase IN ('done','waiting')) EXECUTE FUNCTION analytics_from_step();

CREATE FUNCTION analytics_from_message() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO analytics_events (tenant_id, event_id, origin, event_name, occurred_at, received_at, customer_id, source, channel,
        journey_id, journey_version, journey_step_id, execution_id, message_id, properties)
    SELECT NEW.tenant_id, 'message:' || NEW.id || ':' || NEW.status, 'pyoutreach', 'message.' || NEW.status,
        COALESCE(NEW.finished_at, NEW.created_at), COALESCE(NEW.finished_at, NEW.created_at), NEW.customer_id, 'journey', NEW.channel,
        e.journey_id, e.version, NEW.node_id, e.id, NEW.id, jsonb_strip_nulls(jsonb_build_object('template', NEW.template,
        'template_version', NEW.template_version, 'purpose', NEW.purpose, 'variant', NEW.variant, 'language', NEW.language, 'reason', NEW.detail->'reason'))
    FROM executions e WHERE e.id=NEW.execution_id
    ON CONFLICT DO NOTHING;
    RETURN NULL;
END $$;
CREATE TRIGGER outbox_analytics AFTER UPDATE OF status ON outbox_messages FOR EACH ROW
    WHEN (NEW.status IS DISTINCT FROM OLD.status AND NEW.status IN ('sent','failed','suppressed','unknown','expired','cancelled'))
    EXECUTE FUNCTION analytics_from_message();

-- No marketing at night: {"start": "21:00", "end": "08:00", "timezone": "Europe/Berlin", "timezone_path": [...]}
ALTER TABLE tenant_settings ADD COLUMN quiet_hours jsonb;
