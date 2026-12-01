-- Stable logical identity of this migrated database; a fresh database gets
-- a new identity. A faithful restore retains it; host/deployment admission
-- remains a separate operator gate and is not proved by this identifier.
CREATE TABLE ingestion_ledger_database_identity (
 singleton boolean PRIMARY KEY DEFAULT true CHECK(singleton),
 identity_id uuid NOT NULL DEFAULT gen_random_uuid()
);
INSERT INTO ingestion_ledger_database_identity(singleton) VALUES(true);
REVOKE ALL ON ingestion_ledger_database_identity FROM slacklogger_app;
GRANT SELECT ON ingestion_ledger_database_identity TO slacklogger_app;

-- DB is the authoritative execution ledger. Local JSONL files are projections,
-- never a second transaction participant. Metadata only; no bodies or paths.
CREATE TABLE ingestion_ledger_batches (
    batch_id uuid PRIMARY KEY,
    manifest_sha256 text NOT NULL CHECK (manifest_sha256 ~ '^[0-9a-f]{64}$'),
    spec_sha256 text NOT NULL CHECK (spec_sha256 ~ '^[0-9a-f]{64}$'),
    spec jsonb NOT NULL,
    workspace_id uuid NOT NULL REFERENCES workspaces(id),
    channel_id uuid NOT NULL REFERENCES channels(id),
    unit_count bigint NOT NULL CHECK (unit_count BETWEEN 1 AND 1000000),
    created_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE ingestion_ledger_units (
    batch_id uuid NOT NULL REFERENCES ingestion_ledger_batches(batch_id),
    unit_id uuid NOT NULL,
    unit_index bigint NOT NULL CHECK (unit_index > 0),
    spec_sha256 text NOT NULL CHECK (spec_sha256 ~ '^[0-9a-f]{64}$'),
    spec jsonb NOT NULL,
    PRIMARY KEY (batch_id, unit_id),
    UNIQUE (batch_id, unit_index)
);
CREATE TABLE ingestion_ledger_observations (
 batch_id uuid NOT NULL, observation_id text NOT NULL CHECK(observation_id ~ '^[0-9a-f]{64}$'),
 unit_id uuid NOT NULL, identity_sha256 text NOT NULL CHECK(identity_sha256 ~ '^[0-9a-f]{64}$'),
 PRIMARY KEY(batch_id,observation_id),
 UNIQUE(batch_id,identity_sha256),
 FOREIGN KEY(batch_id,unit_id) REFERENCES ingestion_ledger_units(batch_id,unit_id)
);
REVOKE ALL ON ingestion_ledger_observations FROM slacklogger_app;
GRANT SELECT,INSERT ON ingestion_ledger_observations TO slacklogger_app;
CREATE TABLE ingestion_ledger_attempts (
    attempt_id uuid PRIMARY KEY,
    attempt_order bigint GENERATED ALWAYS AS IDENTITY UNIQUE,
    batch_id uuid NOT NULL,
    unit_id uuid NOT NULL,
    prepared_sha256 text NOT NULL CHECK (prepared_sha256 ~ '^[0-9a-f]{64}$'),
    started_at timestamptz NOT NULL DEFAULT now(),
    FOREIGN KEY (batch_id, unit_id) REFERENCES ingestion_ledger_units(batch_id, unit_id)
);
CREATE TABLE ingestion_ledger_receipts (
    attempt_id uuid PRIMARY KEY REFERENCES ingestion_ledger_attempts(attempt_id),
    report_id uuid NOT NULL REFERENCES import_page_reports(id),
    checkpoint_key text NOT NULL,
    receipt jsonb NOT NULL,
    recorded_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE ingestion_ledger_failures (
    attempt_id uuid PRIMARY KEY REFERENCES ingestion_ledger_attempts(attempt_id),
    reason text NOT NULL CHECK (reason IN ('preflight_rejected', 'store_rejected',
        'commit_outcome_unknown', 'interrupted_before_commit')),
    detail_code text CHECK(detail_code IN ('input_too_large','record_limit_exceeded','source_rejected','parser_rejected')),
    recorded_at timestamptz NOT NULL DEFAULT now()
);
CREATE TABLE ingestion_ledger_checkpoints (
    batch_id uuid PRIMARY KEY REFERENCES ingestion_ledger_batches(batch_id),
    scanned_through bigint NOT NULL DEFAULT 0 CHECK (scanned_through >= 0),
    db_receipted_through bigint NOT NULL DEFAULT 0 CHECK (db_receipted_through >= 0),
    updated_at timestamptz NOT NULL DEFAULT now(),
    CHECK (scanned_through >= db_receipted_through)
);
-- Metadata is an audit, not mutable per-row status. Never rewrite earlier
-- attempts, failures, identities or receipts. Checkpoint is only a projection.
REVOKE ALL ON ingestion_ledger_batches, ingestion_ledger_units,
 ingestion_ledger_attempts, ingestion_ledger_receipts, ingestion_ledger_failures,
 ingestion_ledger_checkpoints FROM slacklogger_app;
GRANT SELECT, INSERT ON ingestion_ledger_batches, ingestion_ledger_units,
 ingestion_ledger_attempts, ingestion_ledger_receipts, ingestion_ledger_failures
 TO slacklogger_app;
GRANT SELECT, INSERT, UPDATE ON ingestion_ledger_checkpoints TO slacklogger_app;

GRANT USAGE,SELECT ON SEQUENCE ingestion_ledger_attempts_attempt_order_seq TO slacklogger_app;
