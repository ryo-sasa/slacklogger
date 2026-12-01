-- Durable, content-free state for incremental Slack collection.
-- The serialized state contains only the target IDs, polling configuration,
-- immutable pending time window, completion facts, and watermark. It never
-- stores message bodies, source payloads, tokens, URLs, or body hashes.
-- CREATE TABLE follows the instance default access method; on the TDE profile
-- that is configured as tde_heap, like the earlier application tables.

CREATE TABLE IF NOT EXISTS collector_channel_state (
    workspace_id       uuid NOT NULL,
    channel_id         uuid NOT NULL,
    source_team_id     text NOT NULL CHECK (length(source_team_id) > 0 AND length(source_team_id) <= 256),
    source_channel_id  text NOT NULL CHECK (length(source_channel_id) > 0 AND length(source_channel_id) <= 256),
    fence_epoch        bigint NOT NULL DEFAULT 0 CHECK (fence_epoch >= 0),
    state_version      smallint,
    state_json         jsonb,
    created_at         timestamptz NOT NULL DEFAULT now(),
    updated_at         timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, channel_id),
    FOREIGN KEY (workspace_id, channel_id)
        REFERENCES channels(workspace_id, id) ON DELETE CASCADE,
    CHECK ((state_version IS NULL) = (state_json IS NULL)),
    CHECK (state_version IS NULL OR state_version > 0),
    CHECK (state_json IS NULL OR jsonb_typeof(state_json) = 'object')
);

GRANT SELECT, INSERT, UPDATE ON collector_channel_state TO slacklogger_app;
REVOKE DELETE, TRUNCATE ON collector_channel_state FROM slacklogger_app;
