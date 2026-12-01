-- 0022: private-channel policy (draft: in the repository, NOT applied to any
-- database). Replaces the per-channel admission table drafted before: there is
-- no per-channel list. Rule, all of which must hold for a private channel:
--   1. the workspace's private policy is enabled (owner-set, default off, no row
--      means off);
--   2. the channel row is kind='private'. Only the discovery writer sets it, and
--      only for a channel whose Slack response reported is_member=true, and the
--      trigger below refuses kind='private' while the policy is off;
--   3. the usual membership / collection_targets / archived / collected checks.
-- Turning the policy off retires every private channel at once: its collection
-- target is disabled and its kind becomes 'unknown'. The 0013 trigger on channels
-- then marks the memberships inactive, so no stale grant survives a re-enable.
--
-- Public channels are unaffected: channel_kind_admitted(ws, 'public') is true,
-- exactly as the former literal predicate kind = 'public' was.
--
-- Collection of a private channel uses the same frozen plan and the same owner
-- admission table as a public channel (0018). The admission row records the
-- approved channel kind. Existing rows are public by the DEFAULT, so they are
-- unchanged. A private admission row is accepted only while the workspace policy
-- is enabled, and only when the channel row has kind='private' at insert time.

CREATE TABLE private_channel_policies (
    workspace_id  uuid PRIMARY KEY REFERENCES workspaces(id) ON DELETE RESTRICT,
    enabled       boolean NOT NULL DEFAULT false,
    set_at        timestamptz NOT NULL DEFAULT now(),
    CHECK (workspace_id <> '00000000-0000-0000-0000-000000000000'::uuid)
);

-- The application only reads the switch. The owner alone changes it.
REVOKE ALL ON private_channel_policies FROM PUBLIC, slacklogger_app;
GRANT SELECT ON private_channel_policies TO slacklogger_app;

-- No DELETE, no workspace move. Disabling retires private channels in the same
-- transaction (runs as the owner who changed the switch). Enabling changes no
-- channel, so nothing is granted by enabling alone: discovery must still observe
-- each channel with is_member=true.
CREATE FUNCTION public.private_channel_policy_guard() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'private channel policy cannot be deleted' USING ERRCODE = '23514';
    END IF;
    IF NEW.workspace_id IS DISTINCT FROM OLD.workspace_id THEN
        RAISE EXCEPTION 'private channel policy workspace is immutable' USING ERRCODE = '23514';
    END IF;
    IF OLD.enabled AND NOT NEW.enabled THEN
        UPDATE public.collection_targets AS t
        SET enabled = false
        WHERE t.workspace_id = NEW.workspace_id
          AND t.channel_id IN (
              SELECT c.id FROM public.channels c
              WHERE c.workspace_id = NEW.workspace_id AND c.kind = 'private');
        UPDATE public.channels AS c
        SET kind = 'unknown'
        WHERE c.workspace_id = NEW.workspace_id AND c.kind = 'private';
    END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION public.private_channel_policy_guard() FROM PUBLIC, slacklogger_app;
CREATE TRIGGER private_channel_policy_guard
BEFORE UPDATE OR DELETE ON private_channel_policies
FOR EACH ROW EXECUTE FUNCTION public.private_channel_policy_guard();

-- kind='private' needs an enabled policy and a C-prefixed Slack channel ID
-- (legacy G-prefixed private IDs are refused, fail closed). This runs for every
-- writer, including the application, so the policy cannot be bypassed in SQL.
CREATE FUNCTION public.private_channel_kind_guard() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF NEW.kind = 'private' AND (
        NEW.slack_channel_id !~ '^C[A-Z0-9]{8,31}$'
        OR NOT EXISTS (
            SELECT 1 FROM public.private_channel_policies p
            WHERE p.workspace_id = NEW.workspace_id AND p.enabled)
    ) THEN
        RAISE EXCEPTION 'private channel requires an enabled private channel policy'
            USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION public.private_channel_kind_guard() FROM PUBLIC, slacklogger_app;
CREATE TRIGGER private_channel_kind_guard
BEFORE INSERT OR UPDATE OF kind, slack_channel_id, workspace_id ON public.channels
FOR EACH ROW EXECUTE FUNCTION public.private_channel_kind_guard();

-- The single visibility predicate for every read and fence that used to say
-- kind = 'public'. Unknown or future kinds stay hidden. Private channels are
-- visible only while the workspace policy is enabled. Callers still require the
-- viewer's active, fresh membership (and the collection target, where needed).
CREATE FUNCTION public.channel_kind_admitted(p_workspace_id uuid, p_kind text)
RETURNS boolean LANGUAGE sql STABLE SET search_path = pg_catalog AS $$
    SELECT p_kind = 'public' OR (
        p_kind = 'private' AND EXISTS (
            SELECT 1 FROM public.private_channel_policies p
            WHERE p.workspace_id = p_workspace_id AND p.enabled)
    );
$$;
REVOKE ALL ON FUNCTION public.channel_kind_admitted(uuid, text) FROM PUBLIC;
GRANT EXECUTE ON FUNCTION public.channel_kind_admitted(uuid, text) TO slacklogger_app;

-- Admission rows record the approved kind. The validator (validate_target) requires
-- the admission kind to equal the plan kind and the channel's current kind, so a
-- public admission can never authorise a private row, or the reverse.
ALTER TABLE public_collection_target_admissions
    ADD COLUMN channel_kind text NOT NULL DEFAULT 'public'
        CHECK (channel_kind IN ('public', 'private'));

-- Replaces the 0018 body only (the trigger, its grants and its name stay).
-- Binding now includes channel_kind. On INSERT the kind must equal the channel's
-- kind. A private admission needs the enabled policy at every write, so turning
-- the policy off also stops new private admissions and renewals.
CREATE OR REPLACE FUNCTION public_collection_target_admission_guard()
RETURNS trigger LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'public target admission cannot be deleted' USING ERRCODE = '23514';
    END IF;
    IF TG_OP = 'UPDATE' AND
       (NEW.workspace_id, NEW.channel_id, NEW.slack_team_id, NEW.slack_channel_id,
        NEW.mapping_evidence_hash, NEW.collection_plan_sha256, NEW.channel_kind) IS DISTINCT FROM
       (OLD.workspace_id, OLD.channel_id, OLD.slack_team_id, OLD.slack_channel_id,
        OLD.mapping_evidence_hash, OLD.collection_plan_sha256, OLD.channel_kind) THEN
        RAISE EXCEPTION 'public target admission binding is immutable' USING ERRCODE = '23514';
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM public.workspaces w JOIN public.channels c ON c.workspace_id=w.id
        WHERE w.id=NEW.workspace_id AND c.id=NEW.channel_id
          AND w.slack_team_id=NEW.slack_team_id AND c.slack_channel_id=NEW.slack_channel_id
          AND (TG_OP = 'UPDATE' OR c.kind = NEW.channel_kind)
    ) THEN
        RAISE EXCEPTION 'public target admission binding rejected' USING ERRCODE = '23514';
    END IF;
    IF NEW.channel_kind = 'private'
       AND NOT public.channel_kind_admitted(NEW.workspace_id, 'private') THEN
        RAISE EXCEPTION 'private target admission requires an enabled private channel policy'
            USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;
