-- Undoes 0013_whatsapp.sql. It deletes every conversation, campaign record and
-- WhatsApp setting. Journeys, templates and sent messages stay.
-- Stop PyOutreach, take a backup, then:
--   psql "$DATABASE_URL" -v ON_ERROR_STOP=1 --single-transaction -f migrations/down/0013_whatsapp.sql
-- and start the version before this one.
DROP TABLE api_requests;
DROP TRIGGER engagement_feed_event ON analytics_events;
DROP FUNCTION engagement_feed_event();
DROP TABLE engagement_feed;
DROP TABLE conversation_handovers;
DROP INDEX customers_phone_idx;
DROP TABLE signup_links;
DROP TABLE conversation_files;
DROP TABLE quick_replies;
DROP TABLE agent_proposals;
DROP TABLE campaign_groups;
DROP TABLE campaign_days;
DROP TABLE campaign_recipients;
DROP TABLE campaigns;
DROP TABLE channel_events;
DROP TABLE conversation_messages;
DROP TABLE conversations;
DROP FUNCTION tell_conversation();
DROP FUNCTION engagement_feed_message();
DROP FUNCTION engagement_feed_conversation();
DROP FUNCTION engagement_feed_handover();
DROP TABLE whatsapp_templates;
DROP TABLE whatsapp_accounts;
ALTER TABLE templates DROP COLUMN whatsapp;
ALTER TABLE outbox_messages DROP COLUMN held_back_at;
ALTER TABLE tenant_settings DROP COLUMN message_lifetime_hours;
DELETE FROM _sqlx_migrations WHERE version = 13;
