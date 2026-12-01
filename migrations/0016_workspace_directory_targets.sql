-- Directory evidence belongs to (workspace,team). Keep the old initial-channel
-- columns as immutable provenance, not as a prerequisite for users.list/login.
-- Do not rewrite 0015, extend freshness, enable a stopped membership scope, or
-- touch browser policies/identities while adopting its existing binding.
ALTER TABLE workspace_directory_state ALTER COLUMN channel_id DROP NOT NULL;
ALTER TABLE workspace_directory_state ALTER COLUMN source_channel_id DROP NOT NULL;
ALTER TABLE workspace_directory_schedule ALTER COLUMN channel_id DROP NOT NULL;
ALTER TABLE workspace_directory_schedule ALTER COLUMN source_channel_id DROP NOT NULL;
ALTER TABLE workspace_directory_state ADD CONSTRAINT directory_legacy_channel_pair
    CHECK ((channel_id IS NULL) = (source_channel_id IS NULL));
ALTER TABLE workspace_directory_schedule ADD CONSTRAINT directory_schedule_legacy_channel_pair
    CHECK ((channel_id IS NULL) = (source_channel_id IS NULL));

-- Legacy evidence is deliberately NOT adopted as complete account-attribute
-- evidence. A new matching complete users.list acquisition must populate it.
ALTER TABLE workspace_directory_state
    ADD COLUMN revision uuid NOT NULL DEFAULT gen_random_uuid(),
    ADD COLUMN account_evidence_complete boolean NOT NULL DEFAULT false,
    ADD COLUMN account_evidence_digest bytea,
    ADD CONSTRAINT directory_account_evidence_shape CHECK (
        (account_evidence_complete AND account_evidence_digest IS NOT NULL AND octet_length(account_evidence_digest)=32)
        OR (NOT account_evidence_complete AND account_evidence_digest IS NULL));
ALTER TABLE workspace_directory_accounts
    ADD COLUMN account_kind text NOT NULL DEFAULT 'unknown'
        CHECK (account_kind IN ('personal','deleted','bot','guest','foreign','unknown','absent')),
    ADD COLUMN directory_revision uuid;

CREATE TABLE workspace_directory_targets (
    workspace_id uuid NOT NULL REFERENCES workspaces(id) ON DELETE CASCADE,
    channel_id uuid NOT NULL,
    source_team_id text NOT NULL CHECK (source_team_id ~ '^T[A-Z0-9]{1,63}$'),
    source_channel_id text NOT NULL CHECK (source_channel_id ~ '^C[A-Z0-9]{1,63}$'),
    enabled boolean NOT NULL DEFAULT true,
    membership_auto_disabled_revision uuid,
    PRIMARY KEY (workspace_id,channel_id),
    UNIQUE (workspace_id,source_channel_id),
    FOREIGN KEY (workspace_id,channel_id) REFERENCES channels(workspace_id,id)
);
REVOKE ALL ON workspace_directory_targets FROM PUBLIC,slacklogger_app;

INSERT INTO workspace_directory_targets
    (workspace_id,channel_id,source_team_id,source_channel_id,enabled,membership_auto_disabled_revision)
SELECT d.workspace_id,d.channel_id,d.source_team_id,d.source_channel_id,
    COALESCE(t.enabled AND t.approved_scope='messages' AND c.kind='public'
        AND NOT c.archived AND c.collected AND c.slack_channel_id=d.source_channel_id
        AND w.slack_team_id=d.source_team_id,false),
    CASE WHEN t.enabled AND t.approved_scope='messages' AND c.kind='public'
        AND NOT c.archived AND c.collected AND c.slack_channel_id=d.source_channel_id
        AND w.slack_team_id=d.source_team_id
        AND NOT s.enabled AND s.revision=d.membership_auto_disabled_revision
        THEN d.membership_auto_disabled_revision END
FROM workspace_directory_state d
JOIN workspaces w ON w.id=d.workspace_id
JOIN channels c ON c.workspace_id=d.workspace_id AND c.id=d.channel_id
LEFT JOIN collection_targets t ON t.workspace_id=d.workspace_id AND t.channel_id=d.channel_id
LEFT JOIN membership_sync_state s ON s.workspace_id=d.workspace_id AND s.channel_id=d.channel_id
WHERE d.channel_id IS NOT NULL;
INSERT INTO workspace_directory_targets(workspace_id,channel_id,source_team_id,source_channel_id,enabled)
SELECT d.workspace_id,d.channel_id,d.source_team_id,d.source_channel_id,
    COALESCE(t.enabled AND t.approved_scope='messages' AND c.kind='public'
        AND NOT c.archived AND c.collected AND c.slack_channel_id=d.source_channel_id
        AND w.slack_team_id=d.source_team_id,false)
FROM workspace_directory_schedule d
JOIN workspaces w ON w.id=d.workspace_id
JOIN channels c ON c.workspace_id=d.workspace_id AND c.id=d.channel_id
LEFT JOIN collection_targets t ON t.workspace_id=d.workspace_id AND t.channel_id=d.channel_id
WHERE d.channel_id IS NOT NULL
ON CONFLICT (workspace_id,channel_id) DO NOTHING;

CREATE TRIGGER workspace_directory_targets_lock
    BEFORE INSERT OR UPDATE OR DELETE ON workspace_directory_targets
    FOR EACH STATEMENT EXECUTE FUNCTION workspace_directory_lock();

-- Invoker-only; runtime/management roles must possess the explicit retirement
-- capabilities or a stop fails atomically. No executable definer entry point.
CREATE FUNCTION workspace_directory_target_guard() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
BEGIN
    IF TG_OP='DELETE' THEN
        RAISE EXCEPTION 'directory_target_delete_rejected';
    END IF;
    IF ROW(NEW.workspace_id,NEW.channel_id,NEW.source_team_id,NEW.source_channel_id)
        IS DISTINCT FROM ROW(OLD.workspace_id,OLD.channel_id,OLD.source_team_id,OLD.source_channel_id) THEN
        RAISE EXCEPTION 'directory_target_binding_immutable';
    END IF;
    IF NOT NEW.enabled THEN
        NEW.membership_auto_disabled_revision := NULL;
        UPDATE public.membership_sync_state SET enabled=false,revision=gen_random_uuid(),
            fence=fence+1,run_id=NULL,observed_at=NULL,fresh_until=NULL,
            lease_expires_at=NULL,configured_at=clock_timestamp()
        WHERE workspace_id=OLD.workspace_id AND channel_id=OLD.channel_id
            AND (enabled OR run_id IS NOT NULL);
        UPDATE public.memberships SET state='inactive',checked_at=clock_timestamp(),
            fresh_until=LEAST(fresh_until,clock_timestamp()),generation=generation+1
        WHERE workspace_id=OLD.workspace_id AND channel_id=OLD.channel_id
            AND source='slack-membership-sync-v1'
            AND (state<>'inactive' OR fresh_until>clock_timestamp());
    END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION workspace_directory_target_guard() FROM PUBLIC,slacklogger_app;
CREATE TRIGGER workspace_directory_target_guard
    BEFORE UPDATE OR DELETE ON workspace_directory_targets
    FOR EACH ROW EXECUTE FUNCTION workspace_directory_target_guard();

-- Adopt an already stopped/unsafe legacy collection as a stopped binding, not
-- an automatic-resume marker. Retire only its sync-owned privileges/claim; do
-- not revoke workspace sessions or change fresh directory/account evidence.
UPDATE workspace_directory_targets SET enabled=false WHERE NOT enabled;

-- Collection stops must invalidate directory-owned privileges immediately,
-- including an enabled=false -> true ABA before the next directory poll. The
-- operator cannot skip retirement by lacking its grants: the stop then aborts.
-- No account/session/directory-freshness mutation is performed here.
CREATE FUNCTION workspace_directory_collection_stop() RETURNS trigger
LANGUAGE plpgsql SET search_path = pg_catalog AS $$
DECLARE retiring boolean;
BEGIN
    IF TG_OP='DELETE' THEN
        retiring := true;
    ELSE
        retiring := NOT NEW.enabled OR NEW.approved_scope <> 'messages'
            OR ROW(NEW.workspace_id,NEW.channel_id) IS DISTINCT FROM ROW(OLD.workspace_id,OLD.channel_id);
    END IF;
    IF retiring THEN
        UPDATE public.workspace_directory_targets SET enabled=false
        WHERE workspace_id=OLD.workspace_id AND channel_id=OLD.channel_id AND enabled;
    END IF;
    IF TG_OP='DELETE' THEN RETURN OLD; END IF;
    RETURN NEW;
END;
$$;
REVOKE ALL ON FUNCTION workspace_directory_collection_stop() FROM PUBLIC,slacklogger_app;
CREATE TRIGGER workspace_directory_collection_stop
    BEFORE UPDATE OF workspace_id,channel_id,enabled,approved_scope OR DELETE ON collection_targets
    FOR EACH ROW EXECUTE FUNCTION workspace_directory_collection_stop();

-- Additional exact directory-writer grants, alongside 0015's unchanged grants:
-- GRANT SELECT ON workspace_directory_targets TO <directory>;
-- GRANT INSERT(workspace_id,channel_id,source_team_id,source_channel_id)
--   ON workspace_directory_targets TO <directory>;
-- GRANT UPDATE(enabled,membership_auto_disabled_revision)
--   ON workspace_directory_targets TO <directory>;
-- GRANT UPDATE(display_name) ON workspaces TO <directory>;
-- Additionally INSERT/UPDATE(revision,account_evidence_complete,account_evidence_digest)
-- on workspace_directory_state, and INSERT/UPDATE(account_kind,directory_revision)
-- on workspace_directory_accounts. No legacy freshness/account identity changes
-- are made by these additive columns. Never enable the complete flag separately
-- from a full trusted acquisition and its atomic digest/revision publication.
-- Membership runtime/managers additionally need SELECT ON workspace_directory_targets.
-- Nonowner collection-stop operators additionally need the target table SELECT,
-- UPDATE(enabled), and the membership retirement SELECT/UPDATE columns above;
-- grant these to the management role, NOT a collector/browser runtime writer.
-- Do not grant membership workers writes to this table or workspaces. The writer
-- validates newly registered bindings against exact existing enabled public
-- collection targets; it never creates/enables collection targets. Removed
-- bindings are tombstones. Re-adding one requires explicit manager enable and a
-- newly configured membership scope followed by fresh complete acquisition.
-- New v2 directory state/schedule rows omit legacy channel columns. Existing rows
-- retain them, and 0015's immutable guards continue protecting their provenance.
