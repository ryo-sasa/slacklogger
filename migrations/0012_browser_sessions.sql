-- Browser sessions are opt-in; existing bearer rows keep NULL provenance.
-- No role or identity is automatically approved for browser login.
CREATE TABLE browser_login_policies (
    slack_identity_link_id uuid PRIMARY KEY
        REFERENCES slack_identity_links(id) ON DELETE CASCADE,
    enabled boolean NOT NULL DEFAULT false,
    generation bigint NOT NULL DEFAULT 0 CHECK (generation >= 0)
);

-- 0001 grants default CRUD to the old D0 role. Do not inherit that grant here.
REVOKE ALL ON browser_login_policies FROM slacklogger_app;
REVOKE ALL ON browser_login_policies FROM PUBLIC;
GRANT SELECT ON browser_login_policies TO slacklogger_app;

ALTER TABLE sessions
    ADD COLUMN slack_identity_link_id uuid
        REFERENCES slack_identity_links(id) ON DELETE CASCADE,
    ADD COLUMN browser_workspace_id uuid
        REFERENCES workspaces(id) ON DELETE CASCADE,
    ADD COLUMN browser_generation bigint,
    ADD CONSTRAINT sessions_browser_provenance CHECK (
        (slack_identity_link_id IS NULL AND browser_workspace_id IS NULL
            AND browser_generation IS NULL)
        OR (slack_identity_link_id IS NOT NULL AND browser_workspace_id IS NOT NULL
            AND browser_generation IS NOT NULL AND browser_generation >= 0)
    );

CREATE INDEX sessions_browser_identity_live_idx
    ON sessions (slack_identity_link_id, expires_at) WHERE revoked_at IS NULL;

-- Concurrency contract (also used by PgBrowserSessions):
--   advisory transaction lock (1836217138,120012) -> identity/policy rows -> sessions.
-- BEFORE STATEMENT triggers acquire the lock BEFORE PostgreSQL takes target row
-- locks. A row-only lock trigger would invert that order and deadlock issuance.
-- Admission acquires the lock in a separate READ COMMITTED statement, then reads
-- fresh state; it never SELECTs FOR UPDATE on read-only archive/policy tables.
-- Management transactions must acquire this advisory lock before explicit row
-- locking or session writes followed by identity/policy writes. Maintenance DDL
-- and TRUNCATE require a quiescent browser service (relation locks precede triggers).
-- Protected DML must use READ COMMITTED. A snapshot established before waiting
-- at REPEATABLE READ/SERIALIZABLE can miss newly admitted policies/sessions.
-- The single lock deliberately serializes login/management across identities;
-- ordinary authentication/archive reads and logout do not take it.
CREATE FUNCTION browser_admission_lock() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
BEGIN
    IF pg_catalog.current_setting('transaction_isolation') <> 'read committed' THEN
        RAISE EXCEPTION 'browser_management_requires_read_committed';
    END IF;
    PERFORM pg_catalog.pg_advisory_xact_lock(1836217138, 120012);
    RETURN NULL;
END;
$$;
REVOKE ALL ON FUNCTION browser_admission_lock() FROM PUBLIC;

CREATE TRIGGER browser_principals_lock BEFORE INSERT OR UPDATE OR DELETE ON principals
    FOR EACH STATEMENT EXECUTE FUNCTION browser_admission_lock();
CREATE TRIGGER browser_workspaces_lock BEFORE INSERT OR UPDATE OR DELETE ON workspaces
    FOR EACH STATEMENT EXECUTE FUNCTION browser_admission_lock();
CREATE TRIGGER browser_users_lock BEFORE INSERT OR UPDATE OR DELETE ON slack_users
    FOR EACH STATEMENT EXECUTE FUNCTION browser_admission_lock();
CREATE TRIGGER browser_links_lock BEFORE INSERT OR UPDATE OR DELETE ON slack_identity_links
    FOR EACH STATEMENT EXECUTE FUNCTION browser_admission_lock();
CREATE TRIGGER browser_policies_lock BEFORE INSERT OR UPDATE OR DELETE ON browser_login_policies
    FOR EACH STATEMENT EXECUTE FUNCTION browser_admission_lock();

-- Every policy UPDATE advances its generation, including repeated disables and
-- re-enables. DELETE revokes before a possible replacement starts at generation 0.
-- Trigger execution needs migration-owner authority; callbacks receive neither
-- policy UPDATE privileges nor EXECUTE privileges on these trigger functions.
CREATE FUNCTION browser_policy_invalidate() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
BEGIN
    UPDATE public.sessions SET revoked_at = pg_catalog.clock_timestamp()
    WHERE slack_identity_link_id = OLD.slack_identity_link_id AND revoked_at IS NULL;
    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    IF NEW.slack_identity_link_id IS DISTINCT FROM OLD.slack_identity_link_id THEN
        RAISE EXCEPTION 'browser_policy_identity_immutable';
    END IF;
    NEW.generation := OLD.generation + 1;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION browser_policy_invalidate() FROM PUBLIC;
CREATE TRIGGER browser_policy_invalidate BEFORE UPDATE OR DELETE ON browser_login_policies
    FOR EACH ROW EXECUTE FUNCTION browser_policy_invalidate();

CREATE FUNCTION browser_link_invalidate() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
BEGIN
    IF TG_OP = 'UPDATE' THEN
        IF ROW(NEW.id, NEW.principal_id, NEW.workspace_id, NEW.slack_user_id, NEW.verified_at)
            IS DISTINCT FROM
            ROW(OLD.id, OLD.principal_id, OLD.workspace_id, OLD.slack_user_id, OLD.verified_at) THEN
            -- A changed binding needs explicit approval again, even if changed back.
            UPDATE public.browser_login_policies SET enabled = false
            WHERE slack_identity_link_id = OLD.id;
        ELSE
            RETURN NEW;
        END IF;
    END IF;
    -- An additional same-principal/workspace link changes PgStore's authorization
    -- union. Invalidate previous sessions, even if that link is later removed.
    UPDATE public.browser_login_policies SET generation = generation + 1
    WHERE slack_identity_link_id IN (
        SELECT id FROM public.slack_identity_links
        WHERE principal_id = NEW.principal_id AND workspace_id = NEW.workspace_id
            AND id <> NEW.id
    );
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION browser_link_invalidate() FROM PUBLIC;
CREATE TRIGGER browser_link_invalidate AFTER INSERT OR UPDATE ON slack_identity_links
    FOR EACH ROW EXECUTE FUNCTION browser_link_invalidate();

CREATE FUNCTION browser_principal_invalidate() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
BEGIN
    IF NEW.status = 'disabled' AND OLD.status IS DISTINCT FROM NEW.status THEN
        UPDATE public.browser_login_policies SET generation = generation + 1
        WHERE slack_identity_link_id IN (
            SELECT id FROM public.slack_identity_links WHERE principal_id = OLD.id
        );
    END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION browser_principal_invalidate() FROM PUBLIC;
CREATE TRIGGER browser_principal_invalidate AFTER UPDATE ON principals
    FOR EACH ROW EXECUTE FUNCTION browser_principal_invalidate();

CREATE FUNCTION browser_workspace_invalidate() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
BEGIN
    IF (NEW.state = 'disabled' AND OLD.state IS DISTINCT FROM NEW.state)
        OR NEW.slack_team_id IS DISTINCT FROM OLD.slack_team_id THEN
        UPDATE public.browser_login_policies SET enabled = false
        WHERE slack_identity_link_id IN (
            SELECT id FROM public.slack_identity_links WHERE workspace_id = OLD.id
        );
    END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION browser_workspace_invalidate() FROM PUBLIC;
CREATE TRIGGER browser_workspace_invalidate AFTER UPDATE ON workspaces
    FOR EACH ROW EXECUTE FUNCTION browser_workspace_invalidate();

CREATE FUNCTION browser_user_invalidate() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = pg_catalog AS $$
BEGIN
    IF (NEW.deleted AND NOT OLD.deleted)
        OR NEW.bot_id IS DISTINCT FROM OLD.bot_id
        OR ROW(NEW.workspace_id, NEW.slack_user_id)
            IS DISTINCT FROM ROW(OLD.workspace_id, OLD.slack_user_id) THEN
        UPDATE public.browser_login_policies SET enabled = false
        WHERE slack_identity_link_id IN (
            SELECT id FROM public.slack_identity_links
            WHERE workspace_id = OLD.workspace_id AND slack_user_id = OLD.slack_user_id
        );
    END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION browser_user_invalidate() FROM PUBLIC;
CREATE TRIGGER browser_user_invalidate AFTER UPDATE ON slack_users
    FOR EACH ROW EXECUTE FUNCTION browser_user_invalidate();

-- UPDATE(revoked_at) is the browser role's only UPDATE grant. Even a direct
-- attempt to clear or move a browser revocation cannot resurrect a session.
CREATE FUNCTION browser_session_revocation_sticky() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF OLD.slack_identity_link_id IS NOT NULL AND OLD.revoked_at IS NOT NULL THEN
        NEW.revoked_at := OLD.revoked_at;
    END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION browser_session_revocation_sticky() FROM PUBLIC;
CREATE TRIGGER browser_session_revocation_sticky BEFORE UPDATE OF revoked_at ON sessions
    FOR EACH ROW EXECUTE FUNCTION browser_session_revocation_sticky();

-- Provision a separate nonowner browser role outside migrations. Minimum writes:
-- GRANT INSERT (id,principal_id,token_digest,expires_at,slack_identity_link_id,
--               browser_workspace_id,browser_generation) ON sessions TO <browser>;
-- GRANT UPDATE (revoked_at) ON sessions TO <browser>;
-- Also grant schema USAGE and archive/session/policy SELECT, without grant option.
-- Never grant this role policy/identity/membership writes or membership in the
-- broad old slacklogger_app role. A separate manager gets policy SELECT/INSERT/
-- UPDATE, schema USAGE and slack_identity_links SELECT. All archive writes
-- performed by these triggers stay owner-controlled.
