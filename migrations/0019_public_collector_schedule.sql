-- Explicit public Collector 48h schedule. Source scopes/pages remain in the
-- existing fenced Collector store. This table contains scheduling metadata only.
CREATE TABLE public_collector_schedule (
    workspace_id uuid PRIMARY KEY REFERENCES workspaces(id) ON DELETE RESTRICT,
    source_team_id text NOT NULL CHECK (source_team_id ~ '^T[A-Z0-9]{1,63}$'),
    schedule_sha256 text NOT NULL CHECK (schedule_sha256 ~ '^[0-9a-f]{64}$'),
    state_json jsonb NOT NULL CHECK ((
        jsonb_typeof(state_json) = 'object'
        AND state_json ?& ARRAY['version','identity','next_turn','last_clock','sequence','targets']
        AND jsonb_typeof(state_json->'version') = 'number'
        AND jsonb_typeof(state_json->'identity') = 'string'
        AND jsonb_typeof(state_json->'next_turn') = 'number'
        AND jsonb_typeof(state_json->'last_clock') = 'number'
        AND jsonb_typeof(state_json->'sequence') = 'number'
        AND (state_json->>'version')::integer = 1
        AND state_json->>'identity' = schedule_sha256
        AND (state_json->>'next_turn')::bigint >= 0
        AND (state_json->>'last_clock')::bigint >= 0
        AND (state_json->>'sequence')::numeric BETWEEN 0 AND 18446744073709551615
        AND jsonb_typeof(state_json->'targets') = 'array'
        AND jsonb_array_length(state_json->'targets') BETWEEN 1 AND 512
    ) IS TRUE),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp()
);
REVOKE ALL ON public_collector_schedule FROM PUBLIC, slacklogger_app;

-- Invoker-only. Worker cannot change scope/identity or move pacing backwards.
CREATE FUNCTION public_collector_schedule_guard() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF ROW(NEW.workspace_id,NEW.source_team_id,NEW.schedule_sha256)
        IS DISTINCT FROM ROW(OLD.workspace_id,OLD.source_team_id,OLD.schedule_sha256)
        OR (NEW.state_json->>'next_turn')::bigint < (OLD.state_json->>'next_turn')::bigint
        OR (NEW.state_json->>'last_clock')::bigint < (OLD.state_json->>'last_clock')::bigint
        OR (NEW.state_json->>'sequence')::numeric < (OLD.state_json->>'sequence')::numeric THEN
        RAISE EXCEPTION 'public_collector_schedule_mutation_rejected';
    END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION public_collector_schedule_guard() FROM PUBLIC,slacklogger_app;
CREATE TRIGGER public_collector_schedule_guard BEFORE UPDATE ON public_collector_schedule
    FOR EACH ROW EXECUTE FUNCTION public_collector_schedule_guard();

-- Explicit owner rollout grants, no DELETE/scope UPDATE/grant option:
-- GRANT SELECT(workspace_id,source_team_id,schedule_sha256,state_json)
--   ON public_collector_schedule TO slacklogger_app;
-- GRANT INSERT(workspace_id,source_team_id,schedule_sha256,state_json)
--   ON public_collector_schedule TO slacklogger_app;
-- GRANT UPDATE(state_json,updated_at) ON public_collector_schedule TO slacklogger_app;
-- A different fixed set/epoch/window policy requires separately reviewed owner
-- transition, never automatic worker migration or new channel adoption.
