-- PyOutreach journey runtime. PyOutreach owns every table here; nothing is
-- shared with PyCustomerHub. `customer_id` is the PyCustomerHub profile id.

CREATE TABLE journeys (
    id                uuid PRIMARY KEY,
    tenant_id         uuid NOT NULL,
    name              text NOT NULL,
    draft             jsonb NOT NULL,
    draft_revision    integer NOT NULL DEFAULT 1,
    -- The single version new customers enter. NULL = not accepting entries.
    published_version integer,
    created_at        timestamptz NOT NULL,
    updated_at        timestamptz NOT NULL,
    UNIQUE (tenant_id, name)
);

CREATE TABLE journey_versions (
    journey_id    uuid NOT NULL REFERENCES journeys (id),
    version       integer NOT NULL,
    tenant_id     uuid NOT NULL,
    graph         jsonb NOT NULL,
    trigger_kind  text NOT NULL,
    trigger_key   text NOT NULL,
    published_by  text NOT NULL,
    published_at  timestamptz NOT NULL,
    PRIMARY KEY (journey_id, version)
);
CREATE INDEX journey_versions_trigger_idx ON journey_versions (tenant_id, trigger_kind, trigger_key);

CREATE FUNCTION journey_versions_immutable() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'published journey versions are immutable';
END $$;
CREATE TRIGGER journey_versions_no_update BEFORE UPDATE ON journey_versions
    FOR EACH ROW EXECUTE FUNCTION journey_versions_immutable();

CREATE TABLE event_inbox (
    seq          bigserial PRIMARY KEY,
    tenant_id    uuid NOT NULL,
    event_id     uuid NOT NULL,
    customer_id  text NOT NULL,
    event_type   text NOT NULL,
    occurred_at  timestamptz NOT NULL,
    data         jsonb NOT NULL,
    received_at  timestamptz NOT NULL,
    UNIQUE (tenant_id, event_id)
);
CREATE INDEX event_inbox_customer_idx ON event_inbox (tenant_id, customer_id, seq);

CREATE TABLE executions (
    id             uuid PRIMARY KEY,
    tenant_id      uuid NOT NULL,
    journey_id     uuid NOT NULL,
    version        integer NOT NULL,
    customer_id    text NOT NULL,
    -- Why the customer entered; `entry_key` makes entry idempotent.
    entry_source   text NOT NULL,
    entry_key      text NOT NULL,
    -- Journey key value (e.g. an appointment id); '' when not keyed.
    instance_key   text NOT NULL DEFAULT '',
    status         text NOT NULL CHECK (status IN
        ('pending','running','waiting','paused','completed','exited','failed','cancelled')),
    paused_from    text,
    current_node   text NOT NULL,
    step_no        integer NOT NULL DEFAULT 0,
    vars           jsonb NOT NULL DEFAULT '{}',
    -- Last event that moved this execution (the trigger, then each match).
    event          jsonb,
    -- Inbox positions: entering the current node, entering the previous one,
    -- and the last event consumed. An event wait looks back to the previous
    -- node but never reuses a consumed event.
    node_seq       bigint NOT NULL,
    prev_node_seq  bigint NOT NULL,
    consumed_seq   bigint NOT NULL,
    -- When a worker should next look at this. NULL once finished.
    wake_at        timestamptz,
    deadline       timestamptz,
    lease_token    uuid,
    lease_until    timestamptz,
    attempts       integer NOT NULL DEFAULT 0,
    last_error     text,
    exit_reason    text,
    created_at     timestamptz NOT NULL,
    updated_at     timestamptz NOT NULL,
    finished_at    timestamptz,
    FOREIGN KEY (journey_id, version) REFERENCES journey_versions (journey_id, version),
    UNIQUE (journey_id, customer_id, entry_key)
);
CREATE INDEX executions_due_idx ON executions (wake_at)
    WHERE status IN ('pending','running','waiting');
CREATE INDEX executions_customer_idx ON executions (tenant_id, customer_id, created_at DESC);
CREATE INDEX executions_journey_idx ON executions (tenant_id, journey_id, created_at DESC);

CREATE TABLE event_subscriptions (
    execution_id  uuid NOT NULL REFERENCES executions (id) ON DELETE CASCADE,
    tenant_id     uuid NOT NULL,
    customer_id   text NOT NULL,
    event_type    text NOT NULL,
    PRIMARY KEY (execution_id, event_type)
);
CREATE INDEX event_subscriptions_match_idx ON event_subscriptions (tenant_id, customer_id, event_type);

-- Append-only history. The unique key also stops a step being recorded twice.
CREATE TABLE execution_steps (
    id            bigserial PRIMARY KEY,
    execution_id  uuid NOT NULL REFERENCES executions (id) ON DELETE CASCADE,
    step_no       integer NOT NULL,
    phase         text NOT NULL CHECK (phase IN ('waiting','done','failed')),
    node_id       text NOT NULL,
    node_kind     text NOT NULL,
    detail        jsonb NOT NULL,
    created_at    timestamptz NOT NULL,
    UNIQUE (execution_id, step_no, phase)
);

CREATE TABLE outbox_messages (
    id               uuid PRIMARY KEY,
    tenant_id        uuid NOT NULL,
    execution_id     uuid NOT NULL REFERENCES executions (id) ON DELETE CASCADE,
    step_no          integer NOT NULL,
    node_id          text NOT NULL,
    customer_id      text NOT NULL,
    channel          text NOT NULL,
    template         text NOT NULL,
    context          jsonb NOT NULL,
    status           text NOT NULL CHECK (status IN
        ('queued','sending','sent','failed','suppressed','unknown','expired','cancelled')),
    detail           jsonb,
    provider_ref     text,
    attempts         integer NOT NULL DEFAULT 0,
    next_attempt_at  timestamptz NOT NULL,
    reserved_at      timestamptz,
    expires_at       timestamptz NOT NULL,
    lease_token      uuid,
    lease_until      timestamptz,
    created_at       timestamptz NOT NULL,
    finished_at      timestamptz,
    UNIQUE (execution_id, step_no)
);
CREATE INDEX outbox_due_idx ON outbox_messages (next_attempt_at) WHERE status IN ('queued','sending');
CREATE INDEX outbox_customer_idx ON outbox_messages (tenant_id, customer_id, reserved_at);

CREATE TABLE contact_limits (
    id              uuid PRIMARY KEY,
    tenant_id       uuid NOT NULL,
    channel         text,              -- NULL = across every channel
    max_messages    integer NOT NULL CHECK (max_messages >= 0),
    window_seconds  bigint NOT NULL CHECK (window_seconds > 0),
    created_at      timestamptz NOT NULL
);
CREATE INDEX contact_limits_tenant_idx ON contact_limits (tenant_id);

-- Profiles PyCustomerHub has merged away, so late events reach the survivor.
CREATE TABLE customer_aliases (
    tenant_id    uuid NOT NULL,
    alias_id     text NOT NULL,
    customer_id  text NOT NULL,
    PRIMARY KEY (tenant_id, alias_id)
);

-- Last known membership per audience, kept only to detect real transitions.
-- PyCustomerHub still defines and evaluates audiences.
CREATE TABLE audience_members (
    tenant_id    uuid NOT NULL,
    audience_id  text NOT NULL,
    customer_id  text NOT NULL,
    is_member    boolean NOT NULL,
    changed_at   timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, audience_id, customer_id)
);
CREATE INDEX audience_members_customer_idx ON audience_members (tenant_id, customer_id);

CREATE TABLE audit_log (
    id          bigserial PRIMARY KEY,
    tenant_id   uuid NOT NULL,
    actor       text NOT NULL,
    action      text NOT NULL,
    subject     text NOT NULL,
    detail      jsonb NOT NULL DEFAULT '{}',
    created_at  timestamptz NOT NULL
);
CREATE INDEX audit_log_tenant_idx ON audit_log (tenant_id, id DESC);
