-- P2C exact semantic-search support.  0001 is frozen after first
-- application; this migration only adds read-path indexes.

CREATE INDEX IF NOT EXISTS embeddings_semantic_current_idx
    ON embeddings (model_name, model_revision, state, dimensions, message_id,
                   content_version);

CREATE INDEX IF NOT EXISTS embeddings_message_model_state_idx
    ON embeddings (message_id, model_name, model_revision, state, chunk_index);

CREATE INDEX IF NOT EXISTS messages_semantic_visibility_idx
    ON messages (workspace_id, channel_id, state, content_version, id);
