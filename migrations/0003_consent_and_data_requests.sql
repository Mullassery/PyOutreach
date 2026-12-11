-- PyConsent (consent.v1) and PyDSR (dsr-task.v1).

-- Marketing messages need consent. Transactional ones rest on the contract
-- with the customer, as in PyConsent's purposes.
ALTER TABLE outbox_messages ADD COLUMN purpose text NOT NULL DEFAULT 'marketing'
    CHECK (purpose IN ('marketing','transactional'));

-- PyConsent's ledger: the newest record per subject, and the highest revision
-- seen, applied or not. A subject is the consent platform's own person id.
CREATE TABLE consent_state (
    tenant_id            uuid NOT NULL,
    subject_id           text NOT NULL,
    -- Null until something says which customer this subject is.
    customer_id          text,
    record               jsonb,
    latest_revision      bigint NOT NULL DEFAULT 0,
    needs_reconciliation boolean NOT NULL DEFAULT false,
    updated_at           timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, subject_id)
);
CREATE INDEX consent_state_customer_idx ON consent_state (tenant_id, customer_id);
CREATE TABLE consent_events_seen (
    tenant_id   uuid NOT NULL,
    event_id    text NOT NULL,
    received_at timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, event_id)
);

-- GDPR Art. 18 restrictions (scope 'all') and Art. 21 objections.
CREATE TABLE processing_restrictions (
    tenant_id   uuid NOT NULL,
    customer_id text NOT NULL,
    scope       text NOT NULL,
    request_id  text NOT NULL,
    created_at  timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, customer_id, scope)
);

-- Who was erased, as a fingerprint only, so a late event or a repeated sync
-- cannot bring them back.
CREATE TABLE erased_customers (
    tenant_id   uuid NOT NULL,
    fingerprint text NOT NULL,
    erased_at   timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, fingerprint)
);

-- What was answered to PyDSR. No personal data.
CREATE TABLE dsr_task_log (
    id           bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    tenant_id    uuid NOT NULL,
    request_id   text NOT NULL,
    task_id      text NOT NULL,
    request_type text NOT NULL,
    outcome      text NOT NULL,
    detail       text,
    created_at   timestamptz NOT NULL
);
