-- Undoes 0013_whatsapp.sql. It deletes every conversation, campaign record and
-- WhatsApp setting. Journeys, templates and sent messages stay.
-- Stop PyOutreach, take a backup, then:
--   psql "$DATABASE_URL" -v ON_ERROR_STOP=1 --single-transaction -f migrations/down/0013_whatsapp.sql
-- and start the version before this one.
DROP INDEX customers_phone_idx;
DROP TABLE agent_proposals;
DROP TABLE campaigns;
DROP TABLE channel_events;
DROP TABLE conversation_messages;
DROP TABLE conversations;
DROP TABLE whatsapp_templates;
DROP TABLE whatsapp_accounts;
ALTER TABLE templates DROP COLUMN whatsapp;
DELETE FROM _sqlx_migrations WHERE version = 13;
