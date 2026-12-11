-- Whether a lost answer may be answered by sending again depends on the route
-- this message took, not on its channel: one tenant's email goes to a
-- provider, another's to a delivery address that discards repeats.
ALTER TABLE outbox_messages
    ADD COLUMN repeatable boolean NOT NULL DEFAULT false,
    -- Set when it is queued again without knowing if the last try arrived.
    ADD COLUMN may_have_arrived boolean NOT NULL DEFAULT false;
