-- Display-name resolution from the legacy Slack export (users.json).
-- legacy_user_profiles holds only the name and the bot/deleted/app flags of a user
-- who has no current slack_users value. No image URL, handle (name), e-mail,
-- phone, timezone or auth field is stored. The import (scripts/generate_legacy_user_sql.py)
-- is owner-run only and never overwrites a row (ON CONFLICT DO NOTHING).
-- CREATE TABLE follows the instance default access method, which is tde_heap on the TDE
-- profile, like the earlier application tables (see 0008).
--
-- slack_users.avatar_retry_after is a suppression timestamp for the avatar refresher
-- (a user without an image, or a transient failure, is not retried before this time).
-- It is nullable and has no default, so existing rows are unchanged.
--
-- No role names appear here. Explicit owner grants are applied separately after review:
--   GRANT SELECT (workspace_id, slack_user_id, display_name, deleted, is_bot)
--       ON legacy_user_profiles TO <web role>;
--   GRANT SELECT (avatar_retry_after), UPDATE (avatar_retry_after)
--       ON slack_users TO <avatar refresher role>;   -- in addition to the 0014 grants
-- No application role gets INSERT, UPDATE or DELETE on legacy_user_profiles, and no
-- source_sha256, imported_at or is_app_user grant is needed by the web role.
-- A column-level grant to a missing role fails; do not grant before the role exists.
--
-- Rollback (only while no binary reads these objects; they hold no data other than
-- the imported names):
--   DROP TABLE legacy_user_profiles;
--   ALTER TABLE slack_users DROP COLUMN avatar_retry_after;
-- Rolling back removes the imported names; the current slack_users values are unaffected.

SET LOCAL lock_timeout = '2s';
SET LOCAL statement_timeout = '5s';

CREATE TABLE legacy_user_profiles (
    workspace_id    uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    slack_user_id   text NOT NULL CHECK (slack_user_id ~ '^[UW][A-Z0-9]{8,20}$'),
    display_name    text CHECK (display_name IS NULL OR char_length(display_name) BETWEEN 1 AND 256),
    deleted         boolean NOT NULL,
    is_bot          boolean NOT NULL,
    is_app_user     boolean NOT NULL,
    source_sha256   text NOT NULL CHECK (source_sha256 ~ '^[0-9a-f]{64}$'),
    imported_at     timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, slack_user_id)
);
-- 0001 gives slacklogger_app DML on every new public table by default privilege;
-- revoke it here as 0016 and 0017 do, so the application role gets no access
-- until the explicit column grant is reviewed.
REVOKE ALL ON legacy_user_profiles FROM PUBLIC, slacklogger_app;

ALTER TABLE slack_users ADD COLUMN avatar_retry_after timestamptz;
