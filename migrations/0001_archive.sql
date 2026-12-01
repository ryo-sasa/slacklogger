-- SlackLogger D0 archive schema.
-- This migration is intentionally run by a migration owner.  The application
-- role receives table privileges below, but never owns the tables.

CREATE EXTENSION IF NOT EXISTS vector;

CREATE TABLE IF NOT EXISTS principals (
    id              uuid PRIMARY KEY,
    display_name    text NOT NULL,
    status          text NOT NULL DEFAULT 'enabled'
                    CHECK (status IN ('enabled', 'disabled')),
    authz_epoch     bigint NOT NULL DEFAULT 0 CHECK (authz_epoch >= 0),
    created_at      timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS identity_links (
    id              uuid PRIMARY KEY,
    principal_id    uuid NOT NULL REFERENCES principals(id) ON DELETE CASCADE,
    issuer          text NOT NULL,
    subject         text NOT NULL,
    verified_at     timestamptz NOT NULL,
    UNIQUE (issuer, subject)
);

CREATE TABLE IF NOT EXISTS sessions (
    id              uuid PRIMARY KEY,
    principal_id    uuid NOT NULL REFERENCES principals(id) ON DELETE CASCADE,
    token_digest    bytea NOT NULL UNIQUE,
    expires_at      timestamptz NOT NULL,
    revoked_at      timestamptz,
    created_at      timestamptz NOT NULL DEFAULT now()
);

CREATE INDEX IF NOT EXISTS sessions_principal_idx ON sessions (principal_id);
CREATE INDEX IF NOT EXISTS sessions_live_idx
    ON sessions (token_digest, expires_at)
    WHERE revoked_at IS NULL;

CREATE TABLE IF NOT EXISTS workspaces (
    id                  uuid PRIMARY KEY,
    slack_team_id       text NOT NULL UNIQUE,
    display_name        text NOT NULL DEFAULT '',
    state               text NOT NULL DEFAULT 'enabled'
                        CHECK (state IN ('enabled', 'disabled')),
    policy_generation   bigint NOT NULL DEFAULT 0 CHECK (policy_generation >= 0),
    created_at          timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE IF NOT EXISTS slack_users (
    workspace_id    uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    slack_user_id   text NOT NULL,
    display_name    text,
    deleted         boolean NOT NULL DEFAULT false,
    bot_id          text,
    updated_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, slack_user_id)
);

CREATE TABLE IF NOT EXISTS slack_identity_links (
    id              uuid PRIMARY KEY,
    principal_id    uuid NOT NULL REFERENCES principals(id) ON DELETE CASCADE,
    workspace_id    uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    slack_user_id   text NOT NULL,
    verified_at     timestamptz NOT NULL,
    UNIQUE (workspace_id, slack_user_id),
    UNIQUE (principal_id, workspace_id, slack_user_id),
    FOREIGN KEY (workspace_id, slack_user_id)
        REFERENCES slack_users(workspace_id, slack_user_id)
        ON DELETE RESTRICT
);

CREATE TABLE IF NOT EXISTS channels (
    id                  uuid PRIMARY KEY,
    workspace_id        uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    slack_channel_id    text NOT NULL,
    name                text NOT NULL,
    kind                text NOT NULL DEFAULT 'unknown',
    archived            boolean NOT NULL DEFAULT false,
    collected           boolean NOT NULL DEFAULT true,
    created_at          timestamptz NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, slack_channel_id),
    UNIQUE (workspace_id, id)
);

CREATE INDEX IF NOT EXISTS channels_workspace_name_idx
    ON channels (workspace_id, name, id);

CREATE TABLE IF NOT EXISTS collection_targets (
    workspace_id    uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    channel_id      uuid NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    approved_scope  text NOT NULL DEFAULT 'messages',
    enabled         boolean NOT NULL DEFAULT false,
    checked_at      timestamptz,
    PRIMARY KEY (workspace_id, channel_id),
    FOREIGN KEY (workspace_id, channel_id)
        REFERENCES channels(workspace_id, id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS memberships (
    workspace_id    uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    channel_id      uuid NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    slack_user_id   text NOT NULL,
    state           text NOT NULL DEFAULT 'unknown'
                    CHECK (state IN ('active', 'inactive', 'unknown')),
    checked_at      timestamptz NOT NULL,
    fresh_until     timestamptz NOT NULL,
    generation      bigint NOT NULL DEFAULT 0 CHECK (generation >= 0),
    source          text NOT NULL DEFAULT 'slack',
    PRIMARY KEY (workspace_id, channel_id, slack_user_id),
    FOREIGN KEY (workspace_id, channel_id)
        REFERENCES channels(workspace_id, id) ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, slack_user_id)
        REFERENCES slack_users(workspace_id, slack_user_id)
        ON DELETE RESTRICT
);

CREATE INDEX IF NOT EXISTS memberships_authz_idx
    ON memberships (workspace_id, channel_id, slack_user_id, state, fresh_until);

CREATE TABLE IF NOT EXISTS channel_grants (
    principal_id    uuid NOT NULL REFERENCES principals(id) ON DELETE CASCADE,
    channel_id      uuid NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    policy_version  bigint NOT NULL DEFAULT 0,
    expires_at      timestamptz,
    PRIMARY KEY (principal_id, channel_id),
    FOREIGN KEY (channel_id) REFERENCES channels(id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS messages (
    id                      uuid PRIMARY KEY,
    workspace_id            uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    channel_id              uuid NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    source_team_id          text NOT NULL,
    source_channel_id       text NOT NULL,
    source_ts               text NOT NULL
                            CHECK (source_ts ~ '^(0|[1-9][0-9]*)\.[0-9]{6}$'),
    source_ts_micros        bigint NOT NULL,
    thread_root_ts          text,
    author_slack_user_id    text NOT NULL,
    body_text               text,
    body_format             text NOT NULL DEFAULT 'slack_mrkdwn',
    subtype                 text,
    state                   text NOT NULL DEFAULT 'visible'
                            CHECK (state IN ('visible', 'deleted', 'uncertain')),
    content_version         text NOT NULL,
    source_version_micros   bigint NOT NULL,
    content_hash            bytea NOT NULL,
    created_at              timestamptz NOT NULL,
    observed_at             timestamptz NOT NULL DEFAULT now(),
    updated_at              timestamptz NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, channel_id, source_ts),
    FOREIGN KEY (workspace_id, channel_id)
        REFERENCES channels(workspace_id, id) ON DELETE CASCADE,
    FOREIGN KEY (workspace_id, source_channel_id)
        REFERENCES channels(workspace_id, slack_channel_id)
        ON DELETE RESTRICT
);

CREATE INDEX IF NOT EXISTS messages_timeline_idx
    ON messages (workspace_id, channel_id, thread_root_ts, created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS messages_source_idx
    ON messages (workspace_id, channel_id, source_ts_micros);
CREATE TABLE IF NOT EXISTS message_revisions (
    id                  uuid PRIMARY KEY,
    message_id          uuid NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    content_version     text NOT NULL,
    source_version_micros bigint NOT NULL,
    body_text           text,
    content_hash        bytea NOT NULL,
    observed_at         timestamptz NOT NULL DEFAULT now(),
    expires_at           timestamptz,
    UNIQUE (message_id, content_version, content_hash)
);

CREATE TABLE IF NOT EXISTS deletion_tombstones (
    workspace_id        uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    channel_id          uuid NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    source_ts           text NOT NULL,
    deleted_version     text NOT NULL,
    deleted_version_micros bigint NOT NULL,
    policy_version      bigint NOT NULL DEFAULT 0,
    applied_at          timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, channel_id, source_ts),
    FOREIGN KEY (workspace_id, channel_id)
        REFERENCES channels(workspace_id, id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS event_inbox (
    id              uuid PRIMARY KEY,
    workspace_id    uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    event_id        text NOT NULL,
    source_kind     text NOT NULL,
    source_channel_id text NOT NULL,
    source_ts       text NOT NULL,
    payload         jsonb NOT NULL,
    state           text NOT NULL DEFAULT 'received'
                    CHECK (state IN ('received', 'processed', 'duplicate', 'rejected', 'uncertain')),
    outcome         text,
    attempts        integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    received_at     timestamptz NOT NULL DEFAULT now(),
    processed_at    timestamptz,
    expires_at      timestamptz,
    UNIQUE (workspace_id, event_id)
);

CREATE INDEX IF NOT EXISTS event_inbox_pending_idx
    ON event_inbox (state, received_at);

CREATE TABLE IF NOT EXISTS ingest_checkpoints (
    workspace_id        uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    channel_id          uuid NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    checkpoint_key      text NOT NULL,
    next_cursor         text,
    committed_boundary  text,
    state               text NOT NULL DEFAULT 'active',
    updated_at          timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (workspace_id, channel_id, checkpoint_key),
    FOREIGN KEY (workspace_id, channel_id)
        REFERENCES channels(workspace_id, id) ON DELETE CASCADE
);

CREATE TABLE IF NOT EXISTS files (
    id                  uuid PRIMARY KEY,
    workspace_id        uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    slack_file_id       text NOT NULL,
    name                text NOT NULL,
    mime_type           text,
    size_bytes          bigint,
    object_ref          text,
    checksum            bytea,
    crypto_format       text,
    key_version         text,
    state               text NOT NULL DEFAULT 'pending'
                        CHECK (state IN ('pending', 'downloading', 'ready', 'retry_wait', 'failed', 'purged')),
    created_at          timestamptz NOT NULL DEFAULT now(),
    updated_at          timestamptz NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, slack_file_id)
);

CREATE TABLE IF NOT EXISTS message_files (
    message_id      uuid NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    file_id         uuid NOT NULL REFERENCES files(id) ON DELETE RESTRICT,
    PRIMARY KEY (message_id, file_id)
);

CREATE TABLE IF NOT EXISTS jobs (
    id                  uuid PRIMARY KEY,
    job_type            text NOT NULL,
    unique_key          text NOT NULL UNIQUE,
    workspace_id        uuid REFERENCES workspaces(id) ON DELETE CASCADE,
    channel_id          uuid REFERENCES channels(id) ON DELETE CASCADE,
    message_id          uuid REFERENCES messages(id) ON DELETE CASCADE,
    payload             jsonb NOT NULL DEFAULT '{}'::jsonb,
    state               text NOT NULL DEFAULT 'queued'
                        CHECK (state IN ('queued', 'running', 'retry_wait', 'blocked', 'succeeded', 'failed', 'cancelled')),
    priority            integer NOT NULL DEFAULT 100,
    attempts            integer NOT NULL DEFAULT 0 CHECK (attempts >= 0),
    next_run_at         timestamptz NOT NULL DEFAULT now(),
    lease_token         uuid,
    lease_expires_at    timestamptz,
    worker_id           text,
    error_code          text,
    created_at          timestamptz NOT NULL DEFAULT now(),
    updated_at          timestamptz NOT NULL DEFAULT now(),
    completed_at        timestamptz,
    FOREIGN KEY (workspace_id, channel_id)
        REFERENCES channels(workspace_id, id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS jobs_claim_idx
    ON jobs (state, next_run_at, priority, created_at);
CREATE INDEX IF NOT EXISTS jobs_workspace_idx
    ON jobs (workspace_id, channel_id, state);

CREATE TABLE IF NOT EXISTS embedding_models (
    name            text NOT NULL,
    revision        text NOT NULL,
    dimensions      integer NOT NULL CHECK (dimensions > 0 AND dimensions <= 16000),
    tokenizer       text,
    digest          bytea,
    license         text,
    runtime         text,
    is_fake         boolean NOT NULL DEFAULT false,
    state           text NOT NULL DEFAULT 'registered'
                    CHECK (state IN ('registered', 'ready', 'disabled')),
    created_at      timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (name, revision)
);

CREATE TABLE IF NOT EXISTS embeddings (
    id                  uuid PRIMARY KEY,
    message_id          uuid NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    chunk_index         integer NOT NULL DEFAULT 0 CHECK (chunk_index >= 0),
    model_name          text NOT NULL,
    model_revision      text NOT NULL,
    dimensions          integer NOT NULL CHECK (dimensions > 0 AND dimensions <= 16000),
    source_hash         bytea NOT NULL,
    content_version     text NOT NULL,
    vector              vector NOT NULL,
    state               text NOT NULL DEFAULT 'ready'
                        CHECK (state IN ('ready', 'stale', 'deleted')),
    created_at          timestamptz NOT NULL DEFAULT now(),
    updated_at          timestamptz NOT NULL DEFAULT now(),
    UNIQUE (message_id, chunk_index, model_name, model_revision)
);

CREATE INDEX IF NOT EXISTS embeddings_lookup_idx
    ON embeddings (model_name, model_revision, state, message_id);

-- The role is a conventional D0 application role.  Deployments may use a
-- differently named role, in which case the owner should repeat these grants.
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'slacklogger_app') THEN
        CREATE ROLE slacklogger_app NOLOGIN;
    END IF;
END $$;

GRANT USAGE ON SCHEMA public TO slacklogger_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO slacklogger_app;
GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO slacklogger_app;
ALTER DEFAULT PRIVILEGES IN SCHEMA public
    GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO slacklogger_app;
ALTER DEFAULT PRIVILEGES IN SCHEMA public
    GRANT USAGE, SELECT ON SEQUENCES TO slacklogger_app;
