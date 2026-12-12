-- When a step's own wait ends. Set once the wait has begun, cleared when the
-- step is done, so a wait is never started twice.
ALTER TABLE executions ADD COLUMN ready_at timestamptz;

-- A journey a customer finished, until the journeys that follow it have
-- been offered the customer. Written in the same transaction as the finish.
CREATE TABLE journey_signals (
    execution_id uuid PRIMARY KEY,
    tenant_id    uuid NOT NULL,
    sandbox      boolean NOT NULL DEFAULT false,
    customer_id  text NOT NULL,
    journey_id   uuid NOT NULL,
    status       text NOT NULL,
    exit_reason  text,
    finished_at  timestamptz NOT NULL
);

-- A journey's own address for other systems. Only a hash of the secret part
-- is kept.
CREATE TABLE journey_hooks (
    token_hash  bytea PRIMARY KEY,
    tenant_id   uuid NOT NULL,
    journey_id  uuid NOT NULL UNIQUE,
    created_by  text NOT NULL,
    created_at  timestamptz NOT NULL
);

-- The next run of a scheduled journey, and how far the current run got.
CREATE TABLE journey_schedules (
    journey_id   uuid PRIMARY KEY,
    tenant_id    uuid NOT NULL,
    sandbox      boolean NOT NULL DEFAULT false,
    version      integer NOT NULL,
    next_run_at  timestamptz,
    run_at       timestamptz,
    cursor       text,
    last_run_at  timestamptz,
    entered      bigint NOT NULL DEFAULT 0,
    updated_at   timestamptz NOT NULL
);
CREATE INDEX journey_schedules_due_idx ON journey_schedules (next_run_at) WHERE next_run_at IS NOT NULL;
CREATE TRIGGER journey_signals_mark_sandbox BEFORE INSERT ON journey_signals FOR EACH ROW EXECUTE FUNCTION mark_sandbox();
CREATE TRIGGER journey_schedules_mark_sandbox BEFORE INSERT ON journey_schedules FOR EACH ROW EXECUTE FUNCTION mark_sandbox();
