-- Durable D0 purge state.  This migration deliberately keeps the source
-- tombstone and inbox identity rows while removing sensitive derivatives.
--
-- D0 is a synthetic, disposable environment.  Its explicit policy is
-- immediate purge (`d0_immediate_synthetic`, zero retention); deployments
-- with approved retention must replace this policy in a later migration
-- before accepting non-synthetic data.
--
-- Purge here is a logical application-level operation: sensitive columns are
-- cleared, inbox JSON is replaced by a fixed marker, and message/file links
-- are removed.  It is not a proof of physical erasure from MVCC old pages,
-- WAL, backups, statistics, or SSD media.  Production retention and physical
-- deletion requirements remain unapproved until a separate review.

ALTER TABLE deletion_tombstones
    ADD COLUMN IF NOT EXISTS purge_state text NOT NULL DEFAULT 'pending'
        CHECK (purge_state IN ('pending', 'blocked', 'completed')),
    ADD COLUMN IF NOT EXISTS purge_policy text NOT NULL DEFAULT 'd0_immediate_synthetic'
        CHECK (purge_policy IN ('d0_immediate_synthetic', 'approved_retention')),
    ADD COLUMN IF NOT EXISTS retention_until timestamptz NOT NULL DEFAULT now(),
    ADD COLUMN IF NOT EXISTS purge_requested_at timestamptz,
    ADD COLUMN IF NOT EXISTS purged_at timestamptz,
    ADD COLUMN IF NOT EXISTS purge_error_code text;

ALTER TABLE event_inbox
    ADD COLUMN IF NOT EXISTS payload_purged_at timestamptz;

CREATE INDEX IF NOT EXISTS deletion_tombstones_purge_idx
    ON deletion_tombstones (purge_state, retention_until, applied_at);

CREATE INDEX IF NOT EXISTS event_inbox_source_key_idx
    ON event_inbox (workspace_id, source_channel_id, source_ts);
