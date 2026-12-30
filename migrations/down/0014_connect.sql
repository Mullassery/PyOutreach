-- Undoes 0014_connect.sql. It deletes every conversation on a channel other
-- than WhatsApp, employees, agents with what they were asked, and usage counts.
-- WhatsApp's conversations, campaigns and settings stay, but a number that a
-- registered agent answered loses its assistant: the version before this one
-- cannot read that setting.
-- Stop PyOutreach, take a backup, then:
--   psql "$DATABASE_URL" -v ON_ERROR_STOP=1 --single-transaction -f migrations/down/0014_connect.sql
-- and start the version before this one.
DROP TRIGGER count_outbox ON outbox_messages;
DROP TRIGGER count_reply ON conversation_messages;
DROP FUNCTION count_outbox();
DROP FUNCTION count_reply();
DROP FUNCTION count_usage(uuid, timestamptz, text, text);
DROP TABLE usage_counts;
DROP TABLE agent_tasks;
DROP TABLE agents;
DELETE FROM conversations WHERE channel <> 'whatsapp';
DROP INDEX conversations_employee_idx;
ALTER TABLE conversations DROP CONSTRAINT conversations_one_kind_check;
ALTER TABLE conversations DROP COLUMN party, DROP COLUMN employee_id, DROP COLUMN thread;
ALTER TABLE conversations DROP CONSTRAINT conversations_channel_check;
ALTER TABLE conversations ADD CONSTRAINT conversations_channel_check CHECK (channel = 'whatsapp');
DROP TABLE employee_links;
DROP TABLE employees;
DROP TABLE channel_accounts;
UPDATE whatsapp_accounts SET config = config - 'assistant' WHERE config #>> '{assistant,auto,agent}' IS NOT NULL;
DELETE FROM _sqlx_migrations WHERE version = 14;
