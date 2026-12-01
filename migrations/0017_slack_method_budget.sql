-- Shared workspace/method budget. No channel authorization or content fields.
-- Independent tokens/processes use the SAME row; a provider 429 survives restart.
CREATE TABLE slack_method_budget (
    workspace_id uuid NOT NULL REFERENCES workspaces(id) ON DELETE RESTRICT,
    source_team_id text NOT NULL CHECK (source_team_id ~ '^T[A-Z0-9]{1,63}$'),
    method text NOT NULL CHECK (method IN (
        'auth.test','conversations.list','conversations.info','conversations.members',
        'conversations.history','conversations.replies','users.list','users.info'
    )),
    next_allowed_at timestamptz NOT NULL CHECK (isfinite(next_allowed_at)),
    blocked boolean NOT NULL DEFAULT false,
    PRIMARY KEY (workspace_id,method)
);
REVOKE ALL ON slack_method_budget FROM PUBLIC,slacklogger_app;

-- Invoker-only guard, no SECURITY DEFINER or extra worker function grants.
-- Deadlines cannot move backwards, binding cannot change, blocked is sticky.
CREATE FUNCTION slack_method_budget_guard() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF ROW(NEW.workspace_id,NEW.source_team_id,NEW.method)
        IS DISTINCT FROM ROW(OLD.workspace_id,OLD.source_team_id,OLD.method)
        OR NEW.next_allowed_at < OLD.next_allowed_at
        OR (OLD.blocked AND NOT NEW.blocked) THEN
        RAISE EXCEPTION 'slack_method_budget_mutation_rejected';
    END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION slack_method_budget_guard() FROM PUBLIC,slacklogger_app;
CREATE TRIGGER slack_method_budget_guard BEFORE UPDATE ON slack_method_budget
    FOR EACH ROW EXECUTE FUNCTION slack_method_budget_guard();

-- Exact dedicated worker additions (replace <worker> after role admission):
-- GRANT USAGE ON SCHEMA public TO <worker>;
-- GRANT SELECT(id,slack_team_id,state) ON workspaces TO <worker>;
-- GRANT SELECT(workspace_id,source_team_id,method,next_allowed_at,blocked)
--   ON slack_method_budget TO <worker>;
-- GRANT INSERT(workspace_id,source_team_id,method,next_allowed_at)
--   ON slack_method_budget TO <worker>;
-- GRANT UPDATE(next_allowed_at,blocked) ON slack_method_budget TO <worker>;
-- No DELETE, blocked INSERT, scope UPDATE, table-wide writes, grant option, or
-- browser/query grants. Administrative unblock requires a separately reviewed
-- owner-only reset of the guard, never an ordinary worker operation.
