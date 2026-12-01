-- Metadata-only conversion lineage. No original bytes, body, name, URL, path,
-- file/job capability or message FK. Report retention/cascade owns this audit.
-- Tables inherit the deployment's default access method; pg_tde execution and
-- application-role enforcement require a separate guarded PostgreSQL test.
CREATE TABLE import_conversion_reports (
    report_id uuid PRIMARY KEY REFERENCES import_page_reports(id) ON DELETE CASCADE,
    immutable_sha256 text NOT NULL CHECK (immutable_sha256 ~ '^[0-9a-f]{64}$'),
    original_source_sha256 text NOT NULL CHECK (original_source_sha256 ~ '^[0-9a-f]{64}$'),
    converter_revision text NOT NULL CHECK (length(converter_revision) BETWEEN 1 AND 128),
    standard_parser_revision text NOT NULL CHECK (length(standard_parser_revision) BETWEEN 1 AND 128),
    column_map_sha256 text CHECK (column_map_sha256 ~ '^[0-9a-f]{64}$'),
    normalized_source_sha256 text NOT NULL CHECK (normalized_source_sha256 ~ '^[0-9a-f]{64}$'),
    immutable_metadata jsonb NOT NULL CHECK (jsonb_typeof(immutable_metadata) = 'object'
        AND NOT immutable_metadata ? 'source_id')
);

CREATE TABLE import_conversion_rows (
    report_id uuid NOT NULL REFERENCES import_conversion_reports(report_id) ON DELETE CASCADE,
    record_index bigint NOT NULL CHECK (record_index >= 0),
    row_ordinal bigint NOT NULL CHECK (row_ordinal >= 0),
    event_id text NOT NULL CHECK (event_id LIKE 'legacy:%' AND length(event_id) <= 256),
    normalized_record_sha256 text CHECK (normalized_record_sha256 ~ '^[0-9a-f]{64}$'),
    hold_reason text CHECK (hold_reason IN ('missing_schema', 'missing_field_mapping',
        'missing_column', 'invalid_row_shape', 'missing_timestamp', 'numeric_timestamp',
        'invalid_timestamp', 'missing_identifier', 'invalid_identifier', 'invalid_cell_type',
        'invalid_file_metadata', 'invalid_record', 'standard_parser_hold')),
    hold_field text CHECK (hold_field IN ('message_ts', 'author_id', 'text', 'thread_ts',
        'edited_ts', 'attachments', 'file_id', 'file_name', 'file_mime_type', 'file_size')),
    column_index bigint CHECK (column_index BETWEEN 0 AND 1023),
    attachment_index bigint CHECK (attachment_index BETWEEN 0 AND 255),
    sheet_index bigint CHECK (sheet_index BETWEEN 0 AND 63),
    original_row bigint CHECK (original_row BETWEEN 1 AND 1048576),
    PRIMARY KEY (report_id, record_index),
    UNIQUE (report_id, row_ordinal),
    CHECK ((sheet_index IS NULL) = (original_row IS NULL)),
    CHECK (sheet_index IS NULL OR row_ordinal = sheet_index * 1048576 + original_row - 1),
    CHECK (hold_reason IS NOT NULL OR
        (hold_field IS NULL AND column_index IS NULL AND attachment_index IS NULL))
);

CREATE TABLE import_conversion_observations (
    report_id uuid NOT NULL REFERENCES import_conversion_reports(report_id) ON DELETE CASCADE,
    source_id uuid NOT NULL CHECK (source_id <> '00000000-0000-0000-0000-000000000000'),
    observed_at text NOT NULL CHECK (observed_at ~ '^(0|[1-9][0-9]*)\.[0-9]{6}$'),
    PRIMARY KEY (report_id, source_id, observed_at)
);

-- Runtime only inserts and compares lineage; it cannot replace first facts.
GRANT SELECT, INSERT ON import_conversion_reports, import_conversion_rows,
    import_conversion_observations TO slacklogger_app;
