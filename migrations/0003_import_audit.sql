-- Durable, metadata-only audit for offline source pages.  The typed events
-- continue to use event_inbox/messages; this table records provenance and
-- coverage without copying source bytes or message bodies.

CREATE TABLE IF NOT EXISTS import_page_reports (
    id                  uuid PRIMARY KEY,
    workspace_id        uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    channel_id          uuid NOT NULL REFERENCES channels(id) ON DELETE CASCADE,
    checkpoint_key      text NOT NULL,
    source_kind         text NOT NULL
                        CHECK (source_kind IN ('event', 'history', 'import')),
    source_file_sha256  text NOT NULL
                        CHECK (source_file_sha256 ~ '^[0-9a-f]{64}$'),
    parser_revision     text NOT NULL,
    source_name         text NOT NULL,
    observed_at         text NOT NULL,
    next_cursor         text,
    first_source_ts     text,
    last_source_ts      text,
    records_seen        bigint NOT NULL CHECK (records_seen >= 0),
    events_emitted      bigint NOT NULL CHECK (events_emitted >= 0),
    records_held        bigint NOT NULL CHECK (records_held >= 0),
    event_ids           jsonb NOT NULL DEFAULT '[]'::jsonb,
    held_by_reason      jsonb NOT NULL DEFAULT '{}'::jsonb,
    complete            boolean NOT NULL,
    partial             boolean NOT NULL,
    created_at          timestamptz NOT NULL DEFAULT now(),
    UNIQUE (workspace_id, channel_id, source_kind, source_file_sha256, parser_revision),
    FOREIGN KEY (workspace_id, channel_id)
        REFERENCES channels(workspace_id, id) ON DELETE CASCADE,
    CHECK (first_source_ts IS NULL OR first_source_ts ~ '^(0|[1-9][0-9]*)\.[0-9]{6}$'),
    CHECK (last_source_ts IS NULL OR last_source_ts ~ '^(0|[1-9][0-9]*)\.[0-9]{6}$')
);

CREATE INDEX IF NOT EXISTS import_page_reports_scope_idx
    ON import_page_reports (workspace_id, channel_id, created_at DESC, id DESC);
CREATE INDEX IF NOT EXISTS import_page_reports_hash_idx
    ON import_page_reports (source_file_sha256, parser_revision);

CREATE TABLE IF NOT EXISTS import_held_records (
    report_id       uuid NOT NULL REFERENCES import_page_reports(id) ON DELETE CASCADE,
    record_index    bigint NOT NULL CHECK (record_index >= 0),
    event_id        text,
    reason          text NOT NULL CHECK (reason IN (
        'unknown_subtype', 'missing_identifier', 'invalid_timestamp',
        'disallowed_channel', 'invalid_file_metadata', 'invalid_record',
        'unsupported_shape'
    )),
    PRIMARY KEY (report_id, record_index)
);

GRANT SELECT, INSERT, UPDATE, DELETE ON import_page_reports, import_held_records
    TO slacklogger_app;
