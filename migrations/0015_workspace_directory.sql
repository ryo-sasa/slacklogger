-- Explicitly opted-in workspace directory, independent of archive ingestion.
-- A users.list observation pre-registers the exact (team,user) tuple. It is NOT
-- browser ownership proof: only signed OIDC for that same tuple can issue a
-- session. Existing identity links and their verified_at are never rewritten.
CREATE TABLE workspace_directory_state (
    workspace_id uuid PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
    channel_id uuid NOT NULL,
    source_team_id text NOT NULL CHECK (source_team_id ~ '^T[A-Z0-9]{1,63}$'),
    source_channel_id text NOT NULL CHECK (source_channel_id ~ '^C[A-Z0-9]{1,63}$'),
    enabled boolean NOT NULL DEFAULT true,
    active boolean NOT NULL DEFAULT false,
    observed_at timestamptz NOT NULL,
    fresh_until timestamptz NOT NULL,
    freshness_seconds integer NOT NULL CHECK (freshness_seconds BETWEEN 60 AND 3600),
    interval_seconds integer NOT NULL CHECK (interval_seconds BETWEEN 1 AND 3600),
    membership_auto_disabled_revision uuid,
    FOREIGN KEY (workspace_id, channel_id) REFERENCES channels(workspace_id,id),
    CHECK (interval_seconds < freshness_seconds),
    CHECK (fresh_until = observed_at + freshness_seconds * interval '1 second')
);

CREATE TABLE workspace_directory_accounts (
    workspace_id uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    slack_user_id text NOT NULL CHECK (slack_user_id ~ '^[UW][A-Z0-9]{1,63}$'),
    source_team_id text NOT NULL CHECK (source_team_id ~ '^T[A-Z0-9]{1,63}$'),
    -- Deliberately no cascading FK to links/principals. A removed registration
    -- remains a tombstone; deleting a policy or link cannot auto-register again.
    identity_link_id uuid,
    principal_id uuid,
    eligible boolean NOT NULL,
    observed_at timestamptz NOT NULL,
    fresh_until timestamptz NOT NULL,
    PRIMARY KEY (workspace_id,slack_user_id),
    CHECK ((identity_link_id IS NULL) = (principal_id IS NULL)),
    CHECK (NOT eligible OR identity_link_id IS NOT NULL),
    CHECK (fresh_until > observed_at)
);
CREATE INDEX workspace_directory_accounts_link_idx
    ON workspace_directory_accounts(identity_link_id);

-- Retry state is independent of successful evidence, including the first
-- request. Restarting a worker must not discard a provider's Retry-After.
CREATE TABLE workspace_directory_schedule (
    workspace_id uuid PRIMARY KEY REFERENCES workspaces(id) ON DELETE CASCADE,
    channel_id uuid NOT NULL,
    source_team_id text NOT NULL CHECK (source_team_id ~ '^T[A-Z0-9]{1,63}$'),
    source_channel_id text NOT NULL CHECK (source_channel_id ~ '^C[A-Z0-9]{1,63}$'),
    next_attempt_at timestamptz NOT NULL,
    blocked boolean NOT NULL DEFAULT false,
    FOREIGN KEY (workspace_id,channel_id) REFERENCES channels(workspace_id,id)
);

REVOKE ALL ON workspace_directory_state,workspace_directory_accounts,workspace_directory_schedule
    FROM PUBLIC,slacklogger_app;

-- Invoker-only integrity/lock guards, no new SECURITY DEFINER entry points.
CREATE FUNCTION workspace_directory_lock() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'directory_requires_read_committed';
    END IF;
    PERFORM pg_advisory_xact_lock(1836217138,120012);
    RETURN NULL;
END;
$$;
REVOKE ALL ON FUNCTION workspace_directory_lock() FROM PUBLIC,slacklogger_app;
CREATE TRIGGER workspace_directory_state_lock
    BEFORE INSERT OR UPDATE OR DELETE ON workspace_directory_state
    FOR EACH STATEMENT EXECUTE FUNCTION workspace_directory_lock();
CREATE TRIGGER workspace_directory_accounts_lock
    BEFORE INSERT OR UPDATE OR DELETE ON workspace_directory_accounts
    FOR EACH STATEMENT EXECUTE FUNCTION workspace_directory_lock();
CREATE TRIGGER workspace_directory_schedule_lock
    BEFORE INSERT OR UPDATE OR DELETE ON workspace_directory_schedule
    FOR EACH STATEMENT EXECUTE FUNCTION workspace_directory_lock();

CREATE FUNCTION workspace_directory_schedule_immutable() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF ROW(NEW.workspace_id,NEW.channel_id,NEW.source_team_id,NEW.source_channel_id)
        IS DISTINCT FROM ROW(OLD.workspace_id,OLD.channel_id,OLD.source_team_id,OLD.source_channel_id) THEN
        RAISE EXCEPTION 'directory_schedule_scope_immutable';
    END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION workspace_directory_schedule_immutable() FROM PUBLIC,slacklogger_app;
CREATE TRIGGER workspace_directory_schedule_immutable
    BEFORE UPDATE ON workspace_directory_schedule FOR EACH ROW
    EXECUTE FUNCTION workspace_directory_schedule_immutable();

CREATE FUNCTION workspace_directory_binding_immutable() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF ROW(NEW.workspace_id,NEW.slack_user_id,NEW.source_team_id)
        IS DISTINCT FROM ROW(OLD.workspace_id,OLD.slack_user_id,OLD.source_team_id)
        OR (OLD.identity_link_id IS NOT NULL AND
            ROW(NEW.identity_link_id,NEW.principal_id)
            IS DISTINCT FROM ROW(OLD.identity_link_id,OLD.principal_id)) THEN
        RAISE EXCEPTION 'directory_binding_immutable';
    END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION workspace_directory_binding_immutable() FROM PUBLIC,slacklogger_app;
CREATE TRIGGER workspace_directory_binding_immutable
    BEFORE UPDATE ON workspace_directory_accounts FOR EACH ROW
    EXECUTE FUNCTION workspace_directory_binding_immutable();

-- Administrative directory stops are sticky for existing browser sessions too.
-- Invoker needs the same SELECT/UPDATE(revoked_at) capabilities as the writer;
-- a management role without them fails atomically rather than skipping revoke.
CREATE FUNCTION workspace_directory_stop_revoke() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF NOT NEW.enabled THEN
        UPDATE public.sessions s SET revoked_at=clock_timestamp()
        FROM public.workspace_directory_accounts d
        WHERE d.workspace_id=OLD.workspace_id AND s.slack_identity_link_id=d.identity_link_id
            AND s.revoked_at IS NULL;
    END IF;
    IF ROW(NEW.workspace_id,NEW.channel_id,NEW.source_team_id,NEW.source_channel_id)
        IS DISTINCT FROM ROW(OLD.workspace_id,OLD.channel_id,OLD.source_team_id,OLD.source_channel_id) THEN
        RAISE EXCEPTION 'directory_scope_immutable';
    END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION workspace_directory_stop_revoke() FROM PUBLIC,slacklogger_app;
CREATE TRIGGER workspace_directory_stop_revoke BEFORE UPDATE ON workspace_directory_state
    FOR EACH ROW EXECUTE FUNCTION workspace_directory_stop_revoke();

-- Even a repeated administrative SET enabled=false must cancel an automatic
-- zero-viewer resume marker. Directory disable already supplies a fresh revision;
-- ordinary claim/retry updates do not mention enabled and never run this guard.
CREATE FUNCTION workspace_directory_membership_stop() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF NOT NEW.enabled AND NEW.revision=OLD.revision THEN
        NEW.revision := gen_random_uuid();
    END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION workspace_directory_membership_stop() FROM PUBLIC,slacklogger_app;
CREATE TRIGGER workspace_directory_membership_stop BEFORE UPDATE OF enabled ON membership_sync_state
    FOR EACH ROW EXECUTE FUNCTION workspace_directory_membership_stop();

-- Exact minimum directory-writer grants (substitute a dedicated nonowner role).
-- GRANT USAGE ON SCHEMA public TO <directory>;
-- GRANT SELECT ON workspaces,channels,collection_targets,principals,slack_users,
--   slack_identity_links,browser_login_policies,sessions,memberships,
--   membership_sync_state,workspace_directory_state,workspace_directory_accounts,
--   workspace_directory_schedule TO <directory>;
-- GRANT INSERT(id,display_name) ON principals TO <directory>;
-- GRANT INSERT(workspace_id,slack_user_id,display_name) ON slack_users TO <directory>;
-- GRANT INSERT(id,principal_id,workspace_id,slack_user_id,verified_at)
--   ON slack_identity_links TO <directory>;
-- GRANT INSERT(slack_identity_link_id,enabled) ON browser_login_policies TO <directory>;
-- GRANT UPDATE(revoked_at) ON sessions TO <directory>;
-- GRANT UPDATE(state,checked_at,fresh_until,generation) ON memberships TO <directory>;
-- GRANT INSERT(workspace_id,channel_id,source_team_id,source_channel_id,scope_json,
--   scope_digest,revision,freshness_seconds,interval_seconds,fence)
--   ON membership_sync_state TO <directory>;
-- GRANT UPDATE(scope_json,scope_digest,revision,enabled,fence,run_id,observed_at,
--   fresh_until,lease_expires_at,configured_at) ON membership_sync_state TO <directory>;
-- GRANT INSERT(workspace_id,channel_id,source_team_id,source_channel_id,active,
--   observed_at,fresh_until,freshness_seconds,interval_seconds,membership_auto_disabled_revision)
--   ON workspace_directory_state TO <directory>;
-- GRANT UPDATE(active,observed_at,fresh_until,freshness_seconds,interval_seconds,
--   membership_auto_disabled_revision) ON workspace_directory_state TO <directory>;
-- GRANT INSERT(workspace_id,slack_user_id,source_team_id,identity_link_id,principal_id,
--   eligible,observed_at,fresh_until) ON workspace_directory_accounts TO <directory>;
-- GRANT UPDATE(identity_link_id,principal_id,eligible,observed_at,fresh_until)
--   ON workspace_directory_accounts TO <directory>;
-- GRANT INSERT(workspace_id,channel_id,source_team_id,source_channel_id,next_attempt_at)
--   ON workspace_directory_schedule TO <directory>;
-- GRANT UPDATE(next_attempt_at,blocked) ON workspace_directory_schedule TO <directory>;
-- No table-level writes, DELETE, grant option, session issuance, policy UPDATE,
-- existing-identity UPDATE, archive content or collection-target writes.
-- Existing browser and membership runtime roles additionally need SELECT ON
-- workspace_directory_state,workspace_directory_accounts. Browser admission
-- requires these reads; membership uses them when directory mode is configured.
-- The membership runtime also needs SELECT ON browser_login_policies.
-- Membership/trial managers also need SELECT ON workspace_directory_state and
-- workspace_directory_accounts when configuring an existing identity scope.
-- Management uses the common lock and READ COMMITTED. To stop directory itself,
-- an administrator sets workspace_directory_state.enabled=false. To stop an
-- auto-empty membership configuration, PgMembershipSync::disable and an explicit
-- SET enabled=false both advance revision; directory only resumes its own revision.
-- Keep these ledgers: deleting them is an explicit administrative reset, not a
-- worker action. No source failure refreshes them; expiry is fail closed.
-- A numeric Retry-After beyond the supported u32 seconds blocks the schedule
-- persistently. An administrator must inspect it before explicitly unblocking.
