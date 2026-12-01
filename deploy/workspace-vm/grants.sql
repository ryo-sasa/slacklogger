-- 所有者 slacklogger_owner が、migration の後に1回だけ実行する権限の付与。
-- 各 worker は起動時に自分の権限が過不足なく決まった組と一致するかを確かめるため、
-- ここの付与を増やしたり、ロールを相互に所属させたりしない。
-- 出典: apps/slacklogger/tests/{directory,membership,browser}_postgres.rs、
--       crates/archive-adapters/tests/public_collector_postgres.rs、
--       crates/archive-adapters/src/{public_worker_admission,browser_sessions,workspace_directory,membership_sync}.rs、
--       apps/slacklogger/src/avatar_runtime.rs
\set ON_ERROR_STOP on
BEGIN;

-- 収集（slacklogger_app）。表ごとの基本の権限は migration が付ける。
GRANT SELECT ON workspace_directory_targets TO slacklogger_app;
GRANT SELECT (workspace_id,source_team_id,method,next_allowed_at,blocked) ON slack_method_budget TO slacklogger_app;
GRANT INSERT (workspace_id,source_team_id,method,next_allowed_at) ON slack_method_budget TO slacklogger_app;
GRANT UPDATE (next_allowed_at,blocked) ON slack_method_budget TO slacklogger_app;
GRANT SELECT (workspace_id,source_team_id,schedule_sha256,state_json) ON public_collector_schedule TO slacklogger_app;
GRANT INSERT (workspace_id,source_team_id,schedule_sha256,state_json) ON public_collector_schedule TO slacklogger_app;
GRANT UPDATE (state_json,updated_at) ON public_collector_schedule TO slacklogger_app;

-- Web・利用者登録・参加情報に共通の読み取り。
GRANT USAGE ON SCHEMA public TO slacklogger_web, slacklogger_directory, slacklogger_membership, slacklogger_avatar;
GRANT EXECUTE ON FUNCTION public.channel_kind_admitted(uuid,text) TO slacklogger_web, slacklogger_directory, slacklogger_membership;
GRANT SELECT ON public.private_channel_policies TO slacklogger_web, slacklogger_directory, slacklogger_membership;
GRANT SELECT ON principals, workspaces, channels, collection_targets, slack_users, slack_identity_links,
    browser_login_policies, sessions, memberships, membership_sync_state, workspace_directory_accounts,
    workspace_directory_state, workspace_directory_targets
    TO slacklogger_directory, slacklogger_membership;

-- Web（slacklogger_web）。
GRANT SELECT ON principals, workspaces, slack_users, slack_identity_links, browser_login_policies, sessions,
    channels, collection_targets, memberships, messages, files, file_objects, message_files,
    message_unresolved_files, message_reactions, jobs, embedding_models, embeddings, ingest_checkpoints,
    workspace_directory_state, workspace_directory_accounts
    TO slacklogger_web;
GRANT SELECT (workspace_id,slack_user_id,display_name,deleted,is_bot) ON legacy_user_profiles TO slacklogger_web;
GRANT INSERT (id,principal_id,token_digest,expires_at,slack_identity_link_id,browser_workspace_id,browser_generation)
    ON sessions TO slacklogger_web;
GRANT UPDATE (revoked_at) ON sessions TO slacklogger_web;

-- 利用者登録・参加情報の Slack 呼び出しの予算。
GRANT SELECT (workspace_id,source_team_id,method,next_allowed_at,blocked) ON slack_method_budget
    TO slacklogger_directory, slacklogger_membership, slacklogger_avatar;
GRANT INSERT (workspace_id,source_team_id,method,next_allowed_at) ON slack_method_budget
    TO slacklogger_directory, slacklogger_membership, slacklogger_avatar;
GRANT UPDATE (next_allowed_at,blocked) ON slack_method_budget
    TO slacklogger_directory, slacklogger_membership, slacklogger_avatar;

-- 利用者登録（slacklogger_directory）。
GRANT UPDATE (display_name) ON workspaces TO slacklogger_directory;
GRANT INSERT (workspace_id,channel_id,source_team_id,source_channel_id) ON workspace_directory_targets TO slacklogger_directory;
GRANT UPDATE (enabled,membership_auto_disabled_revision) ON workspace_directory_targets TO slacklogger_directory;
GRANT INSERT (workspace_id,channel_id,source_team_id,source_channel_id,active,observed_at,fresh_until,
    freshness_seconds,interval_seconds,membership_auto_disabled_revision,
    revision,account_evidence_complete,account_evidence_digest) ON workspace_directory_state TO slacklogger_directory;
GRANT UPDATE (active,observed_at,fresh_until,freshness_seconds,interval_seconds,membership_auto_disabled_revision,
    revision,account_evidence_complete,account_evidence_digest) ON workspace_directory_state TO slacklogger_directory;
GRANT INSERT (workspace_id,slack_user_id,source_team_id,identity_link_id,principal_id,eligible,observed_at,
    fresh_until,account_kind,directory_revision) ON workspace_directory_accounts TO slacklogger_directory;
GRANT UPDATE (identity_link_id,principal_id,eligible,observed_at,fresh_until,account_kind,directory_revision)
    ON workspace_directory_accounts TO slacklogger_directory;
GRANT SELECT ON workspace_directory_schedule TO slacklogger_directory;
GRANT INSERT (workspace_id,channel_id,source_team_id,source_channel_id,next_attempt_at) ON workspace_directory_schedule TO slacklogger_directory;
GRANT UPDATE (next_attempt_at,blocked) ON workspace_directory_schedule TO slacklogger_directory;
GRANT INSERT (id,display_name) ON principals TO slacklogger_directory;
GRANT INSERT (workspace_id,slack_user_id,display_name) ON slack_users TO slacklogger_directory;
GRANT INSERT (id,principal_id,workspace_id,slack_user_id,verified_at) ON slack_identity_links TO slacklogger_directory;
GRANT INSERT (slack_identity_link_id,enabled) ON browser_login_policies TO slacklogger_directory;
GRANT UPDATE (revoked_at) ON sessions TO slacklogger_directory;
GRANT UPDATE (state,checked_at,fresh_until,generation) ON memberships TO slacklogger_directory;
GRANT INSERT (workspace_id,channel_id,source_team_id,source_channel_id,scope_json,scope_digest,revision,
    freshness_seconds,interval_seconds,fence) ON membership_sync_state TO slacklogger_directory;
GRANT UPDATE (scope_json,scope_digest,revision,enabled,fence,run_id,observed_at,fresh_until,lease_expires_at,
    configured_at) ON membership_sync_state TO slacklogger_directory;

-- 参加情報（slacklogger_membership）。
GRANT INSERT (workspace_id,channel_id,slack_user_id,state,checked_at,fresh_until,generation,source) ON memberships TO slacklogger_membership;
GRANT UPDATE (state,checked_at,fresh_until,generation) ON memberships TO slacklogger_membership;
GRANT UPDATE (fence,run_id,observed_at,fresh_until,lease_expires_at,next_attempt_at,blocked,failure_count,
    last_failure_code,last_failure_at,last_completed_run_id,last_completed_revision,last_completed_scope_digest,
    last_completed_fence,last_completed_at,last_completed_observed_at,last_completed_fresh_until,
    last_completed_pages,last_completed_active,last_completed_inactive) ON membership_sync_state TO slacklogger_membership;

-- アイコン（slacklogger_avatar）。列単位の読み取りだけ。表全体の SELECT を付けると起動を拒否する。
GRANT SELECT (id,slack_team_id,state) ON workspaces TO slacklogger_avatar;
GRANT SELECT (workspace_id,id,slack_channel_id,collected,kind) ON channels TO slacklogger_avatar;
GRANT SELECT (workspace_id,channel_id,enabled) ON collection_targets TO slacklogger_avatar;
GRANT SELECT (workspace_id,slack_user_id,avatar_bytes,avatar_fetched_at,deleted,bot_id,avatar_retry_after) ON slack_users TO slacklogger_avatar;
GRANT SELECT (workspace_id,channel_id,author_slack_user_id,state,source_team_id,source_channel_id,source_ts,created_at) ON messages TO slacklogger_avatar;
GRANT SELECT (workspace_id,channel_id,source_ts) ON deletion_tombstones TO slacklogger_avatar;
GRANT UPDATE (avatar_content_type,avatar_bytes,avatar_fetched_at,avatar_retry_after) ON slack_users TO slacklogger_avatar;

COMMIT;
