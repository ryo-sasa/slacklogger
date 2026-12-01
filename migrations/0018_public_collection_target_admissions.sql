-- Separate owner/admin-issued collection authority. Never inferred from viewer
-- memberships or discovery, and no automatic admission/backfill of existing rows.
-- The pinned frozen plan identifies the approved snapshot; current capability
-- can expire or be revoked without changing that immutable scope.
CREATE TABLE public_collection_target_admissions (
    workspace_id            uuid NOT NULL REFERENCES workspaces(id) ON DELETE RESTRICT,
    channel_id              uuid NOT NULL,
    slack_team_id           text NOT NULL CHECK (slack_team_id ~ '^T[A-Z0-9]{8,31}$'),
    slack_channel_id        text NOT NULL CHECK (slack_channel_id ~ '^C[A-Z0-9]{8,31}$'),
    mapping_evidence_hash   text NOT NULL CHECK (mapping_evidence_hash ~ '^[0-9a-f]{64}$'),
    collection_plan_sha256  text NOT NULL CHECK (collection_plan_sha256 ~ '^[0-9a-f]{64}$'),
    ordinary_public         boolean NOT NULL,
    collector_member        boolean NOT NULL,
    checked_at              timestamptz NOT NULL CHECK (isfinite(checked_at)),
    fresh_until             timestamptz NOT NULL CHECK (isfinite(fresh_until)),
    lock_guard              boolean NOT NULL DEFAULT false CHECK (NOT lock_guard),
    PRIMARY KEY (workspace_id, channel_id),
    UNIQUE (workspace_id, slack_channel_id),
    FOREIGN KEY (workspace_id, channel_id) REFERENCES channels(workspace_id, id) ON DELETE RESTRICT,
    FOREIGN KEY (workspace_id, channel_id) REFERENCES collection_targets(workspace_id, channel_id) ON DELETE RESTRICT,
    CHECK (workspace_id <> '00000000-0000-0000-0000-000000000000'::uuid),
    CHECK (channel_id <> '00000000-0000-0000-0000-000000000000'::uuid),
    CHECK (fresh_until > checked_at)
);

-- Existing owner default privileges may otherwise grant broad application DML.
REVOKE ALL ON public_collection_target_admissions FROM PUBLIC, slacklogger_app;
GRANT SELECT ON public_collection_target_admissions TO slacklogger_app;
-- FOR SHARE requires UPDATE privilege on at least one column. This constrained
-- inert field grants locking ability, not authority/evidence-writing ability.
GRANT UPDATE (lock_guard) ON public_collection_target_admissions TO slacklogger_app;

CREATE FUNCTION public_collection_target_admission_guard()
RETURNS trigger LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF TG_OP = 'DELETE' THEN
        RAISE EXCEPTION 'public target admission cannot be deleted' USING ERRCODE = '23514';
    END IF;
    IF TG_OP = 'UPDATE' AND
       (NEW.workspace_id, NEW.channel_id, NEW.slack_team_id, NEW.slack_channel_id,
        NEW.mapping_evidence_hash, NEW.collection_plan_sha256) IS DISTINCT FROM
       (OLD.workspace_id, OLD.channel_id, OLD.slack_team_id, OLD.slack_channel_id,
        OLD.mapping_evidence_hash, OLD.collection_plan_sha256) THEN
        RAISE EXCEPTION 'public target admission binding is immutable' USING ERRCODE = '23514';
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM public.workspaces w JOIN public.channels c ON c.workspace_id=w.id
        WHERE w.id=NEW.workspace_id AND c.id=NEW.channel_id
          AND w.slack_team_id=NEW.slack_team_id AND c.slack_channel_id=NEW.slack_channel_id
    ) THEN
        RAISE EXCEPTION 'public target admission binding rejected' USING ERRCODE = '23514';
    END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION public_collection_target_admission_guard() FROM PUBLIC, slacklogger_app;
CREATE TRIGGER public_collection_target_admission_guard
BEFORE INSERT OR UPDATE OR DELETE ON public_collection_target_admissions
FOR EACH ROW EXECUTE FUNCTION public_collection_target_admission_guard();

-- Owner/admin only: INSERT, UPDATE(ordinary_public,collector_member,checked_at,
-- fresh_until). No such grants are made to collector, app, directory reader, or
-- viewer here. Updating capability never adds a target to the frozen plan.
-- Immutable scope/evidence changes require a separately reviewed schema/operator
-- procedure, not a reader's upsert. Existing generic ingestion is unchanged.
