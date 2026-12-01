-- Scope-aware Slack import coverage.
-- Content reports remain deduplicated by source bytes/parser revision in
-- import_page_reports; these tables preserve each bounded run's association,
-- transport limitations, durable ingest outcome, and thread retry history.

CREATE TABLE IF NOT EXISTS import_scopes (
    id                      uuid PRIMARY KEY,
    workspace_id            uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    channel_id              uuid NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    scope_key               text NOT NULL CHECK (length(scope_key) > 0 AND length(scope_key) <= 256),
    team_id                 text NOT NULL CHECK (length(team_id) > 0 AND length(team_id) <= 256),
    source_channel_id       text NOT NULL CHECK (length(source_channel_id) > 0 AND length(source_channel_id) <= 256),
    request_kind            text NOT NULL CHECK (length(request_kind) > 0 AND length(request_kind) <= 64),
    oldest_ts               text,
    oldest_ts_micros        bigint,
    latest_ts               text,
    latest_ts_micros        bigint,
    root_ts                 text,
    root_ts_micros          bigint,
    enumeration_complete    boolean NOT NULL DEFAULT false,
    source_limited          boolean NOT NULL DEFAULT false,
    parser_partial          boolean NOT NULL DEFAULT false,
    uncertain_count         bigint NOT NULL DEFAULT 0 CHECK (uncertain_count >= 0),
    unavailable_threads     bigint NOT NULL DEFAULT 0 CHECK (unavailable_threads >= 0),
    coverage_state           text NOT NULL DEFAULT 'active'
                            CHECK (coverage_state IN ('active', 'complete', 'partial', 'unknown')),
    updated_at              timestamptz NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, channel_id, scope_key),
    FOREIGN KEY (workspace_id, channel_id)
        REFERENCES channels(workspace_id, id) ON DELETE CASCADE,
    CHECK (oldest_ts IS NULL OR oldest_ts ~ '^(0|[1-9][0-9]*)\.[0-9]{6}$'),
    CHECK (latest_ts IS NULL OR latest_ts ~ '^(0|[1-9][0-9]*)\.[0-9]{6}$'),
    CHECK (root_ts IS NULL OR root_ts ~ '^(0|[1-9][0-9]*)\.[0-9]{6}$'),
    CHECK ((oldest_ts IS NULL) = (oldest_ts_micros IS NULL)),
    CHECK ((latest_ts IS NULL) = (latest_ts_micros IS NULL)),
    CHECK ((root_ts IS NULL) = (root_ts_micros IS NULL)),
    CHECK (oldest_ts_micros IS NULL OR latest_ts_micros IS NULL OR oldest_ts_micros <= latest_ts_micros)
);

CREATE INDEX IF NOT EXISTS import_scopes_window_idx
    ON import_scopes (workspace_id, channel_id, request_kind, oldest_ts_micros, latest_ts_micros, root_ts_micros);

CREATE TABLE IF NOT EXISTS import_scope_links (
    parent_scope_id         uuid NOT NULL REFERENCES import_scopes(id) ON DELETE CASCADE,
    child_scope_id          uuid NOT NULL REFERENCES import_scopes(id) ON DELETE CASCADE,
    relation_kind           text NOT NULL DEFAULT 'parent'
                            CHECK (relation_kind IN ('parent')),
    created_at              timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (parent_scope_id, child_scope_id),
    CHECK (parent_scope_id <> child_scope_id)
);

CREATE INDEX IF NOT EXISTS import_scope_links_child_idx
    ON import_scope_links (child_scope_id, parent_scope_id);

CREATE TABLE IF NOT EXISTS import_scope_pages (
    scope_id                uuid NOT NULL REFERENCES import_scopes(id) ON DELETE CASCADE,
    report_id               uuid NOT NULL REFERENCES import_page_reports(id) ON DELETE CASCADE,
    source_cursor           text NOT NULL CHECK (length(source_cursor) <= 4096),
    next_cursor             text,
    enumeration_complete    boolean NOT NULL,
    source_limited          boolean NOT NULL,
    parser_partial          boolean NOT NULL,
    applied                 bigint NOT NULL DEFAULT 0 CHECK (applied >= 0),
    duplicate               bigint NOT NULL DEFAULT 0 CHECK (duplicate >= 0),
    stale                   bigint NOT NULL DEFAULT 0 CHECK (stale >= 0),
    tombstoned              bigint NOT NULL DEFAULT 0 CHECK (tombstoned >= 0),
    uncertain               bigint NOT NULL DEFAULT 0 CHECK (uncertain >= 0),
    committed_at            timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (scope_id, report_id, source_cursor),
    CHECK (next_cursor IS NULL OR (length(next_cursor) > 0 AND length(next_cursor) <= 4096))
);

CREATE INDEX IF NOT EXISTS import_scope_pages_scope_idx
    ON import_scope_pages (scope_id, committed_at DESC);

CREATE TABLE IF NOT EXISTS import_thread_roots (
    scope_id                uuid NOT NULL REFERENCES import_scopes(id) ON DELETE CASCADE,
    root_ts                 text NOT NULL CHECK (root_ts ~ '^(0|[1-9][0-9]*)\.[0-9]{6}$'),
    root_ts_micros          bigint NOT NULL,
    observed_at             timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (scope_id, root_ts)
);

CREATE INDEX IF NOT EXISTS import_thread_roots_scope_order_idx
    ON import_thread_roots (scope_id, root_ts_micros ASC, root_ts ASC);

CREATE TABLE IF NOT EXISTS import_scope_failures (
    id                      uuid PRIMARY KEY,
    scope_id                uuid NOT NULL REFERENCES import_scopes(id) ON DELETE CASCADE,
    root_ts                 text NOT NULL CHECK (root_ts ~ '^(0|[1-9][0-9]*)\.[0-9]{6}$'),
    error_code              text NOT NULL CHECK (length(error_code) > 0 AND length(error_code) <= 128),
    failed_at               timestamptz NOT NULL DEFAULT now(),
    resolved_at             timestamptz
);

CREATE INDEX IF NOT EXISTS import_scope_failures_open_idx
    ON import_scope_failures (scope_id, root_ts, resolved_at, failed_at DESC);

GRANT SELECT, INSERT, UPDATE, DELETE
    ON import_scopes, import_scope_links, import_scope_pages, import_thread_roots, import_scope_failures
    TO slacklogger_app;
