-- Run in PyCustomerHub's database. PyReverseETL reads this view and PyOutreach
-- receives its rows. `audience_membership_events` is append-only, so each
-- change is one row with a stable id, which is what makes a sync incremental.
-- uuid and timestamp columns are cast to text because PyReverseETL reads
-- native uuid columns as null.
CREATE OR REPLACE VIEW pyoutreach_audience_changes AS
SELECT id::text          AS id,
       tenant_id::text   AS tenant_id,
       audience_id::text AS audience_id,
       profile_id::text  AS profile_id,
       kind,
       to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS created_at
FROM audience_membership_events;
