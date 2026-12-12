-- Which variant of a studio email each customer got, for experiments that
-- shift people towards the variant doing best. Kept so a customer always
-- gets the same one, whatever the shares are later.
CREATE TABLE variant_assignments (
    tenant_id    uuid NOT NULL,
    sandbox      boolean NOT NULL DEFAULT false,
    template     text NOT NULL,
    customer_id  text NOT NULL,
    variant      text NOT NULL,
    assigned_at  timestamptz NOT NULL,
    PRIMARY KEY (tenant_id, template, customer_id)
);
CREATE INDEX variant_assignments_customer_idx ON variant_assignments (tenant_id, customer_id);
CREATE TRIGGER variant_assignments_mark_sandbox BEFORE INSERT ON variant_assignments FOR EACH ROW EXECUTE FUNCTION mark_sandbox();

-- Results per variant are counted from sent messages of one email.
CREATE INDEX outbox_template_variant_idx ON outbox_messages (tenant_id, template, variant) WHERE status='sent' AND variant IS NOT NULL;
