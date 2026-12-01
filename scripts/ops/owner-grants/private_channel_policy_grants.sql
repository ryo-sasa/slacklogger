-- 所有者による権限付与（migration ではない。_sqlx_migrations には載せない）。
--
-- 対象: 0022（private_channel_policy）の判定関数 public.channel_kind_admitted(uuid, text)
-- と、非公開設定の表 public.private_channel_policies を、新しい部品の役が読めるようにする。
-- 付与するのは次の2つだけ。データ（行）は変えない。
--   1. EXECUTE ON FUNCTION public.channel_kind_admitted(uuid, text)
--   2. SELECT ON public.private_channel_policies
-- 付与先の役: slacklogger_trial_web（web）、slacklogger_team_directory（directory）、
--   slacklogger_trial_member（membership）。
-- 付与しない役: slacklogger_trial_avatar（avatars は c.kind = 'public' を直接使い、
--   この関数を呼ばない。crates/archive-adapters/src/avatars.rs）、
--   slacklogger_trial_manager（対応する常駐 unit が無い）。
--
-- 理由: 関数は SECURITY INVOKER（既定）のため、呼び出し元の役が EXECUTE と、
-- 関数の中で読む private_channel_policies の SELECT を必要とする。
-- 役名は migration に書かない（0021 と同じ方針）。所有者の明示 GRANT として審査後に適用する。
--
-- 実行（所有者 slacklogger_owner、接続先は運用の手順のとおり）:
--   確認のみ（最後に ROLLBACK）: psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 -f <このファイル>
--   適用（COMMIT）:             psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 -v apply=1 -f <このファイル>
-- lock_timeout は 5 秒。ロックが取れなければ何も変えずに中止する。

\set ON_ERROR_STOP on
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '30s';

-- 役の存在確認（無い役へ GRANT すると失敗するため、先に中止する）。
DO $$
DECLARE
    r text;
BEGIN
    FOREACH r IN ARRAY ARRAY['slacklogger_trial_web', 'slacklogger_team_directory', 'slacklogger_trial_member'] LOOP
        IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = r) THEN
            RAISE EXCEPTION 'required role is missing' USING ERRCODE = '42704';
        END IF;
    END LOOP;
END
$$;

GRANT EXECUTE ON FUNCTION public.channel_kind_admitted(uuid, text)
    TO slacklogger_trial_web, slacklogger_team_directory, slacklogger_trial_member;
GRANT SELECT ON public.private_channel_policies
    TO slacklogger_trial_web, slacklogger_team_directory, slacklogger_trial_member;

-- 適用後の確認。想定と違えば例外で中止し、COMMIT されない。
DO $$
DECLARE
    r text;
    n int := 0;
BEGIN
    FOREACH r IN ARRAY ARRAY['slacklogger_trial_web', 'slacklogger_team_directory', 'slacklogger_trial_member'] LOOP
        IF NOT (has_function_privilege(r, 'public.channel_kind_admitted(uuid,text)', 'EXECUTE')
                AND has_table_privilege(r, 'public.private_channel_policies', 'SELECT')) THEN
            RAISE EXCEPTION 'grant verification failed' USING ERRCODE = 'P0001';
        END IF;
        n := n + 1;
    END LOOP;
    IF has_function_privilege('slacklogger_trial_avatar', 'public.channel_kind_admitted(uuid,text)', 'EXECUTE')
       OR has_function_privilege('slacklogger_trial_manager', 'public.channel_kind_admitted(uuid,text)', 'EXECUTE') THEN
        RAISE EXCEPTION 'unexpected execute privilege' USING ERRCODE = 'P0001';
    END IF;
    RAISE NOTICE 'grant verification ok: roles=%', n;
END
$$;

\if :{?apply}
COMMIT;
\else
ROLLBACK;
\endif
