-- Convenience cache in the existing slack_users relation (including its TDE
-- storage). No new relation, key, external file, or application grant is needed.
-- Provision the independent refresher with UPDATE on these three columns only.
SET LOCAL lock_timeout = '2s';
SET LOCAL statement_timeout = '5s';
ALTER TABLE public.slack_users
    ADD COLUMN avatar_content_type text,
    ADD COLUMN avatar_bytes bytea,
    ADD COLUMN avatar_fetched_at timestamptz,
    ADD CONSTRAINT slack_users_avatar_cache_consistent CHECK (
        (avatar_content_type IS NULL AND avatar_bytes IS NULL AND avatar_fetched_at IS NULL)
        OR
        (avatar_content_type IS NOT NULL AND avatar_bytes IS NOT NULL
            AND avatar_fetched_at IS NOT NULL
            AND avatar_content_type IN ('image/png', 'image/jpeg', 'image/gif', 'image/webp')
            AND octet_length(avatar_bytes) BETWEEN 1 AND 262144)
    );
