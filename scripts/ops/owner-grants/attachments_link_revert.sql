-- 所有者による戻し（migration ではない）。link-unresolved の結果を画面から外す。
--
-- 外すもの: 未解決の行が残ったままの投稿と添付のひも付け（message_files）。
-- link-unresolved はこの形の組だけを作る。収集は、ひも付いた添付を未解決として
-- 保存しない。区分の列 availability は空に戻す。
-- 残るもの: files の行、添付の台帳と本体。画面は files の行をひも付けからしか
-- 読まないので表示されない。もう一度 link-unresolved を実行すると、ひも付けが戻る。
-- 適用の後に編集された投稿は、収集が未解決の行を外すので、ひも付けが残る。
--
-- 実行: 確認のみ（ROLLBACK）は -v apply を付けない。適用は -v apply=1。件数だけを出す。
--   psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 [-v apply=1] -f <このファイル>

\set ON_ERROR_STOP on
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '120s';

DO $$
DECLARE
    links bigint;
    labels bigint;
BEGIN
    DELETE FROM public.message_files mf
    USING public.files f, public.message_unresolved_files u
    WHERE f.id = mf.file_id AND u.message_id = mf.message_id
      AND u.slack_file_id = f.slack_file_id;
    GET DIAGNOSTICS links = ROW_COUNT;
    UPDATE public.message_unresolved_files SET availability = NULL
    WHERE availability IS NOT NULL;
    GET DIAGNOSTICS labels = ROW_COUNT;
    RAISE NOTICE 'link revert: links=% labels=%', links, labels;
END
$$;

\if :{?apply}
COMMIT;
\else
ROLLBACK;
\endif
