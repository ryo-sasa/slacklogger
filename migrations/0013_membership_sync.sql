-- Independent, content-free membership snapshots. Configuration is administrator
-- controlled; the runtime writer may update only claim/scheduling/result columns.
-- There are deliberately no browser grants or unprivileged SECURITY DEFINER
-- entry points. Owner-controlled invalidation functions are trigger-only.
CREATE TABLE membership_sync_state (
    workspace_id uuid NOT NULL,
    channel_id uuid NOT NULL,
    source_team_id text NOT NULL CHECK (source_team_id ~ '^T[A-Z0-9]{1,63}$'),
    source_channel_id text NOT NULL CHECK (source_channel_id ~ '^C[A-Z0-9]{1,63}$'),
    scope_json jsonb NOT NULL,
    scope_digest bytea NOT NULL CHECK (octet_length(scope_digest) = 32),
    revision uuid NOT NULL,
    enabled boolean NOT NULL DEFAULT true,
    freshness_seconds integer NOT NULL CHECK (freshness_seconds BETWEEN 60 AND 3600),
    interval_seconds integer NOT NULL CHECK (interval_seconds BETWEEN 1 AND 3600),
    fence bigint NOT NULL DEFAULT 0 CHECK (fence >= 0),
    run_id uuid,
    observed_at timestamptz,
    fresh_until timestamptz,
    lease_expires_at timestamptz,
    next_attempt_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    blocked boolean NOT NULL DEFAULT false,
    failure_count integer NOT NULL DEFAULT 0 CHECK (failure_count >= 0),
    last_failure_code text CHECK (last_failure_code IN
        ('configuration', 'scope_rejected', 'unavailable', 'incomplete',
         'rate_limited', 'stale_attempt', 'deferred', 'blocked', 'lease_expired')),
    last_failure_at timestamptz,
    last_completed_run_id uuid,
    last_completed_revision uuid,
    last_completed_scope_digest bytea,
    last_completed_fence bigint,
    last_completed_at timestamptz,
    last_completed_observed_at timestamptz,
    last_completed_fresh_until timestamptz,
    last_completed_pages integer,
    last_completed_active integer,
    last_completed_inactive integer,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    configured_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (workspace_id, channel_id),
    FOREIGN KEY (workspace_id, channel_id)
        REFERENCES channels(workspace_id, id) ON DELETE CASCADE,
    CHECK (interval_seconds < freshness_seconds),
    CHECK (jsonb_typeof(scope_json) = 'object'
        AND scope_json ?& ARRAY['workspace_id', 'channel_id', 'slack_team_id',
                               'slack_channel_id', 'viewers']
        AND scope_json->>'workspace_id' = workspace_id::text
        AND scope_json->>'channel_id' = channel_id::text
        AND scope_json->>'slack_team_id' = source_team_id
        AND scope_json->>'slack_channel_id' = source_channel_id
        AND jsonb_typeof(scope_json->'viewers') = 'array'
        AND jsonb_array_length(scope_json->'viewers') BETWEEN 1 AND 1024),
    CHECK ((run_id IS NULL AND observed_at IS NULL AND fresh_until IS NULL
                AND lease_expires_at IS NULL)
        OR (run_id IS NOT NULL AND observed_at IS NOT NULL AND fresh_until IS NOT NULL
                AND lease_expires_at IS NOT NULL AND enabled AND NOT blocked
                AND fence > 0
                AND fresh_until = observed_at + freshness_seconds * interval '1 second'
                AND lease_expires_at > observed_at
                AND lease_expires_at <= observed_at + interval '300 seconds'
                AND lease_expires_at <= fresh_until)),
    CHECK ((last_failure_code IS NULL) = (last_failure_at IS NULL)),
    CHECK ((last_completed_run_id IS NULL AND last_completed_revision IS NULL
                AND last_completed_scope_digest IS NULL AND last_completed_fence IS NULL
                AND last_completed_at IS NULL AND last_completed_observed_at IS NULL
                AND last_completed_fresh_until IS NULL AND last_completed_pages IS NULL
                AND last_completed_active IS NULL AND last_completed_inactive IS NULL)
        OR (last_completed_run_id IS NOT NULL AND last_completed_revision IS NOT NULL
                AND last_completed_scope_digest IS NOT NULL AND last_completed_fence IS NOT NULL
                AND last_completed_at IS NOT NULL AND last_completed_observed_at IS NOT NULL
                AND last_completed_fresh_until IS NOT NULL AND last_completed_pages IS NOT NULL
                AND last_completed_active IS NOT NULL AND last_completed_inactive IS NOT NULL
                AND octet_length(last_completed_scope_digest) = 32
                AND last_completed_fence > 0 AND last_completed_fence <= fence
                AND last_completed_at >= last_completed_observed_at
                AND last_completed_at < last_completed_fresh_until
                AND last_completed_pages BETWEEN 0 AND 1000
                AND last_completed_active >= 0 AND last_completed_inactive >= 0
                AND last_completed_active + last_completed_inactive BETWEEN 1 AND 1024))
);

-- Undo migration 0001's broad default privileges on newly created tables.
REVOKE ALL ON membership_sync_state FROM slacklogger_app, PUBLIC;

-- Identity/account/workspace DML already takes this lock in migration 0012.
-- Cover the remaining target-policy tables before PostgreSQL takes row locks,
-- so the reader-only binding checks can stay stable until publication. SELECT
-- FOR SHARE would require UPDATE privileges on these read-only tables.
-- Reuse the owner-controlled trigger function; do not grant EXECUTE on it.
CREATE TRIGGER membership_channels_lock BEFORE INSERT OR UPDATE OR DELETE ON public.channels
    FOR EACH STATEMENT EXECUTE FUNCTION public.browser_admission_lock();
CREATE TRIGGER membership_targets_lock BEFORE INSERT OR UPDATE OR DELETE ON public.collection_targets
    FOR EACH STATEMENT EXECUTE FUNCTION public.browser_admission_lock();

-- Target management is different from an acquisition failure: changing a
-- channel's identity/policy or a workspace's Slack identity immediately retires
-- old evidence, including a change that is subsequently changed back (ABA).
-- The BEFORE STATEMENT triggers above / in 0012 hold the common admission lock
-- before row locking. These BEFORE ROW triggers invalidate the OLD binding
-- before its keys can change. State is locked before membership rows, matching
-- the adapter. All updates and the original mutation commit or roll back together.
--
-- Deliberately do NOT predicate the increments on available bigint headroom:
-- fence/generation overflow must abort the entire management mutation, never
-- silently skip invalidation. Completed provenance and unrelated sources remain
-- unchanged. Disabling and clearing the entire active claim in one UPDATE keeps
-- the claim CHECK valid; advancing fence preserves completed_fence <= fence.
CREATE FUNCTION public.membership_channel_invalidate() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
DECLARE
    invalidated_at timestamptz := pg_catalog.clock_timestamp();
BEGIN
    IF ROW(NEW.id, NEW.workspace_id, NEW.slack_channel_id, NEW.kind, NEW.archived, NEW.collected)
        IS NOT DISTINCT FROM
        ROW(OLD.id, OLD.workspace_id, OLD.slack_channel_id, OLD.kind, OLD.archived, OLD.collected) THEN
        RETURN NEW;
    END IF;

    UPDATE public.membership_sync_state AS s
    SET enabled = false, fence = s.fence + 1,
        run_id = NULL, observed_at = NULL, fresh_until = NULL, lease_expires_at = NULL,
        configured_at = invalidated_at
    WHERE s.workspace_id = OLD.workspace_id AND s.channel_id = OLD.id;

    UPDATE public.memberships AS m
    SET state = 'inactive', checked_at = invalidated_at,
        fresh_until = LEAST(m.fresh_until, invalidated_at), generation = m.generation + 1
    WHERE m.workspace_id = OLD.workspace_id AND m.channel_id = OLD.id
        AND m.source = 'slack-membership-sync-v1';
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION public.membership_channel_invalidate() FROM PUBLIC, slacklogger_app;
CREATE TRIGGER membership_channel_invalidate
    BEFORE UPDATE OF id, workspace_id, slack_channel_id, kind, archived, collected ON public.channels
    FOR EACH ROW EXECUTE FUNCTION public.membership_channel_invalidate();

CREATE FUNCTION public.membership_workspace_invalidate() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
DECLARE
    invalidated_at timestamptz := pg_catalog.clock_timestamp();
BEGIN
    IF NEW.slack_team_id IS NOT DISTINCT FROM OLD.slack_team_id THEN
        RETURN NEW;
    END IF;

    UPDATE public.membership_sync_state AS s
    SET enabled = false, fence = s.fence + 1,
        run_id = NULL, observed_at = NULL, fresh_until = NULL, lease_expires_at = NULL,
        configured_at = invalidated_at
    WHERE s.workspace_id = OLD.id;

    UPDATE public.memberships AS m
    SET state = 'inactive', checked_at = invalidated_at,
        fresh_until = LEAST(m.fresh_until, invalidated_at), generation = m.generation + 1
    WHERE m.workspace_id = OLD.id AND m.source = 'slack-membership-sync-v1';
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION public.membership_workspace_invalidate() FROM PUBLIC, slacklogger_app;
CREATE TRIGGER membership_workspace_invalidate
    BEFORE UPDATE OF slack_team_id ON public.workspaces
    FOR EACH ROW EXECUTE FUNCTION public.membership_workspace_invalidate();

-- These functions get no browser/writer EXECUTE grant. Existing role admission
-- checks reject any reachable executable public SECURITY DEFINER routine; the
-- explicit revokes remove PostgreSQL's default PUBLIC function EXECUTE grant.
-- A target changed back to its original values remains disabled and expired:
-- only an explicit administrator configure followed by a new complete snapshot
-- can grant access again. Retrying/recording ordinary acquisition failures still
-- updates scheduling metadata only and never invokes these management triggers.

-- Provision a separate nonowner runtime role outside migrations. Exact minimum:
-- GRANT USAGE ON SCHEMA public TO <membership_writer>;
-- GRANT SELECT ON principals, workspaces, channels, collection_targets,
--     slack_users, slack_identity_links, memberships, membership_sync_state
--     TO <membership_writer>;
-- GRANT INSERT (workspace_id, channel_id, slack_user_id, state, checked_at,
--     fresh_until, generation, source) ON memberships TO <membership_writer>;
-- GRANT UPDATE (state, checked_at, fresh_until, generation)
--     ON memberships TO <membership_writer>;
-- GRANT UPDATE (fence, run_id, observed_at, fresh_until, lease_expires_at,
--     next_attempt_at, blocked, failure_count, last_failure_code, last_failure_at,
--     last_completed_run_id, last_completed_revision, last_completed_scope_digest,
--     last_completed_fence, last_completed_at, last_completed_observed_at,
--     last_completed_fresh_until, last_completed_pages, last_completed_active,
--     last_completed_inactive) ON membership_sync_state TO <membership_writer>;
-- No table-level write, DELETE, TRUNCATE, grant option, sequence write, identity,
-- collection-policy, browser-policy, session or configuration-column privileges.
-- Never make this role a member of slacklogger_app or grant its writes to web.
-- check_role is startup admission; later DBA ACL changes remain operational policy.
--
-- configure/disable use a distinct administrator connection (owner accepted).
-- A nonowner administrator needs the runtime reads, SELECT/INSERT/UPDATE on
-- membership_sync_state and UPDATE(state,checked_at,fresh_until,generation) on
-- memberships. The full state-table INSERT/UPDATE privileges are the explicit
-- provisioning capability. No identity or collection-configuration writes needed.
--
-- All adapter mutations use READ COMMITTED and the M2 browser advisory lock
-- (1836217138,120012) BEFORE state/membership row locks and binding reads. This
-- composes with migration 0012's BEFORE STATEMENT identity-management triggers.
-- External management must respect that lock order. TRUNCATE/maintenance DDL
-- require quiescence, as in migration 0012. Do not delete/recreate fence rows:
-- disabling preserves the fence and completed-snapshot history.
