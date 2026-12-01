-- 収集の取りこぼし監査（読み取りのみ）。件数・時刻・ハッシュしか出さない。
-- 使い方（WSL、読み取り専用のロール。docs/ops/readonly-db-role.md。BEGIN READ ONLY の中で実行し、最後に ROLLBACK する）:
--   PGSERVICEFILE=~/.config/slacklogger/readonly/pg_service.conf psql service=slacklogger_readonly -X -q -v ON_ERROR_STOP=1 -f scripts/ops/collection_audit.sql
-- レーンの表記は、内部の channel_id（UUID の文字列）の SHA-256 の先頭 8 桁。Slack の ID・名前は出さない。
BEGIN READ ONLY;
SET LOCAL statement_timeout = '60s';

\echo '== 1. 観測の遅れ（now - scan_through）: レーン数 / 中央値[時間] / 90%点[時間] / 最大[日] / 7日超 / 30日超 / 90日線まで[日]'
WITH l AS (
  SELECT extract(epoch FROM clock_timestamp()) - split_part(state_json->'observation'->>'scan_through', '.', 1)::numeric AS lag
  FROM collector_channel_state
  WHERE (state_json->'observation'->>'scan_through') ~ '^[0-9]+'
)
SELECT count(*) AS lanes,
       round((percentile_cont(0.5) WITHIN GROUP (ORDER BY lag))::numeric / 3600, 1) AS median_h,
       round((percentile_cont(0.9) WITHIN GROUP (ORDER BY lag))::numeric / 3600, 1) AS p90_h,
       round(max(lag)::numeric / 86400, 1) AS max_days,
       count(*) FILTER (WHERE lag > 7 * 86400) AS over_7d,
       count(*) FILTER (WHERE lag > 30 * 86400) AS over_30d,
       round((90 * 86400 - max(lag))::numeric / 86400, 1) AS days_to_90d_line
FROM l;

\echo '== 2. 遅れ 2 日超のレーン: ラベル / scan_through(JST) / 遅れ[日] / 観測 blocked の理由（blocked でなければ -）'
SELECT left(encode(sha256(convert_to(c.channel_id::text, 'UTF8')), 'hex'), 8) AS lane,
       to_char(to_timestamp(split_part(c.state_json->'observation'->>'scan_through', '.', 1)::bigint) AT TIME ZONE 'Asia/Tokyo', 'MM-DD HH24:MI') AS scan_through_jst,
       round((extract(epoch FROM clock_timestamp()) - split_part(c.state_json->'observation'->>'scan_through', '.', 1)::numeric) / 86400, 1) AS lag_days,
       CASE WHEN b.blocked THEN coalesce(c.state_json->'observation'->>'blocked', 'unknown') ELSE '-' END AS observation_blocked_reason
FROM collector_channel_state c
LEFT JOIN LATERAL (
  SELECT (t->'observation'->>'blocked')::boolean AS blocked
  FROM public_collector_schedule s, jsonb_array_elements(s.state_json->'targets') t
  WHERE s.workspace_id = c.workspace_id AND t->>'channel_id' = c.channel_id::text
) b ON true
WHERE (c.state_json->'observation'->>'scan_through') ~ '^[0-9]+'
  AND extract(epoch FROM clock_timestamp()) - split_part(c.state_json->'observation'->>'scan_through', '.', 1)::numeric > 2 * 86400
ORDER BY 3 DESC;

\echo '== 3. 予定表: 取得途中(continuation) / 古い cutoff のまま待つ(blocked でない取得途中で 1 周期超。次の周期に取り直す) / 観測 blocked / 補完 blocked / 補完 complete'
SELECT count(*) FILTER (WHERE (t->'observation'->>'continuation')::boolean) AS continuation,
       count(*) FILTER (WHERE NOT (t->'observation'->>'blocked')::boolean
                          AND (t->'observation'->>'continuation')::boolean
                          AND (t->'observation'->>'cutoff') IS NOT NULL
                          AND (t->'observation'->>'cutoff')::bigint < (extract(epoch FROM clock_timestamp()) * 1000000)::bigint - 14400000000) AS stale_cutoff_waiting,
       count(*) FILTER (WHERE (t->'observation'->>'blocked')::boolean) AS observation_blocked,
       count(*) FILTER (WHERE (t->'backfill'->>'blocked')::boolean) AS backfill_blocked,
       count(*) FILTER (WHERE (t->'backfill'->>'complete')::boolean) AS backfill_complete
FROM public_collector_schedule s, jsonb_array_elements(s.state_json->'targets') t;

\echo '== 4. 週次の件数（投稿時刻ベース、直近 10 週）: 週 / 本文 / うち返信 / 投稿のあったレーン数。直近 200 件より前の親への返信は最大 48 時間後に数に入る'
SELECT to_char(date_trunc('week', created_at AT TIME ZONE 'Asia/Tokyo'), 'MM-DD') AS week,
       count(*) AS messages,
       count(*) FILTER (WHERE thread_root_ts IS NOT NULL) AS replies,
       count(DISTINCT channel_id) AS lanes
FROM messages
WHERE created_at >= date_trunc('week', now() AT TIME ZONE 'Asia/Tokyo') - interval '9 weeks'
GROUP BY 1 ORDER BY 1;

\echo '== 5. 直近 24 時間の取得量: 1 時間ごとの history/replies ページ数と records_seen'
SELECT to_char(date_trunc('hour', created_at AT TIME ZONE 'Asia/Tokyo'), 'MM-DD HH24') AS hour_jst,
       count(*) AS pages, sum(records_seen) AS records_seen, sum(records_held) AS records_held
FROM import_page_reports
WHERE created_at >= now() - interval '24 hours'
GROUP BY 1 ORDER BY 1;

\echo '== 6. ページの完全性（直近 30 日）: complete / partial / ページ数 / 保留レコード計 / 未解決添付ありページ数。partial は添付未取得が主因で本文の欠落ではない'
SELECT complete, partial, count(*) AS pages, sum(records_held) AS held, count(*) FILTER (WHERE attachments_unresolved > 0) AS with_unresolved_attachments
FROM import_page_reports
WHERE created_at >= now() - interval '30 days'
GROUP BY 1, 2 ORDER BY 1, 2;

\echo '== 7. 保留レコード（直近 30 日）: 理由別件数。unknown_subtype は本文として保存していない記録'
SELECT h.reason, count(*)
FROM import_held_records h JOIN import_page_reports r ON r.id = h.report_id
WHERE r.created_at >= now() - interval '30 days'
GROUP BY 1 ORDER BY 2 DESC;

\echo '== 8. 削除・空文字化の記録: deletion_tombstones / 本文なし(visible かつ body 空。本文の列を読めない接続では -) / placeholder(subtype tombstone)'
SELECT has_column_privilege('public.messages', 'body_text', 'SELECT') AS can_read_body \gset
\if :can_read_body
SELECT (SELECT count(*) FROM deletion_tombstones) AS deletion_tombstones,
       (SELECT count(*) FROM messages WHERE state = 'visible' AND body_text = '') AS blanked_visible,
       (SELECT count(*) FROM messages WHERE subtype = 'tombstone') AS placeholders;
\else
SELECT (SELECT count(*) FROM deletion_tombstones) AS deletion_tombstones,
       '-' AS blanked_visible,
       (SELECT count(*) FROM messages WHERE subtype = 'tombstone') AS placeholders;
\endif

ROLLBACK;
