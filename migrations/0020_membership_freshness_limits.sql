-- Relax the freshness/interval column limits of membership_sync_state (0013)
-- and workspace_directory_state (0015) from 3600 seconds to 7 days (604800).
-- The table-level checks stay: interval_seconds < freshness_seconds, the claim
-- shape in 0013 and fresh_until = observed_at + freshness_seconds in 0015.
-- DDL only: no row is changed and no freshness is extended by this migration.
-- Existing rows keep their values until the owner migration script or the
-- directory reconcile updates them. Rows stay valid for older binaries, which
-- do not range-check stored values. Rolling the limits back requires first
-- returning every row to values <= 3600.
-- The names are those PostgreSQL derives for column CHECKs in 0013 and 0015;
-- a missing name fails the migration instead of leaving the old limit in place.
ALTER TABLE membership_sync_state
    DROP CONSTRAINT membership_sync_state_freshness_seconds_check,
    DROP CONSTRAINT membership_sync_state_interval_seconds_check,
    ADD CONSTRAINT membership_sync_state_freshness_seconds_limit
        CHECK (freshness_seconds BETWEEN 60 AND 604800),
    ADD CONSTRAINT membership_sync_state_interval_seconds_limit
        CHECK (interval_seconds BETWEEN 1 AND 604800);

ALTER TABLE workspace_directory_state
    DROP CONSTRAINT workspace_directory_state_freshness_seconds_check,
    DROP CONSTRAINT workspace_directory_state_interval_seconds_check,
    ADD CONSTRAINT workspace_directory_state_freshness_seconds_limit
        CHECK (freshness_seconds BETWEEN 60 AND 604800),
    ADD CONSTRAINT workspace_directory_state_interval_seconds_limit
        CHECK (interval_seconds BETWEEN 1 AND 604800);
