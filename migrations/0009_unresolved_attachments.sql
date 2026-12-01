-- Current unresolved references are deliberately not files: no URL, object,
-- download state or file/job foreign key. Provenance is internal only.
CREATE TABLE message_unresolved_files (
    id uuid PRIMARY KEY,
    message_id uuid NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    slack_file_id text NOT NULL CHECK (length(slack_file_id) BETWEEN 1 AND 256),
    name text,
    mime_type text,
    size_bytes bigint CHECK (size_bytes >= 0),
    reason text NOT NULL CHECK (reason IN ('metadata_missing', 'tombstoned', 'deleted', 'access_limited', 'hidden_by_limit')),
    source_file_sha256 text NOT NULL CHECK (source_file_sha256 ~ '^[0-9a-f]{64}$'),
    record_index bigint NOT NULL CHECK (record_index >= 0),
    attachment_index bigint NOT NULL CHECK (attachment_index BETWEEN 0 AND 255),
    parser_revision text NOT NULL CHECK (length(parser_revision) BETWEEN 1 AND 128),
    UNIQUE (message_id, slack_file_id),
    UNIQUE (message_id, attachment_index)
);

ALTER TABLE import_page_reports
    ADD COLUMN records_with_unresolved_attachments bigint NOT NULL DEFAULT 0
        CHECK (records_with_unresolved_attachments >= 0 AND records_with_unresolved_attachments <= events_emitted),
    ADD COLUMN attachments_unresolved bigint NOT NULL DEFAULT 0
        CHECK (attachments_unresolved >= records_with_unresolved_attachments),
    ADD CONSTRAINT unresolved_coverage_partial CHECK
        (attachments_unresolved = 0 OR (partial AND NOT complete)),
    ADD CONSTRAINT unresolved_coverage_counts CHECK
        ((records_with_unresolved_attachments = 0) = (attachments_unresolved = 0));

-- Durable metadata-only observations survive current-reference replacement and
-- message purge. Names, file IDs, bodies and URLs are intentionally excluded.
CREATE TABLE import_unresolved_attachments (
    report_id uuid NOT NULL REFERENCES import_page_reports(id) ON DELETE CASCADE,
    record_index bigint NOT NULL CHECK (record_index >= 0),
    event_id text NOT NULL,
    attachment_index bigint NOT NULL CHECK (attachment_index BETWEEN 0 AND 255),
    reason text NOT NULL CHECK (reason IN ('metadata_missing', 'tombstoned', 'deleted', 'access_limited', 'hidden_by_limit')),
    PRIMARY KEY (report_id, record_index, attachment_index)
);

GRANT SELECT, INSERT, UPDATE, DELETE ON message_unresolved_files,
    import_unresolved_attachments TO slacklogger_app;
