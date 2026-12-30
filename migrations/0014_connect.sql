-- PyOutreach Connect: conversations on other channels, with employees as well
-- as customers, and AI agents of other makers. Undone by down/0014_connect.sql.

-- An account on a channel other than WhatsApp. Secrets are named here, or
-- encrypted when the channel hands out new ones by itself.
CREATE TABLE channel_accounts (
    id               uuid PRIMARY KEY,
    tenant_id        uuid NOT NULL,
    channel          text NOT NULL CHECK (channel IN ('web_chat','instagram','tiktok','slack','teams')),
    name             text NOT NULL,
    -- Its id there. Belongs to one tenant only.
    address          text NOT NULL,
    config           jsonb NOT NULL,
    token_sealed     text,
    token_expires_at timestamptz,
    status           text NOT NULL DEFAULT 'unchecked' CHECK (status IN ('unchecked','connected','error')),
    issue            text,
    held_until       timestamptz,
    last_webhook_at  timestamptz,
    updated_by       text NOT NULL,
    updated_at       timestamptz NOT NULL,
    UNIQUE (channel, address)
);
CREATE INDEX channel_accounts_tenant_idx ON channel_accounts (tenant_id);

-- People who work here. Never the same as customers, even with one address.
CREATE TABLE employees (
    tenant_id   uuid NOT NULL,
    employee_id text NOT NULL,
    name        text NOT NULL,
    email       text,
    active      boolean NOT NULL DEFAULT true,
    updated_by  text NOT NULL,
    updated_at  timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, employee_id)
);
CREATE UNIQUE INDEX employees_email_idx ON employees (tenant_id, lower(email)) WHERE email IS NOT NULL;

-- Who somebody on Slack or Teams is.
CREATE TABLE employee_links (
    account_id  uuid NOT NULL REFERENCES channel_accounts ON DELETE CASCADE,
    person      text NOT NULL,
    tenant_id   uuid NOT NULL,
    employee_id text NOT NULL,
    linked_by   text NOT NULL,
    linked_at   timestamptz NOT NULL,
    PRIMARY KEY (account_id, person),
    FOREIGN KEY (tenant_id, employee_id) REFERENCES employees ON DELETE CASCADE
);

ALTER TABLE conversations DROP CONSTRAINT conversations_channel_check;
ALTER TABLE conversations ADD CONSTRAINT conversations_channel_check
    CHECK (channel IN ('whatsapp','web_chat','instagram','tiktok','slack','teams'));
ALTER TABLE conversations
    ADD COLUMN party text NOT NULL DEFAULT 'customer' CHECK (party IN ('customer','employee')),
    ADD COLUMN employee_id text,
    -- Where an answer goes, as the channel wants it.
    ADD COLUMN thread jsonb,
    -- The two kinds of people are never mixed.
    ADD CONSTRAINT conversations_one_kind_check CHECK (CASE party WHEN 'customer' THEN employee_id IS NULL ELSE customer_id IS NULL END);
CREATE INDEX conversations_employee_idx ON conversations (tenant_id, employee_id) WHERE employee_id IS NOT NULL;

-- AI agents of others that may be asked. What each may do is written here.
CREATE TABLE agents (
    tenant_id      uuid NOT NULL,
    key            text NOT NULL,
    name           text NOT NULL,
    description    text NOT NULL DEFAULT '',
    protocol       text NOT NULL,
    url            text NOT NULL,
    secret_env     text,
    config         jsonb NOT NULL DEFAULT '{}',
    -- Whose questions it may see.
    parties        text[] NOT NULL DEFAULT '{}',
    -- Whether its answers may go out without a person, within the rules.
    may_answer     boolean NOT NULL DEFAULT false,
    sees_history   boolean NOT NULL DEFAULT false,
    open_to_agents boolean NOT NULL DEFAULT false,
    active         boolean NOT NULL DEFAULT true,
    -- What it said about itself when it was asked.
    found          jsonb NOT NULL DEFAULT '{}',
    status         text NOT NULL DEFAULT 'unchecked' CHECK (status IN ('unchecked','connected','error')),
    issue          text,
    checked_at     timestamptz,
    updated_by     text NOT NULL,
    updated_at     timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, key)
);

-- Every question to an agent, and what became of it.
CREATE TABLE agent_tasks (
    id              uuid PRIMARY KEY,
    tenant_id       uuid NOT NULL,
    agent           text NOT NULL,
    conversation_id uuid REFERENCES conversations ON DELETE CASCADE,
    parent_id       uuid REFERENCES agent_tasks ON DELETE SET NULL,
    depth           integer NOT NULL DEFAULT 0,
    -- `customer`, `employee`, `agent` or `staff`, and for the last two who.
    asked_as        text NOT NULL CHECK (asked_as IN ('customer','employee','agent','staff')),
    asked_by        text,
    request_key     text NOT NULL,
    question        text NOT NULL,
    input           jsonb NOT NULL DEFAULT '{}',
    state           text NOT NULL DEFAULT 'queued' CHECK (state IN ('queued','working','done','failed','cancelled')),
    remote_id       text,
    answer          text,
    needs_person    boolean NOT NULL DEFAULT false,
    reason          text,
    error           text,
    attempts        integer NOT NULL DEFAULT 0,
    next_at         timestamptz,
    deadline_at     timestamptz NOT NULL,
    created_at      timestamptz NOT NULL,
    finished_at     timestamptz,
    UNIQUE (tenant_id, request_key)
);
CREATE INDEX agent_tasks_due_idx ON agent_tasks (next_at) WHERE next_at IS NOT NULL;
CREATE INDEX agent_tasks_agent_idx ON agent_tasks (tenant_id, agent, created_at DESC);
CREATE INDEX agent_tasks_conversation_idx ON agent_tasks (conversation_id) WHERE conversation_id IS NOT NULL;

-- What each tenant used, by month. It stays when messages are deleted.
CREATE TABLE usage_counts (
    tenant_id uuid NOT NULL,
    month     date NOT NULL,
    -- `messages`, `assistant` or `agent_tasks`
    kind      text NOT NULL,
    -- The channel, or the agent.
    what      text NOT NULL,
    n         bigint NOT NULL,
    PRIMARY KEY (tenant_id, month, kind, what)
);

CREATE FUNCTION count_usage(t uuid, at timestamptz, k text, w text) RETURNS void LANGUAGE sql AS $$
    INSERT INTO usage_counts VALUES (t, date_trunc('month', at AT TIME ZONE 'UTC')::date, k, w, 1)
    ON CONFLICT (tenant_id, month, kind, what) DO UPDATE SET n=usage_counts.n+1
$$;

-- Counted when it is sent, once, whatever is reported later.
CREATE FUNCTION count_reply() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM count_usage(NEW.tenant_id, NEW.sent_at, 'messages', (SELECT channel FROM conversations WHERE id=NEW.conversation_id));
    RETURN NULL;
END $$;
CREATE TRIGGER count_reply AFTER UPDATE OF sent_at ON conversation_messages FOR EACH ROW
    WHEN (OLD.sent_at IS NULL AND NEW.sent_at IS NOT NULL AND NEW.direction='out' AND NEW.origin IS NULL AND NEW.outbox_message_id IS NULL)
    EXECUTE FUNCTION count_reply();

CREATE FUNCTION count_outbox() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    PERFORM count_usage(NEW.tenant_id, COALESCE(NEW.finished_at, now()), 'messages', NEW.channel);
    RETURN NULL;
END $$;
CREATE TRIGGER count_outbox AFTER UPDATE OF status ON outbox_messages FOR EACH ROW
    WHEN (NEW.status='sent' AND OLD.status<>'sent' AND NOT NEW.sandbox) EXECUTE FUNCTION count_outbox();
