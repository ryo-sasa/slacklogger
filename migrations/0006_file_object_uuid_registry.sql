-- Permanently fence every object UUID retired from a workspace.  The
-- pending retirement table is a work queue; this registry is the durable
-- identity history that remains after the external deletion is acknowledged
-- and after the file row itself is removed.

-- Reserve every published locator for its first file row as well.  The
-- retirement registry alone cannot close a race where one worker checks that
-- a UUID is not retired while another worker retires its current owner.  This
-- table deliberately keeps a plain file UUID instead of a foreign key: the
-- owner row may be deleted after external object removal, but the locator
-- reservation must remain immutable.
CREATE TABLE IF NOT EXISTS file_object_uuid_allocations (
    workspace_id    uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    object_ref      text NOT NULL,
    owner_file_id   uuid NOT NULL,
    allocated_at    timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, object_ref)
);

-- Backfill both live locators and detached pending-retirement locators before
-- application code starts reserving new values.  Existing ownership conflicts
-- are not repaired by guessing an owner: migration must fail closed.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1
        FROM (
            SELECT f.workspace_id, f.object_ref, f.id AS owner_file_id
            FROM files f
            WHERE f.object_ref IS NOT NULL
            UNION ALL
            SELECT f.workspace_id, r.object_ref, f.id AS owner_file_id
            FROM file_object_retirements r
            JOIN files f ON f.id = r.file_id
            WHERE r.state = 'pending'
        ) AS candidates
        GROUP BY workspace_id, object_ref
        HAVING count(DISTINCT owner_file_id) > 1
    ) THEN
        RAISE EXCEPTION 'archive object UUID allocation conflict';
    END IF;
END
$$;

WITH candidates AS (
    SELECT f.workspace_id, f.object_ref, f.id AS owner_file_id,
           f.created_at AS allocated_at, 0 AS priority
    FROM files f
    WHERE f.object_ref IS NOT NULL
    UNION ALL
    SELECT f.workspace_id, r.object_ref, f.id AS owner_file_id,
           COALESCE(r.requested_at, now()) AS allocated_at, 1 AS priority
    FROM file_object_retirements r
    JOIN files f ON f.id = r.file_id
    WHERE r.state = 'pending'
), chosen AS (
    SELECT DISTINCT ON (workspace_id, object_ref)
           workspace_id, object_ref, owner_file_id, allocated_at
    FROM candidates
    ORDER BY workspace_id, object_ref, priority, allocated_at, owner_file_id
)
INSERT INTO file_object_uuid_allocations
    (workspace_id, object_ref, owner_file_id, allocated_at)
SELECT workspace_id, object_ref, owner_file_id, allocated_at
FROM chosen
ON CONFLICT (workspace_id, object_ref) DO NOTHING;

CREATE TABLE IF NOT EXISTS file_object_uuid_registry (
    workspace_id    uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    object_ref      text NOT NULL,
    retired_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, object_ref)
);

-- Existing pending retirements and legacy retry_wait object rows must be
-- fenced before the new completion check is used by the app role.
INSERT INTO file_object_uuid_registry (workspace_id, object_ref, retired_at)
SELECT pending.workspace_id, pending.object_ref, pending.retired_at
FROM (
    SELECT f.workspace_id, r.object_ref, COALESCE(r.requested_at, now()) AS retired_at
    FROM file_object_retirements r
    JOIN files f ON f.id = r.file_id
    WHERE r.state = 'pending'
    UNION ALL
    SELECT f.workspace_id, f.object_ref, f.updated_at
    FROM files f
    WHERE f.state = 'retry_wait' AND f.object_ref IS NOT NULL
) AS pending
ON CONFLICT (workspace_id, object_ref) DO NOTHING;

-- A physical object UUID belongs to one current file row in a workspace.
-- Message sharing continues to use one file row with multiple message_links;
-- this index does not prevent that supported case.
CREATE UNIQUE INDEX IF NOT EXISTS files_workspace_object_ref_uidx
    ON files (workspace_id, object_ref)
    WHERE object_ref IS NOT NULL;

-- The app role may read and register identities, but UUID history is
-- owner/migration maintained and cannot be erased by application code.
GRANT SELECT, INSERT ON file_object_uuid_allocations TO slacklogger_app;
REVOKE UPDATE, DELETE, TRUNCATE ON file_object_uuid_allocations FROM slacklogger_app;
GRANT SELECT, INSERT ON file_object_uuid_registry TO slacklogger_app;
REVOKE UPDATE, DELETE, TRUNCATE ON file_object_uuid_registry FROM slacklogger_app;
