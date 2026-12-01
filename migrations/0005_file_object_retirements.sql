-- Keep an external object deletion request durable when a file row is
-- detached by an edit or purge.  The current files.object_ref column is the
-- live object only; an old object must not be overwritten by a re-attached
-- Slack file before its deletion has been acknowledged.
--
-- A pending retirement is intentionally separate from the file's current
-- object metadata.  This lets a later message reuse the same Slack file ID
-- and download a new object while the old object remains independently
-- fenced for deletion.

CREATE TABLE IF NOT EXISTS file_object_retirements (
    id              uuid PRIMARY KEY,
    file_id         uuid NOT NULL REFERENCES files(id) ON DELETE RESTRICT,
    object_ref      text NOT NULL,
    state           text NOT NULL DEFAULT 'pending'
                    CHECK (state IN ('pending')),
    requested_at    timestamptz NOT NULL DEFAULT now(),
    UNIQUE (file_id, object_ref)
);

CREATE INDEX IF NOT EXISTS file_object_retirements_pending_idx
    ON file_object_retirements (file_id, state, requested_at);

GRANT SELECT, INSERT, UPDATE, DELETE ON file_object_retirements TO slacklogger_app;
