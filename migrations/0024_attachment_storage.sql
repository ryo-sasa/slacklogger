-- 0024: encrypted attachment ledger, unavailable reason and delivery log
-- (draft: in the repository, NOT applied to the production database).
--
-- file_objects has one row per stored age ciphertext. A row is inserted held
-- (hold_reason set) and becomes deliverable only when the transaction that
-- publishes it on a files row clears the reason. Delivery joins
-- files.object_ref and slack_file_id to a row without a hold reason, so held
-- objects are never served. Rows are never deleted, and only hold_reason and
-- verified_at change. There is no foreign key: removing a parent row must not
-- remove the record of a stored object.

CREATE TABLE file_objects (
    workspace_id    uuid NOT NULL
                    CHECK (workspace_id <> '00000000-0000-0000-0000-000000000000'::uuid),
    object_ref      text NOT NULL
                    CHECK (object_ref ~ '^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$'
                           AND object_ref <> '00000000-0000-0000-0000-000000000000'),
    slack_file_id   text CHECK (length(slack_file_id) BETWEEN 1 AND 256),
    origin          text NOT NULL
                    CHECK (origin IN ('fetched', 'quarantine', 'superseded', 'manifest')),
    hold_reason     text
                    CHECK (hold_reason IN ('no_file_row', 'unresolved', 'not_ready',
                                           'quarantined', 'superseded', 'manifest')),
    content_bytes   bigint NOT NULL CHECK (content_bytes >= 0),
    content_sha256  bytea NOT NULL CHECK (octet_length(content_sha256) = 32),
    content_kind    text NOT NULL
                    CHECK (content_kind IN ('png', 'jpeg', 'gif', 'webp', 'pdf', 'text',
                                            'ooxml', 'zip', 'ole', 'other')),
    object_bytes    bigint NOT NULL,
    object_sha256   bytea NOT NULL CHECK (octet_length(object_sha256) = 32),
    crypto_format   text NOT NULL CHECK (crypto_format = 'age-v1'),
    key_version     text NOT NULL CHECK (key_version ~ '^[a-z0-9][a-z0-9._-]{0,63}$'),
    stored_at       timestamptz NOT NULL DEFAULT clock_timestamp(),
    verified_at     timestamptz,
    PRIMARY KEY (workspace_id, object_ref),
    CHECK (object_bytes > content_bytes),
    -- The fetch records have no Slack file ID. A quarantined body may have
    -- none when the fetcher did not record which file it belongs to.
    CHECK (CASE origin
               WHEN 'manifest' THEN slack_file_id IS NULL
               WHEN 'quarantine' THEN true
               ELSE slack_file_id IS NOT NULL
           END),
    -- Only a fetched current version can become deliverable.
    CHECK (CASE origin
               WHEN 'fetched' THEN hold_reason IS NULL
                    OR hold_reason IN ('no_file_row', 'unresolved', 'not_ready')
               WHEN 'quarantine' THEN hold_reason IS NOT DISTINCT FROM 'quarantined'
               WHEN 'superseded' THEN hold_reason IS NOT DISTINCT FROM 'superseded'
               ELSE hold_reason IS NOT DISTINCT FROM 'manifest'
           END)
);

CREATE INDEX file_objects_slack_file_idx ON file_objects (workspace_id, slack_file_id);

-- The plaintext digest must not be copied into planner statistics, which are
-- stored in an unencrypted catalog.
ALTER TABLE file_objects ALTER COLUMN content_sha256 SET STATISTICS 0;
ALTER TABLE files ALTER COLUMN checksum SET STATISTICS 0;

CREATE FUNCTION public.file_objects_guard() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF TG_OP = 'INSERT' THEN
        IF NEW.hold_reason IS NULL OR NEW.verified_at IS NOT NULL THEN
            RAISE EXCEPTION 'new file objects must be held and unverified'
                USING ERRCODE = '23514';
        END IF;
        RETURN NEW;
    END IF;
    IF TG_OP = 'UPDATE' THEN
        IF (NEW.workspace_id, NEW.object_ref, NEW.slack_file_id, NEW.origin,
            NEW.content_bytes, NEW.content_sha256, NEW.content_kind, NEW.object_bytes,
            NEW.object_sha256, NEW.crypto_format, NEW.key_version, NEW.stored_at)
           IS DISTINCT FROM
           (OLD.workspace_id, OLD.object_ref, OLD.slack_file_id, OLD.origin,
            OLD.content_bytes, OLD.content_sha256, OLD.content_kind, OLD.object_bytes,
            OLD.object_sha256, OLD.crypto_format, OLD.key_version, OLD.stored_at) THEN
            RAISE EXCEPTION 'file object facts are immutable' USING ERRCODE = '23514';
        END IF;
        RETURN NEW;
    END IF;
    RAISE EXCEPTION 'file object rows cannot be removed' USING ERRCODE = '23514';
END;
$$;

CREATE TRIGGER file_objects_row_guard
    BEFORE INSERT OR UPDATE OR DELETE ON file_objects
    FOR EACH ROW EXECUTE FUNCTION public.file_objects_guard();
CREATE TRIGGER file_objects_truncate_guard
    BEFORE TRUNCATE ON file_objects
    FOR EACH STATEMENT EXECUTE FUNCTION public.file_objects_guard();

-- Why a file has no stored content. Shown only while the row is 'failed'; the
-- collector may return the row to 'pending' without clearing this column.
ALTER TABLE files ADD COLUMN unavailable_reason text
    CHECK (unavailable_reason IN ('too_large', 'size_mismatch', 'html_page', 'not_found',
                                  'non_slack_host', 'no_url', 'empty_body', 'other'));

-- One row for every request for attachment content, written before any byte is
-- returned. A refused request records no file ID. Rows are kept for one year:
-- only older rows can be removed, and no row can be changed.
CREATE TABLE file_access_log (
    id            bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    occurred_at   timestamptz NOT NULL DEFAULT clock_timestamp(),
    workspace_id  uuid NOT NULL,
    principal_id  uuid NOT NULL,
    file_id       uuid,
    outcome       text NOT NULL CHECK (outcome IN ('served', 'unavailable', 'denied')),
    CHECK ((outcome = 'denied') = (file_id IS NULL))
);

CREATE INDEX file_access_log_time_idx ON file_access_log (occurred_at);

CREATE FUNCTION public.file_access_log_guard() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        IF OLD.occurred_at < clock_timestamp() - interval '1 year' THEN
            RETURN OLD;
        END IF;
    END IF;
    RAISE EXCEPTION 'delivery log rows are kept for one year' USING ERRCODE = '23514';
END;
$$;

CREATE TRIGGER file_access_log_row_guard
    BEFORE UPDATE OR DELETE ON file_access_log
    FOR EACH ROW EXECUTE FUNCTION public.file_access_log_guard();
CREATE TRIGGER file_access_log_truncate_guard
    BEFORE TRUNCATE ON file_access_log
    FOR EACH STATEMENT EXECUTE FUNCTION public.file_access_log_guard();

-- 0001 gives the application role DML on every new table and USAGE on every
-- new sequence. The ledger and the log are written only by roles the owner
-- grants explicitly. The application role only reads the ledger.
REVOKE ALL ON file_objects, file_access_log FROM PUBLIC, slacklogger_app;
REVOKE ALL ON SEQUENCE file_access_log_id_seq FROM PUBLIC, slacklogger_app;
GRANT SELECT ON file_objects TO slacklogger_app;
