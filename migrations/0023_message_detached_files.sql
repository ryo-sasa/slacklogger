-- 0023: attachments an edit removed from a message.
--
-- When a newer version of a message no longer lists a stored attachment, its
-- link moves here from message_files instead of being deleted. The Web and
-- search read only message_files, so the attachment is no longer shown, and
-- the archive keeps which message had it. A later version that lists the file
-- again moves the link back.

CREATE TABLE message_detached_files (
    message_id              uuid NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
    file_id                 uuid NOT NULL REFERENCES files(id) ON DELETE RESTRICT,
    detached_version_micros bigint NOT NULL,
    detached_at             timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (message_id, file_id)
);

CREATE INDEX message_detached_files_file_idx ON message_detached_files (file_id);

-- Only the collector's role reads and writes the table.
REVOKE ALL ON message_detached_files FROM PUBLIC, slacklogger_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON message_detached_files TO slacklogger_app;
