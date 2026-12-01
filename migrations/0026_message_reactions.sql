-- 0026: reactions of a message.
--
-- One row per message holds the whole set as Slack lists it:
-- [{"name": emoji name, "count": number, "users": [Slack user IDs]}].
-- users can be shorter than count. A row with an empty array records that Slack
-- showed no reaction, so a later import of an older export does not add any.
-- Reactions are not part of a message version or its content hash.

CREATE TABLE message_reactions (
    message_id  uuid PRIMARY KEY REFERENCES messages(id) ON DELETE CASCADE,
    reactions   jsonb NOT NULL CHECK (jsonb_typeof(reactions) = 'array'),
    kinds       integer NOT NULL GENERATED ALWAYS AS (jsonb_array_length(reactions)) STORED,
    source      text NOT NULL CHECK (source IN ('slack', 'export')),
    observed_at timestamptz NOT NULL DEFAULT clock_timestamp()
);

-- The collector's role reads and writes the table. The Web role gets SELECT
-- from scripts/ops/owner-grants/reactions_web_grant.sql.
REVOKE ALL ON message_reactions FROM PUBLIC, slacklogger_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON message_reactions TO slacklogger_app;
