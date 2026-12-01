#!/usr/bin/env python3
"""SlackLogger の1コマンド診断（読み取り専用、標準ライブラリのみ）。

NixOS から実行する。次の順に状態を読み、各項目を OK / WARN / FAIL / UNKNOWN で出す。
  Windows（slacklogger-win）: WSL の起動、Keepalive タスクと、Watchdog の記録または Keepalive のループ
    - Keepalive と Watchdog の両方がある構成: Watchdog の最終記録の新しさを見る
    - Watchdog が無い構成（Keepalive のみ）: タスクの State=Running、keepalive-loop.ps1 の PowerShell、
      その子の wsl.exe を見る。keepalive-loop.log の最後の "run exit" が直近 10 分以内なら WARN
  WSL（slacklogger-wsl）: linger、system unit 4本、directory などの unit 5本（user か system）、利用者の分離、
    容量監視、web・トンネル
  DB（読み取り専用のロール slacklogger_readonly だけ）: 接続の確認、収集許可（admission）の残り時間、
    参加情報（membership）と利用者登録（directory）の鮮度。接続の設定が無いか使えなければ DB の項目は「不明」
  collector: 最新ラウンドの時刻（unit の停止と、45 分を超える無音だけを見る）、turn の成否（最後の成功からの
    経過と、その間の失敗の回数）、観測レーンの blocked（理由別）、補完の blocked / 連続失敗 / backfill の件数、
    観測の遅れと 90 日線
  自動登録: 新チャンネルの自動登録 timer と直近の実行結果
  オリジナルの絵文字: 毎日の取得の timer と直近の実行の結果、保存した一覧の更新の新しさ（ファイルの更新日時だけを見る）
  公開URL: / と /api/v1/me、資源ログ（~/resource-log）の最終追記
  時計: WSL の時刻と NixOS の時刻の差（30 秒超で WARN）
  自動更新: WSL の unattended-upgrades の直近の時刻と件数（apt の履歴）、/var/run/reboot-required（あれば WARN）
  バックアップ: NixOS にある暗号化ダンプの新しさ（名前と更新日時だけを見る）
  添付: NixOS の日次取得（slack-attachment-db-refresh）の最後の成功の新しさ（user journal の systemd の行だけを見る）、
    暗号化保存の送り・写し・週次の照合の timer の最後の成功と失敗の回数、置き場の空き。DB では台帳の保留の理由と読み戻しの古さ
  添付の写し: 07PC への暗号化した写し（毎日）と、その照合（毎週）の最後の結果と、最後の成功の新しさ（同じく
    NixOS の user journal の systemd の行だけを見る。07PC には接続しない）

状態を変えるコマンドは含まない。DB は BEGIN READ ONLY の中で件数と時刻だけを取る。
秘密値・接続文字列・チャンネル名・ID・本文は表示しない。
接続に失敗した項目は UNKNOWN として続行する。

終了コード: 0=全OK、1=WARN（UNKNOWN を含む）、2=FAIL。
使い方:
  python3 -B scripts/ops/slacklogger_health.py
  python3 -B scripts/ops/slacklogger_health.py --json
  python3 -B scripts/ops/slacklogger_health.py --only db.admission --only collector
  python3 -B scripts/ops/slacklogger_health.py --win-host pc07 --wsl-host slacklogger07-wsl   # 接続先を変える

接続先の既定は slacklogger-win（Windows）と slacklogger-wsl（WSL）。--win-host / --wsl-host で
~/.ssh/config の別名に変えられる。変えたときは、出力の「次:」のコマンドにも同じ引数を付ける。
"""
from __future__ import annotations

import argparse
import base64
import datetime
import json
import os
import re
import shutil
import subprocess
import sys
import time
import unicodedata
from dataclasses import dataclass
from typing import Any, Callable, Optional

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from slacklogger_ops_common import (  # noqa: E402
    ATTACHMENT_STORE_DIR,
    ATTACHMENT_STORE_WARN_BYTES,
    C_FLOOR_BYTES,
    C_WARN_BYTES,
    CAPACITY_FALLBACK_LIMITS_MIB,
    CAPACITY_LIMIT_WARN_PERCENT,
    COLLECTOR_UNIT,
    FAIL,
    HOST_WIN,
    HOST_WSL,
    KEEPALIVE_TASK,
    OK,
    PUBLIC_URL,
    RESOURCE_LOG_GLOB,
    SYSTEM_UNITS,
    UNKNOWN,
    USER_UNITS,
    WARN,
    WATCHDOG_TASK,
    WSL_DISTRO,
    Check,
    Proc,
    Runner,
    bash_command,
    exit_code_for,
    host_arg,
    jst_now_iso,
    parse_collector_summary,
    parse_db_rows,
    parse_kv_lines,
    parse_watchdog_tail,
    redact,
    run_ssh,
    ssh_category,
    to_float,
    to_int,
    wsl_running_has,
)

CMD_WSL_LIST = "wsl.exe --list --running"
CMD_KEEPALIVE_QUERY = 'schtasks /query /tn "%s"' % KEEPALIVE_TASK
CMD_WATCHDOG_QUERY = 'schtasks /query /tn "%s"' % WATCHDOG_TASK
CMD_WATCHDOG_LOG = (
    "powershell -NoProfile -Command \"Get-Content -Tail 1 "
    "(Join-Path $env:USERPROFILE 'slacklogger-ops\\wsl-watchdog.log')\""
)

# Keepalive のループの確認（読み取りのみ。Windows の既定シェルは cmd なので、引用の事故を避けて
# -EncodedCommand で渡す）。出力は key=value の行だけ。PID・利用者名・SID・コマンドライン全文は出さない。
#   keepalive.state          タスクの State（Running / Ready / Disabled など）
#   keepalive.loops          CommandLine に keepalive-loop.ps1 を含む PowerShell の数（この確認自身は除く）
#   keepalive.wsl_children   そのループの直下にある wsl.exe（-d Ubuntu-24.04）の数
#   keepalive.loop_age_s     最も古いループの起動からの秒
#   keepalive.last_exit_*    keepalive-loop.log の末尾 300 行のうち、最後の "run exit" の経過秒・コード・稼働秒
#   keepalive.restarts       最後の "run start restarts=N" の N
# 経過秒は Windows 機の時計で計算する（NixOS との時差・時計のずれの影響を受けない）。
KEEPALIVE_PROBE_PS = r"""
$ErrorActionPreference='SilentlyContinue';$ProgressPreference='SilentlyContinue'
$t=Get-ScheduledTask -TaskPath '\' -TaskName 'SlackLogger-WSL-Keepalive'
'keepalive.state='+$t.State
$p=@(Get-CimInstance Win32_Process -Filter "Name='powershell.exe' OR Name='pwsh.exe' OR Name='wsl.exe'")
$l=@($p|Where-Object{$_.Name -ne 'wsl.exe' -and $_.ProcessId -ne $PID -and ([string]$_.CommandLine) -like '*keepalive-loop.ps1*'})
$i=@($l|ForEach-Object{$_.ProcessId})
$k=@($p|Where-Object{$_.Name -eq 'wsl.exe' -and ($i -contains $_.ParentProcessId) -and ([string]$_.CommandLine) -like '*-d Ubuntu-24.04*'})
'keepalive.loops='+$l.Count
'keepalive.wsl_children='+$k.Count
if($l.Count -gt 0){'keepalive.loop_age_s='+[int]((Get-Date)-($l|Sort-Object CreationDate|Select-Object -First 1).CreationDate).TotalSeconds}
$f=Join-Path $env:USERPROFILE 'slacklogger-ops\keepalive-loop.log'
'keepalive.log='+(Test-Path -LiteralPath $f)
foreach($x in @(Get-Content -LiteralPath $f -Tail 300)){
if($x -match '^(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}) run exit code=(\S+) elapsed=(\d+)s'){$a=$matches[1];$c=$matches[2];$s=$matches[3]}
elseif($x -match '^\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2} run start restarts=(\d+)'){$r=$matches[1]}}
if($a){'keepalive.last_exit_age_s='+[int]((Get-Date)-[datetime]::ParseExact($a,'yyyy-MM-dd HH:mm:ss',[Globalization.CultureInfo]::InvariantCulture)).TotalSeconds
'keepalive.last_exit_code='+$c
'keepalive.last_exit_elapsed_s='+$s}
if($r){'keepalive.restarts='+$r}
"""


def ps_encoded_command(script: str) -> str:
    """PowerShell のスクリプトを、cmd 経由の ssh で安全に渡せる1つのコマンドにする。"""
    encoded = base64.b64encode(script.encode("utf-16-le")).decode("ascii")
    return "powershell -NoProfile -NonInteractive -EncodedCommand " + encoded


CMD_KEEPALIVE_PROBE = ps_encoded_command(KEEPALIVE_PROBE_PS)

RECOVER = "python3 -B scripts/ops/slacklogger_recover.py"
HEALTH = "python3 -B scripts/ops/slacklogger_health.py"
APPROVAL_ARG = '--i-have-user-approval "<利用者の回答の文言をそのまま>"'

SQL_ADMISSION = (
    "SELECT count(*), count(*) FILTER (WHERE ordinary_public AND collector_member), "
    "round(extract(epoch FROM min(fresh_until) - clock_timestamp()) / 3600.0, 2), "
    "count(*) FILTER (WHERE fresh_until <= clock_timestamp()) "
    "FROM public_collection_target_admissions"
)
SQL_LANES = (
    "SELECT count(*) FILTER (WHERE (t->'observation'->>'blocked')::boolean), "
    "count(*) FILTER (WHERE (t->'backfill'->>'blocked')::boolean), "
    "count(*) FILTER (WHERE (t->'observation'->>'failures')::int > 0), "
    "count(*) FILTER (WHERE (t->'backfill'->>'complete')::boolean), count(*) "
    "FROM public_collector_schedule s, jsonb_array_elements(s.state_json->'targets') t"
)
SQL_MEMBERSHIP_SYNC = (
    "SELECT count(*), count(*) FILTER (WHERE last_completed_fresh_until <= clock_timestamp()), "
    "round(extract(epoch FROM min(last_completed_fresh_until) - clock_timestamp()) / 3600.0, 2) "
    "FROM membership_sync_state"
)
SQL_MEMBERSHIP_ACTIVE = (
    "SELECT count(*), count(*) FILTER (WHERE fresh_until <= clock_timestamp()), "
    "round(extract(epoch FROM min(fresh_until) - clock_timestamp()) / 3600.0, 2) "
    "FROM memberships WHERE state = 'active'"
)

# WSL 内で1回の ssh にまとめて読む。出力は key=value と db.<tag>|... の行だけ。
# 接続文字列は変数に入れるだけで、表示しない。
WSL_SNAPSHOT_SH = r"""
export XDG_RUNTIME_DIR="/run/user/$(id -u)"
echo "now_epoch=$(date +%s)"
echo "linger=$(loginctl show-user slackdev -p Linger --value 2>/dev/null)"
for u in slacklogger-k22-bao slacklogger-k22-postgres slacklogger-k22-capacity slacklogger-k22-public-collector; do
  echo "sys.$u.active=$(systemctl is-active "$u" 2>/dev/null)"
  echo "sys.$u.nrestarts=$(systemctl show -p NRestarts --value "$u" 2>/dev/null)"
done
# 利用者を分けた後（docs/ops/os-users.md）は同じ名前の system unit。system unit のファイルがあればそちらを見る。
for u in slacklogger-team-directory slacklogger-team-membership slacklogger-trial-avatars slacklogger-trial-web-team slacklogger-trial-tunnel; do
  if [ -f "/etc/systemd/system/$u.service" ]; then scope=system; dir=/etc/systemd/system; sc="systemctl"
  else scope=user; dir="$HOME/.config/systemd/user"; sc="systemctl --user"; fi
  echo "usr.$u.scope=$scope"
  if [ -f "$dir/$u.service" ]; then echo "usr.$u.unitfile=yes"; else echo "usr.$u.unitfile=no"; fi
  echo "usr.$u.active=$($sc is-active "$u" 2>/dev/null)"
  echo "usr.$u.enabled=$($sc is-enabled "$u" 2>/dev/null)"
  echo "usr.$u.nrestarts=$($sc show -p NRestarts --value "$u" 2>/dev/null)"
  tr_=$($sc show -p Transient --value "$u" 2>/dev/null)
  fp=$($sc show -p FragmentPath --value "$u" 2>/dev/null)
  if [ "$tr_" = "yes" ]; then src=transient
  elif [ -z "$fp" ]; then src=none
  else
    case "$fp" in
      "$dir"/*) src=persistent;;
      *) src=other;;
    esac
  fi
  echo "usr.$u.source=$src"
done
# 利用者の分離。切り替えの後だけ、各プロセスの利用者、interop の停止、Windows のドライブの権限を読む。
if [ -f /etc/slacklogger/auto-register.json ]; then
  echo "osu.switched=yes"
  mismatch=""
  for pair in slacklogger-k22-postgres:slacklogger_pg slacklogger-k22-public-collector:slacklogger_collector slacklogger-team-directory:slacklogger_directory slacklogger-team-membership:slacklogger_membership slacklogger-trial-avatars:slacklogger_avatars slacklogger-trial-web-team:slacklogger_web slacklogger-trial-tunnel:slacklogger_tunnel; do
    u=${pair%:*}
    pid=$(systemctl show -p MainPID --value "$u" 2>/dev/null)
    user=""
    if [ "${pid:-0}" -gt 0 ] 2>/dev/null; then user=$(ps -o user:32= -p "$pid" 2>/dev/null | tr -d ' '); fi
    if [ "$user" != "${pair#*:}" ]; then mismatch="$mismatch ${u#slacklogger-}"; fi
  done
  echo "osu.mismatch=${mismatch# }"
  echo "osu.interop=$(awk '/^\[/{s=tolower($0)} s=="[interop]" && tolower($0) ~ /^[ \t]*enabled[ \t]*=/ {v=tolower($0); sub(/^[^=]*=[ \t]*/, "", v); sub(/[ \t]*$/, "", v)} END{print (v=="false" ? "disabled" : "enabled")}' /etc/wsl.conf 2>/dev/null)"
  echo "osu.mnt_c=$(stat -c %a /mnt/c 2>/dev/null)"
else
  echo "osu.switched=no"
fi
python3 - <<'PY'
import json
try:
    d = json.load(open("/srv/slacklogger/k22/evidence/capacity-monitor.safe.json"))
    print("cap.c_free_bytes=%s" % d.get("c_free_bytes"))
    print("cap.stop=%s" % ("present" if d.get("stop_reason") else "none"))
    print("cap.observed_unix=%s" % d.get("observed_unix"))
    print("cap.pg_bytes=%s" % d.get("production_pg_bytes"))
    print("cap.aggregate_bytes=%s" % d.get("aggregate_bytes"))
except Exception:
    print("cap.error=unreadable")
PY
# 容量監視の台本の上限と更新時刻、監視の起動時刻。監視は起動した時の台本の値を使う。
python3 - <<'PY'
import os, re
path = "/usr/local/libexec/slacklogger/capacity-monitor-v2.py"
try:
    with open(path) as f:
        src = f.read()
    for name, key in (("pg", "production_pg_bytes"), ("aggregate", "aggregate_bytes")):
        found = re.findall(r"r\['%s'\]>(\d+)\*1048576" % key, src)
        if len(found) == 1:
            print("cap.limit_%s_mib=%s" % (name, found[0]))
    print("cap.script_mtime=%d" % os.stat(path).st_mtime)
except Exception:
    print("cap.limit_error=unreadable")
PY
echo "cap.started=$(systemctl show -p ActiveEnterTimestamp --value --timestamp=unix slacklogger-k22-capacity 2>/dev/null | sed 's/^@//')"
store=/srv/slacklogger/attachments
if [ -d "$store" ]; then
  if out=$(timeout 60 du -sxB1 "$store" 2>/dev/null); then echo "attstore.bytes=$(printf '%s' "$out" | cut -f1)"
  else echo "attstore.state=unreadable"; fi
else
  echo "attstore.state=absent"
fi
line=$(journalctl -u slacklogger-k22-public-collector -n 300 -o short-unix --no-pager 2>/dev/null | grep 'slack-collect-public: round=' | tail -n 1)
if [ -n "$line" ]; then
  echo "collector.epoch=$(printf '%s' "$line" | cut -d' ' -f1 | cut -d. -f1)"
  echo "collector.summary=$(printf '%s' "$line" | sed -E 's/^.*slack-collect-public: round=/round=/')"
else
  echo "collector.epoch="
  echo "collector.summary="
fi
# turn の成否（collector.turns 用）。直近 3 時間のラウンド要約行から、時刻と件数の欄だけを取り出す。
# 要約行は turn が 1 件以上あったラウンドだけに出る。チャンネル ID・名前・本文は含まれない。
echo "collector.started=$(systemctl show -p ActiveEnterTimestamp --value --timestamp=unix slacklogger-k22-public-collector 2>/dev/null | sed 's/^@//')"
journalctl -u slacklogger-k22-public-collector --since '-3 hours' -o short-unix --no-pager 2>/dev/null | grep 'slack-collect-public: round=' | tail -n 600 | awk '{
  split($1, e, "."); split("", v)
  for (i = 2; i <= NF; i++) { n = index($i, "="); if (n > 1) v[substr($i, 1, n - 1)] = substr($i, n + 1) }
  print "turn|" e[1] "|" v["turns"] "|" v["observed"] "|" v["backfills"] "|" v["not_due"] "|" v["pending"] "|" v["blocked"] "|" v["failed"]
}'
echo "turn.end=1"
echo "web.local=$(curl -s -o /dev/null -m 5 -w '%{http_code}' http://127.0.0.1:8086/ 2>/dev/null)"
echo "tunnel.ready=$(curl -s -o /dev/null -m 5 -w '%{http_code}' http://127.0.0.1:20641/ready 2>/dev/null)"
rf=$(ls -t /home/slackdev/resource-log/logs/resource-*.log 2>/dev/null | head -n 1)
if [ -n "$rf" ]; then
  echo "resource.mtime=$(stat -c %Y "$rf")"
  echo "resource.ts=$(tail -n 1 "$rf" | sed -n 's/^ts=\([^ ]*\).*/\1/p')"
else
  echo "resource.mtime="
  echo "resource.ts="
fi
# ---- DB ここから ----
# DB は読み取り専用のロール slacklogger_readonly だけで読む（docs/ops/readonly-db-role.md）。接続先は秘密を含まない
# サービスの設定ファイル。UNIX ソケットで接続し、パスワードは無い。設定が無い・接続できない・ロールが違うときは
# 何も読まずに rc=no_readonly を出す（DB の項目は「不明」になる）。書ける接続は使わない。
RO_SERVICE="$HOME/.config/slacklogger/readonly/pg_service.conf"
ro_psql() {
  PGSERVICEFILE="$RO_SERVICE" PGCONNECT_TIMEOUT=10 timeout 40 psql service=slacklogger_readonly -X -q -w -t -A -F'|' -v ON_ERROR_STOP=1 -c "BEGIN READ ONLY; $1; COMMIT;" 2>/dev/null
}
# 接続の確認: 自分が slacklogger_readonly か / 管理の属性か所属があるか / 書き込み・作成の権限の件数 /
# default_transaction_read_only。最初の 2 つが想定どおりのときだけ、下の問い合わせを流す。
ro_ok=no
if [ ! -f "$RO_SERVICE" ]; then
  echo "db.ro.rc=missing"
else
  ro_row=$(ro_psql "SELECT current_user = 'slacklogger_readonly' AND session_user = 'slacklogger_readonly', r.rolsuper OR r.rolcreaterole OR r.rolcreatedb OR r.rolreplication OR r.rolbypassrls OR EXISTS (SELECT 1 FROM pg_auth_members m WHERE m.member = r.oid), (SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND c.relkind IN ('r', 'p', 'v', 'm', 'f') AND (has_table_privilege(c.oid, 'INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER') OR has_any_column_privilege(c.oid, 'INSERT,UPDATE,REFERENCES'))) + (SELECT count(*) FROM pg_namespace WHERE nspname !~ '^pg_' AND has_schema_privilege(oid, 'CREATE')) + has_database_privilege(current_database(), 'CREATE')::int + has_database_privilege(current_database(), 'TEMPORARY')::int, current_setting('default_transaction_read_only') FROM pg_roles r WHERE r.rolname = current_user")
  ro_rc=$?
  echo "db.ro.rc=$ro_rc"
  if [ "$ro_rc" = "0" ] && [ -n "$ro_row" ]; then
    echo "db.ro|$ro_row"
    case "$ro_row" in 't|f|'*) ro_ok=yes;; esac
  fi
fi
dbq() {
  local tag="$1" sql out rc
  sql=$(cat)
  if [ "$ro_ok" != "yes" ]; then echo "db.$tag.rc=no_readonly"; return; fi
  out=$(ro_psql "$sql")
  rc=$?
  echo "db.$tag.rc=$rc"
  if [ -n "$out" ]; then printf '%s\n' "$out" | sed "s/^/db.$tag|/"; fi
}
dbq adm <<'SQL'
SELECT count(*), count(*) FILTER (WHERE ordinary_public AND collector_member), round(extract(epoch FROM min(fresh_until) - clock_timestamp()) / 3600.0, 2), count(*) FILTER (WHERE fresh_until <= clock_timestamp()) FROM public_collection_target_admissions
SQL
dbq lanes <<'SQL'
SELECT count(*) FILTER (WHERE (t->'observation'->>'blocked')::boolean), count(*) FILTER (WHERE (t->'backfill'->>'blocked')::boolean), count(*) FILTER (WHERE (t->'observation'->>'failures')::int > 0), count(*) FILTER (WHERE (t->'backfill'->>'complete')::boolean), count(*) FROM public_collector_schedule s, jsonb_array_elements(s.state_json->'targets') t
SQL
dbq msync <<'SQL'
SELECT count(*), count(*) FILTER (WHERE last_completed_fresh_until <= clock_timestamp()), round(extract(epoch FROM min(last_completed_fresh_until) - clock_timestamp()) / 3600.0, 2) FROM membership_sync_state
SQL
dbq mact <<'SQL'
SELECT count(*), count(*) FILTER (WHERE fresh_until <= clock_timestamp()), round(extract(epoch FROM min(fresh_until) - clock_timestamp()) / 3600.0, 2) FROM memberships WHERE state = 'active'
SQL
dbq dir <<'SQL'
SELECT (SELECT count(*) FROM workspace_directory_state WHERE enabled), (SELECT count(*) FROM workspace_directory_state WHERE enabled AND fresh_until <= clock_timestamp()), (SELECT round(extract(epoch FROM min(fresh_until) - clock_timestamp()) / 3600.0, 2) FROM workspace_directory_state WHERE enabled), (SELECT count(*) FROM workspace_directory_accounts WHERE eligible), (SELECT count(*) FROM workspace_directory_accounts WHERE eligible AND fresh_until <= clock_timestamp()), (SELECT round(extract(epoch FROM min(fresh_until) - clock_timestamp()) / 3600.0, 2) FROM workspace_directory_accounts WHERE eligible)
SQL
dbq lag <<'SQL'
WITH l AS (SELECT extract(epoch FROM clock_timestamp()) - split_part(state_json->'observation'->>'scan_through','.',1)::numeric AS lag FROM collector_channel_state WHERE (state_json->'observation'->>'scan_through') ~ '^[0-9]+') SELECT count(*), round((percentile_cont(0.5) WITHIN GROUP (ORDER BY lag))::numeric / 3600, 1), round(max(lag)::numeric / 86400, 1), count(*) FILTER (WHERE lag > 7 * 86400), count(*) FILTER (WHERE lag > 30 * 86400), round((90 * 86400 - max(lag))::numeric / 86400, 1) FROM l
SQL
dbq sched <<'SQL'
SELECT count(*) FILTER (WHERE (t->'observation'->>'continuation')::boolean), count(*) FILTER (WHERE NOT (t->'observation'->>'blocked')::boolean AND (t->'observation'->>'continuation')::boolean AND (t->'observation'->>'cutoff') IS NOT NULL AND (t->'observation'->>'cutoff')::bigint < (extract(epoch FROM clock_timestamp()) * 1000000)::bigint - 14400000000), count(*) FILTER (WHERE (t->'observation'->>'blocked')::boolean) FROM public_collector_schedule s, jsonb_array_elements(s.state_json->'targets') t
SQL
dbq obsblk <<'SQL'
SELECT coalesce(c.state_json->'observation'->>'blocked', 'unknown'), count(*), round(max(CASE WHEN (c.state_json->'observation'->>'scan_through') ~ '^[0-9]+' THEN extract(epoch FROM clock_timestamp()) - split_part(c.state_json->'observation'->>'scan_through', '.', 1)::numeric END) / 86400, 1) FROM public_collector_schedule s CROSS JOIN LATERAL jsonb_array_elements(s.state_json->'targets') t LEFT JOIN collector_channel_state c ON c.channel_id::text = t->>'channel_id' AND c.workspace_id = s.workspace_id WHERE (t->'observation'->>'blocked')::boolean GROUP BY 1 ORDER BY 2 DESC, 1
SQL
dbq retire <<'SQL'
SELECT count(*), count(DISTINCT r.file_id) FILTER (WHERE f.state <> 'ready') FROM file_object_retirements r JOIN files f ON f.id = r.file_id
SQL
# 添付の台帳は migration 0024 の後だけある。表があるときだけ数える。
ledger=$(dbq ledgerp <<'SQL'
SELECT count(*) FROM pg_catalog.pg_class WHERE oid = to_regclass('public.file_objects')
SQL
)
printf '%s\n' "$ledger"
if printf '%s\n' "$ledger" | grep -qx 'db.ledgerp|1'; then
dbq ledger <<'SQL'
SELECT count(*) FILTER (WHERE hold_reason IS NULL), count(*) FILTER (WHERE hold_reason = 'no_file_row'), count(*) FILTER (WHERE hold_reason = 'unresolved'), count(*) FILTER (WHERE hold_reason = 'not_ready'), count(*) FILTER (WHERE hold_reason = 'quarantined'), count(*) FILTER (WHERE hold_reason IN ('superseded', 'manifest')), count(*) FILTER (WHERE verified_at IS NULL), round(extract(epoch FROM clock_timestamp() - min(verified_at)) / 86400, 1), (SELECT count(*) FROM files f WHERE f.state <> 'purged' AND f.size_bytes IS NOT NULL AND EXISTS (SELECT 1 FROM file_objects o WHERE o.workspace_id = f.workspace_id AND o.slack_file_id = f.slack_file_id AND o.origin = 'fetched' AND o.hold_reason IS NULL) AND NOT EXISTS (SELECT 1 FROM file_objects o WHERE o.workspace_id = f.workspace_id AND o.slack_file_id = f.slack_file_id AND o.origin = 'fetched' AND o.content_bytes = f.size_bytes)) FROM file_objects
SQL
fi
# ---- DB ここまで ----
echo "autoreg.timer=$(systemctl --user is-active slacklogger-auto-register.timer 2>/dev/null)"
echo "autoreg.enabled=$(systemctl --user is-enabled slacklogger-auto-register.timer 2>/dev/null)"
python3 - <<'PY'
import datetime
import json
try:
    d = json.load(open("/home/slackdev/auto-register/status/last.json"))
    print("autoreg.result=%s" % d.get("result"))
    print("autoreg.exit=%s" % d.get("exit"))
    ts = d.get("finished_at")
    if ts:
        t = datetime.datetime.strptime(ts, "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=datetime.timezone.utc)
        print("autoreg.finished_epoch=%d" % int(t.timestamp()))
except Exception:
    print("autoreg.result=unreadable")
PY
echo "emoji.timer=$(systemctl --user is-active slacklogger-custom-emoji.timer 2>/dev/null)"
echo "emoji.enabled=$(systemctl --user is-enabled slacklogger-custom-emoji.timer 2>/dev/null)"
echo "emoji.result=$(systemctl --user show slacklogger-custom-emoji.service -p Result --value 2>/dev/null)"
# 一覧のパスはワークスペースの UUID を含むので、更新日時だけを出す。
echo "emoji.index_mtime=$(stat -c %Y /home/slackdev/.config/slacklogger/team-web/custom-emoji/*/index.json 2>/dev/null | sort -n | head -n 1)"
# ---- 自動更新 ここから ----
# unattended-upgrades の記録。root を使わず、apt の履歴（0644）と /var/run/reboot-required の有無を読む。
echo "upd.timer=$(systemctl is-active apt-daily-upgrade.timer 2>/dev/null)"
rr="${SL_REBOOT_REQUIRED:-/var/run/reboot-required}"
if [ -e "$rr" ]; then
  echo "upd.reboot=yes"
  echo "upd.reboot_pkgs=$(sort -u "$rr.pkgs" 2>/dev/null | grep -c .)"
else
  echo "upd.reboot=no"
fi
# 出すのは、自動更新の 1 回ごとの開始時刻・パッケージの件数・エラーの有無だけ。
python3 - <<'PY'
import gzip, os, re, time
base = os.environ.get("SL_APT_LOG_DIR", "/var/log/apt")
since = time.time() - 35 * 86400
readable, failed = 0, False
for name in ("history.log.1.gz", "history.log"):
    try:
        with (gzip.open if name.endswith(".gz") else open)(os.path.join(base, name), "rt", encoding="utf-8",
                                                           errors="replace") as fh:
            text = fh.read()
    except FileNotFoundError:
        continue
    except Exception:
        failed = True
        continue
    readable += 1
    for block in re.split(r"\n\s*\n", text):
        fields = dict(line.split(": ", 1) for line in block.splitlines() if ": " in line)
        if "unattended-upgrade" not in fields.get("Commandline", ""):
            continue
        try:
            started = " ".join(fields["Start-Date"].split())
            epoch = int(time.mktime(time.strptime(started, "%Y-%m-%d %H:%M:%S")))
        except (KeyError, ValueError, OverflowError):
            continue
        if epoch < since:
            continue
        count = sum(len(re.findall(r"\([^()]*\)", fields.get(k, "")))
                    for k in ("Install", "Upgrade", "Remove", "Purge", "Downgrade", "Reinstall"))
        print("upd|%d|%d|%d" % (epoch, count, 1 if "Error" in fields else 0))
print("upd.history=%s" % ("ok" if readable and not failed else "unreadable"))
PY
# ---- 自動更新 ここまで ----
echo "now_epoch_end=$(date +%s)"
"""

# NixOS 上のバックアップ（暗号化ダンプ）。名前のパターンだけを持ち、中身は読まない。
BACKUP_GLOB = "~/slacklogger-backup-*/*.pgdump.age"
BACKUP_WARN_DAYS = 7.0
BACKUP_FAIL_DAYS = 30.0
LAG_WARN_DAYS = 7.0
LAG_FAIL_DAYS = 30.0
LAG_MEDIAN_WARN_H = 4.0
LINE_WARN_DAYS = 30.0
LINE_FAIL_DAYS = 20.0
AUTOREG_AGE_WARN_S = 3600.0

_SYS_SHORT = {
    "slacklogger-k22-bao": "bao",
    "slacklogger-k22-postgres": "postgres",
    "slacklogger-k22-capacity": "capacity",
    "slacklogger-k22-public-collector": "collector",
}


# ---------------------------------------------------------------------------
# 判定（純粋関数。テストで境界を確認する）
# ---------------------------------------------------------------------------

ADMISSION_WARN_HOURS = (72.0, 24.0, 6.0)
MEMBERSHIP_WARN_HOURS = 12.0
# 利用者登録（directory）は周期 6 時間・有効 96 時間（docs/slack-login.md）なので、正常時の残りは 90〜96 時間。
# 残り 72 時間以下は最後の成功から 24 時間以上（4 回分の周期）、24 時間以下は 72 時間以上たっている。
# 期限が切れると新規ログインとセッションの検証が止まる（fail-closed）。unit は active のまま更新だけが
# 失敗し続けることがあり、出力も残らないため、残り時間で見る。
DIRECTORY_WARN_HOURS = 72.0
DIRECTORY_FAIL_HOURS = 24.0
# collector.round の WARN（経過時間）。根拠は collector_level の上のコメントを参照。
COLLECTOR_WARN_S = 2700.0
# 添付の日次取得（slack-attachment-db-refresh.timer）。毎日 05 時台に起動し、実行は約 3 分、上限 6 時間。
# 正常時の「最後の成功からの経過」は 1 日前後（最長で約 1 日と 6 時間）。2 日超は 1 回以上の取りこぼし、
# 4 日超は 3 回以上の取りこぼし。Slack の無料プランは 90 日を過ぎた添付を返さないので期限までは余裕があるが、
# 気づかないまま日が過ぎないように、4 日で FAIL にして人が見る。
ATTACH_WARN_DAYS = 2.0
ATTACH_FAIL_DAYS = 4.0
ATTACH_UNIT = "slack-attachment-db-refresh"
ATTACH_JOURNAL_DAYS = 14
# 暗号化保存の送り・写し・週次の照合（NixOS の user timer）。(項目, 名前, unit, WARN の日数, FAIL の日数)。
# 毎日の 2 本は日次の取得と同じ 2 日と 4 日。週次の照合は、1 回の取りこぼしで WARN、2 回で FAIL。
ATTACH_SYNC_UNITS = (
    ("attachments.send", "添付の送りと取り込み（NixOS）", "slacklogger-attachments-send", 2.0, 4.0),
    ("attachments.store_copy", "暗号化保存の写し（NixOS）", "slacklogger-attachments-copy", 2.0, 4.0),
    ("attachments.store_verify", "暗号化保存の週次の照合（NixOS）", "slacklogger-attachments-copy-verify", 8.0, 15.0),
)
ATTACH_SYNC_JOURNAL_DAYS = 30
ATTACH_FAILURE_DAYS = 14
# 週次の照合が 07PC の全行を読み戻すので、15 日を超える行があれば 2 回続けて照合できていない。
LEDGER_VERIFY_WARN_DAYS = 15.0
# NixOS の添付の置き場の空き。取得（fetcher.py の --disk-min-gib の既定）は 50 GiB を下回ると止まる。
ATTACH_DISK_WARN_GIB = 60.0
ATTACH_DISK_FAIL_GIB = 50.0
# 時計。WSL の時刻（journal・DB の期限・収集の経過の計算に使う）と NixOS の時刻の差。30 秒で WARN（利用者の指定）。
# 5 分超は FAIL（期限・署名の検証が互いにずれて失敗し始める一般的な許容の上限）。
CLOCK_WARN_S = 30.0
CLOCK_FAIL_S = 300.0
# 自動更新（unattended-upgrades）。エラーは直近 7 日の分で WARN にする。
UPDATES_RECENT_DAYS = 7
UPDATES_LOOKBACK_DAYS = 35
CAPACITY_AGE_WARN_S = 600.0
WATCHDOG_AGE_WARN_S = 900.0
KEEPALIVE_EXIT_WARN_S = 600.0
RESOURCE_AGE_WARN_S = 300.0
# 絵文字の取得は毎日 1 回。
EMOJI_AGE_WARN_S = 30 * 3600.0

_KEEPALIVE_STATE_RE = re.compile(r"^[A-Za-z]{1,16}$")
_EXIT_CODE_RE = re.compile(r"^-?[0-9A-Za-z]{1,12}$")


def parse_keepalive_probe(text: str) -> Optional[dict[str, Any]]:
    """CMD_KEEPALIVE_PROBE の出力を、数値・真偽・短い区分だけにする。読めなければ None。"""
    kv = parse_kv_lines(text)
    if "keepalive.loops" not in kv or "keepalive.wsl_children" not in kv:
        return None
    state = kv.get("keepalive.state", "")
    code = kv.get("keepalive.last_exit_code", "")
    return {
        "state": state if _KEEPALIVE_STATE_RE.match(state) else None,
        "loops": to_int(kv.get("keepalive.loops")),
        "wsl_children": to_int(kv.get("keepalive.wsl_children")),
        "loop_age_s": to_int(kv.get("keepalive.loop_age_s")),
        "log_present": {"True": True, "False": False}.get(kv.get("keepalive.log", "")),
        "last_exit_age_s": to_int(kv.get("keepalive.last_exit_age_s")),
        "last_exit_code": code if _EXIT_CODE_RE.match(code) else None,
        "last_exit_elapsed_s": to_int(kv.get("keepalive.last_exit_elapsed_s")),
        "restarts": to_int(kv.get("keepalive.restarts")),
    }


def _span_text(seconds: Optional[float]) -> str:
    if seconds is None:
        return "不明"
    if seconds < 3600:
        return "%d 分" % (seconds // 60)
    if seconds < 86400:
        return "%.1f 時間" % (seconds / 3600.0)
    return "%.1f 日" % (seconds / 86400.0)


def keepalive_only_level(probe: Optional[dict[str, Any]],
                         exit_warn_s: float = KEEPALIVE_EXIT_WARN_S) -> tuple[str, str]:
    """Watchdog が無い構成（Keepalive のみ）の判定。Task Scheduler の 5 分ごとのトリガーが見張り役。

    FAIL: State が Running でない、または keepalive-loop.ps1 の PowerShell が無い。
    WARN: ループが複数、wsl.exe の子が無い、直近 exit_warn_s 秒以内に "run exit"（WSL が止まって起き直した）。
    LastRunTime・LastTaskResult は 5 分ごとの見送り（0x800710E0）で更新されるため使わない。
    """
    if probe is None or probe.get("loops") is None or probe.get("wsl_children") is None:
        return UNKNOWN, "Keepalive のループの状態を読めない（Windows 機での確認に失敗）"
    state = probe.get("state")
    if not state:
        return UNKNOWN, "Keepalive タスクの State を読めない"
    loops, children = probe["loops"], probe["wsl_children"]
    if state == "Disabled":
        return FAIL, "Keepalive タスクが無効（State=Disabled）。5 分ごとのトリガーでも起動しない（有効化は利用者の承認が要る）"
    if state != "Running":
        return FAIL, ("Keepalive タスクの State が %s（Running でない）。次の 5 分ごとのトリガーで起き直すはず。"
                      "5 分後にもう一度確認し、直らなければ Windows のタスクを調べる" % state)
    if loops == 0:
        return FAIL, ("State は Running だが、keepalive-loop.ps1 の PowerShell が無い（ループが無い）。"
                      "タスクが終了していれば次の 5 分ごとのトリガーで起き直す。"
                      "Running のまま続くなら、タスクを止めて起動し直す判断が要る")
    warns: list[str] = []
    if loops > 1:
        warns.append("keepalive-loop.ps1 の PowerShell が %d 個（1 個の想定。二重起動の疑い）" % loops)
    if children == 0:
        warns.append("ループの子の wsl.exe が無い（再実行の 3 秒の合間か、WSL が止まっている。もう一度確認。win.wsl も参照）")
    exit_age = probe.get("last_exit_age_s")
    exit_code = probe.get("last_exit_code")
    exit_text = ""
    if exit_age is not None:
        exit_text = "最後の run exit は %s前（コード %s、稼働 %s）" % (
            _span_text(exit_age), exit_code if exit_code is not None else "不明",
            _span_text(probe.get("last_exit_elapsed_s")))
        if exit_age <= exit_warn_s:
            warns.append("%d 秒前に run exit（コード %s）。WSL が止まって起き直した可能性" % (
                exit_age, exit_code if exit_code is not None else "不明"))
    if warns:
        return WARN, "。".join(warns)
    parts = ["Keepalive は Running。ループ %d 個、wsl.exe の子 %d 個（Watchdog なし。Task Scheduler の 5 分ごとのトリガーが見張り）" % (
        loops, children)]
    loop_age = probe.get("loop_age_s")
    if loop_age is not None:
        parts.append("ループ稼働 %s" % _span_text(loop_age))
    parts.append(exit_text if exit_text else "keepalive-loop.log に run exit の記録なし")
    return OK, "。".join(parts)


def admission_level(
    n: Optional[int],
    flags_true: Optional[int],
    remaining_h: Optional[float],
    expired: Optional[int],
    warn_hours: tuple[float, float, float] = ADMISSION_WARN_HOURS,
) -> tuple[str, str]:
    """収集許可の段階判定。残り72h超=OK、72h以下=WARN、24h以下=WARN（要更新）、6h以下=FAIL（緊急）、切れ=FAIL。"""
    if n is None or flags_true is None or expired is None:
        return UNKNOWN, "収集許可（admission）を読めない"
    if n == 0:
        return FAIL, "収集許可の行が0件"
    if flags_true != n:
        return FAIL, "公開条件が偽の行が %d 件（収集対象外）" % (n - flags_true)
    if expired > 0 or remaining_h is None or remaining_h <= 0:
        return FAIL, "期限切れ %d 件（収集が blocked になる原因）" % expired
    w72, w24, w6 = warn_hours
    if remaining_h <= w6:
        return FAIL, "残り %.1f 時間（6時間以内。直ちに更新の承認を依頼）" % remaining_h
    if remaining_h <= w24:
        return WARN, "残り %.1f 時間（24時間以内。本日中に更新）" % remaining_h
    if remaining_h <= w72:
        return WARN, "残り %.1f 時間（72時間以内。次回の更新を計画）" % remaining_h
    return OK, "残り %.1f 時間（期限切れ 0 件、公開条件は全件 true）" % remaining_h


def membership_level(
    sync_n: Optional[int],
    sync_expired: Optional[int],
    sync_min_h: Optional[float],
    active_n: Optional[int],
    active_expired: Optional[int],
    active_min_h: Optional[float],
    warn_h: float = MEMBERSHIP_WARN_HOURS,
) -> tuple[str, str]:
    """参加情報の鮮度。周期48時間・有効72時間なので、正常時の残りは24〜72時間。残りが warn_h 以下なら同期が遅れている。"""
    values = [sync_n, sync_expired, active_n, active_expired]
    if any(v is None for v in values):
        return UNKNOWN, "参加情報の鮮度を読めない"
    if sync_n == 0:
        return FAIL, "参加情報の同期行が0件"
    mins = [v for v in (sync_min_h, active_min_h) if v is not None]
    lowest = min(mins) if mins else None
    if sync_expired or active_expired or lowest is None or lowest <= 0:
        return FAIL, "参加情報の鮮度切れ（期限切れ %d 件）" % (sync_expired + active_expired)
    if lowest <= warn_h:
        return WARN, "定期同期が遅れている可能性（残り %.1f 時間。正常時は24時間以上）" % lowest
    return OK, "残り最短 %.1f 時間（期限切れ 0 件）" % lowest


def directory_level(
    state_n: Optional[int],
    state_expired: Optional[int],
    state_min_h: Optional[float],
    acc_n: Optional[int],
    acc_expired: Optional[int],
    acc_min_h: Optional[float],
    warn_h: float = DIRECTORY_WARN_HOURS,
    fail_h: float = DIRECTORY_FAIL_HOURS,
) -> tuple[str, str]:
    """利用者登録（directory）の鮮度。周期 6 時間・有効 96 時間なので、正常時の残りは 90〜96 時間。
    残りが warn_h 以下は更新が遅れている、fail_h 以下はログインが止まる前に直す段階、0 以下は期限切れ（fail-closed）。"""
    if any(v is None for v in (state_n, state_expired, acc_n, acc_expired)):
        return UNKNOWN, "利用者登録（directory）の鮮度を読めない"
    if state_n == 0:
        return FAIL, "利用者登録の有効な状態行が 0 件（directory が停止または未設定）"
    if acc_n == 0:
        return FAIL, "ログインできる利用者の登録（eligible）が 0 件"
    mins = [v for v in (state_min_h, acc_min_h) if v is not None]
    lowest = min(mins) if mins else None
    if state_expired or acc_expired or lowest is None or lowest <= 0:
        return FAIL, ("利用者登録の期限切れ（状態 %d 件、利用者 %d 件）。新規ログインとセッションの検証が止まっている"
                      % (state_expired, acc_expired))
    detail = "利用者 %d 件" % acc_n
    if lowest <= fail_h:
        return FAIL, ("利用者登録の残り %.1f 時間（%d 時間以内。期限が切れるとログインが止まる）。"
                      "unit が active でも更新が失敗し続けることがある（%s）" % (lowest, int(fail_h), detail))
    if lowest <= warn_h:
        return WARN, ("利用者登録の更新が遅れている可能性（残り %.1f 時間。正常時は 90 時間以上。%s）。"
                      "unit が active でも更新が失敗し続けることがある" % (lowest, detail))
    return OK, "残り最短 %.1f 時間（期限切れ 0 件、%s）" % (lowest, detail)


def lanes_level(
    obs_blocked: Optional[int],
    bf_blocked: Optional[int],
    failing: Optional[int],
    admission: str,
) -> tuple[str, str]:
    """観測と補完の blocked を分けて数える。blocked は自動では戻らない。収集許可が切れている間は、許可の更新が先。
    観測の blocked は --retry-blocked では戻らないことがある（理由別の案内は collector.observation）。"""
    if obs_blocked is None or bf_blocked is None or failing is None:
        return UNKNOWN, "レーンの状態を読めない"
    blocked = obs_blocked + bf_blocked
    if blocked == 0 and failing == 0:
        return OK, "blocked 0 件、連続失敗 0 件"
    if not blocked:
        return WARN, "連続失敗のレーン %d 件" % failing
    counts = "観測 blocked %d 件、補完 blocked %d 件" % (obs_blocked, bf_blocked)
    if failing:
        counts += "、連続失敗 %d 件" % failing
    if admission == FAIL:
        return FAIL, "%s（収集許可の期限切れが原因の可能性が高い。許可の更新が先）" % counts
    notes = []
    if obs_blocked:
        notes.append("観測は collector.observation で理由別に見る（--retry-blocked では戻らないことがある）")
    if bf_blocked:
        notes.append("補完は自動では戻らない。--retry-blocked は 10-30 の試行で効かなかった。実行の前に、効果の見込みを"
                     "利用者と確かめる（docs/ops/recovery-playbook.md §3.8）")
    return WARN, "%s。%s" % (counts, "。".join(notes))


OBS_REASON_RE = re.compile(r"[a-z][a-z0-9_]{0,39}")


def parse_observation_blocked(rows: Optional[list[list[str]]]) -> Optional[tuple[dict[str, int], Optional[float]]]:
    """'db.obsblk|理由|件数|最大の遅れ[日]' の行を、({理由: 件数}, 最大の遅れ) にする。
    読めなければ None。0 件（行なし）は ({}, None)。理由は小文字の英数字と _ だけを通し、それ以外は other にする。"""
    if rows is None:
        return None
    reasons: dict[str, int] = {}
    max_lag: Optional[float] = None
    for fields in rows:
        count = to_int(fields[1]) if len(fields) >= 3 else None
        if count is None or count < 0:
            return None
        reason = fields[0] if OBS_REASON_RE.fullmatch(fields[0]) else "other"
        reasons[reason] = reasons.get(reason, 0) + count
        lag = to_float(fields[2])
        if lag is not None and (max_lag is None or lag > max_lag):
            max_lag = lag
    return reasons, max_lag


def observation_reasons(snap: dict[str, Any]) -> Optional[tuple[dict[str, int], Optional[float]]]:
    """snapshot から、観測 blocked の理由別の件数と最大の遅れを読む。読めなければ None（診断と復旧で共有）。"""
    if snap.get("kv", {}).get("db.obsblk.rc") != "0":
        return None
    return parse_observation_blocked(snap.get("rows", {}).get("obsblk", []))


def observation_blocked_level(
    blocked: Optional[int],
    reasons: Optional[dict[str, int]],
    max_lag_days: Optional[float],
    admission: str,
) -> tuple[str, str]:
    """観測レーンの blocked。1 件以上で WARN。自動では戻らず、理由によっては --retry-blocked でも戻らない。
    止まった lane の遅れは日ごとに増える。遅れが collector.lag の FAIL の基準（30 日超）を超えたら FAIL。"""
    if blocked is None:
        return UNKNOWN, "観測レーンの blocked を読めない"
    if blocked == 0:
        return OK, "観測レーンの blocked 0 件"
    if reasons:
        shown = "、".join("%s %d 件" % (r, n) for r, n in sorted(reasons.items(), key=lambda kv: (-kv[1], kv[0])))
        why = "理由: %s" % shown
    else:
        why = "理由を読めない"
    base = "観測 blocked %d 件（%s）" % (blocked, why)
    if max_lag_days is not None:
        base += "、最大 %.1f 日遅れ" % max_lag_days
    if admission == FAIL:
        return FAIL, base + "。収集許可の期限切れが原因の可能性が高い。許可の更新が先"
    steps = []
    if reasons and reasons.get("store_uncertain"):
        steps.append("store_uncertain は自動でも --retry-blocked でも戻らない（同じ受領記録で再評価して同じ理由に戻る）。"
                     "取り直しは --reissue-blocked-observation（承認が要る。手順: docs/ops/recovery-playbook.md §4.7）")
    if not reasons or any(r != "store_uncertain" for r in reasons):
        steps.append("store_uncertain 以外は、原因を確認してから対処を決める（--retry-blocked で戻るかは理由による）")
    if max_lag_days is not None and max_lag_days > LAG_FAIL_DAYS:
        return FAIL, base + "（%d 日超。collector.lag の FAIL と同じ基準）。%s" % (int(LAG_FAIL_DAYS), "。".join(steps))
    return WARN, base + "。" + "。".join(steps)


def lag_level(
    n: Optional[int],
    median_h: Optional[float],
    max_days: Optional[float],
    over_warn: Optional[int],
    over_fail: Optional[int],
    days_to_line: Optional[float],
    stale_cutoff: Optional[int] = None,
    obs_blocked: Optional[int] = None,
) -> tuple[str, str]:
    """観測の遅れ。Slack の無料プランは 90 日より前を返さないので、最古の未取得点が 90 日線に近づくと取りこぼしになる。
    周期が 4 時間なので正常時の中央値は 4 時間より小さい。7 日超のレーンや線まで 30 日未満は WARN、30 日超か線まで 20 日未満は FAIL。
    stale_cutoff は「blocked でなく、取得途中で、cutoff が 1 周期より古い」レーン（次の周期に取り直す。待てば戻る）。
    blocked のレーン（obs_blocked）は待っても戻らない。collector.observation で理由別に見る。"""
    if n is None or median_h is None or max_days is None or over_warn is None or over_fail is None:
        return UNKNOWN, "観測の遅れを読めない"
    if n == 0:
        return FAIL, "観測レーンの状態行が 0 件"
    base = "中央値 %.1f 時間、最大 %.1f 日、%d 日超 %d 件" % (median_h, max_days, int(LAG_WARN_DAYS), over_warn)
    if days_to_line is not None:
        base += "、90 日線まで %.0f 日" % days_to_line
    if stale_cutoff:
        base += "、古い cutoff のまま待つレーン %d 件" % stale_cutoff
    if obs_blocked:
        base += "、観測 blocked %d 件" % obs_blocked
    action = ("観測 blocked は待っても戻らない。collector.observation を参照" if obs_blocked
              else "追いつき速度の確認が先")
    if over_fail > 0 or (days_to_line is not None and days_to_line < LINE_FAIL_DAYS):
        return FAIL, base + "（%d 日超のレーンあり、または 90 日線まで %d 日未満。%s）" % (
            int(LAG_FAIL_DAYS), int(LINE_FAIL_DAYS), action)
    if over_warn > 0 or (days_to_line is not None and days_to_line < LINE_WARN_DAYS) or median_h > LAG_MEDIAN_WARN_H:
        return WARN, base + "（遅れたレーンあり。%s）" % (
            action if obs_blocked else "収集の速度と失敗を確認")
    if stale_cutoff:
        return WARN, base + "（取り直し後の cutoff が古い。次の周期まで最大 4 時間待つ）"
    return OK, base


def autoreg_level(
    timer_state: Optional[str],
    enabled: Optional[str],
    result: Optional[str],
    exit_code: Optional[int],
    finished_age_s: Optional[float],
    age_warn_s: float = AUTOREG_AGE_WARN_S,
) -> tuple[str, str]:
    """新チャンネルの自動登録 timer。止まっていれば新しいチャンネルは収集に入らない。"""
    if timer_state is None or timer_state == "":
        return UNKNOWN, "自動登録 timer の状態を読めない"
    if timer_state != "active":
        return WARN, "自動登録 timer が %s（新しいチャンネルは登録されない。意図した停止か確認）" % timer_state
    if result is None or result == "unreadable":
        return WARN, "timer は動作中だが、直近の実行記録（status/last.json）を読めない"
    if result == "needs_operator":
        return FAIL, "直近の実行が needs_operator（収集が止まったままの可能性。手順書の復旧を先に）"
    if exit_code not in (0, None):
        return WARN, "直近の実行が終了コード %s（結果 %s）" % (exit_code, result)
    if finished_age_s is not None and finished_age_s > age_warn_s:
        return WARN, "直近の実行から %d 分（10 分周期の想定を超過。結果 %s）" % (finished_age_s / 60, result)
    age_text = "" if finished_age_s is None else "、%d 分前" % (finished_age_s / 60)
    enabled_text = "" if enabled in (None, "", "enabled") else "（enabled でない: %s）" % enabled
    return OK, "timer 動作中、直近の実行は %s%s%s" % (result, age_text, enabled_text)


def custom_emoji_level(
    timer_state: Optional[str],
    enabled: Optional[str],
    result: Optional[str],
    index_age_s: Optional[float],
    age_warn_s: float = EMOJI_AGE_WARN_S,
) -> tuple[str, str]:
    """オリジナルの絵文字の毎日の取得。止まると、新しい絵文字は文字の表示のままになり、
    取得の前に Slack で消されたものは画像が残らない。保存済みの表示は続くので WARN まで。"""
    if not timer_state:
        return UNKNOWN, "絵文字の取得の timer の状態を読めない"
    if timer_state != "active":
        return WARN, "絵文字の取得の timer が %s（新しい絵文字が保存されない。意図した停止か確認）" % timer_state
    if enabled != "enabled":
        return WARN, "絵文字の取得の timer が enabled でない（%s。WSL の起動の後に動かない）" % (enabled or "不明")
    # WSL の起動し直しで unit の結果は消えるので、新しさは一覧の更新日時で見る。
    if result and result != "success":
        return WARN, "直近の絵文字の取得が失敗（%s）" % result
    if index_age_s is None:
        return WARN, "保存した絵文字の一覧が無い"
    if index_age_s > age_warn_s:
        return WARN, "絵文字の一覧の更新から %d 時間（毎日の想定を超過）" % (index_age_s / 3600)
    return OK, "timer 動作中、一覧の更新は %d 時間前" % (index_age_s / 3600)


def backup_level(age_s: Optional[float], warn_days: float = BACKUP_WARN_DAYS,
                 fail_days: float = BACKUP_FAIL_DAYS) -> tuple[str, str]:
    """暗号化ダンプの新しさ。本番は WSL にしか無いので、別置きのダンプが古いほど失う量が増える。"""
    if age_s is None:
        return FAIL, "暗号化ダンプが見つからない（%s）" % BACKUP_GLOB
    days = age_s / 86400.0
    if days > fail_days:
        return FAIL, "最新の暗号化ダンプから %.1f 日（%d 日超）" % (days, int(fail_days))
    if days > warn_days:
        return WARN, "最新の暗号化ダンプから %.1f 日（%d 日超。新しいダンプを取る）" % (days, int(warn_days))
    return OK, "最新の暗号化ダンプから %.1f 日" % days


def newest_backup_mtime(pattern: str = BACKUP_GLOB) -> Optional[float]:
    """pattern に一致する最新のファイルの mtime。中身は読まない。無ければ None。"""
    import glob
    newest: Optional[float] = None
    for path in glob.glob(os.path.expanduser(pattern)):
        try:
            mtime = os.stat(path).st_mtime
        except OSError:
            continue
        if newest is None or mtime > newest:
            newest = mtime
    return newest


_ATTACH_LINE_RE = re.compile(r"^(\d{9,11})(?:\.\d+)?\s+\S+\s+systemd\[\d+\]:\s+(.*)$")


def parse_attachment_journal(text: str, count_since: Optional[float] = None) -> dict[str, Any]:
    """user journal（-o short-unix）の systemd の行から、日次取得の成否を数える。
    成功は 'Finished ...'、失敗は 'Failed to start ...'。出力に添付・チャンネルの情報は含まれない（systemd の行だけを読む）。
    戻り値: last_ok（最後の成功の epoch、無ければ None）、last_fail、fail_after_ok（最後の成功より後の失敗の数）、
    ok_runs、failed_runs。count_since を指定すると、ok_runs と failed_runs はその時刻より後だけを数える。"""
    oks: list[int] = []
    fails: list[int] = []
    for line in text.splitlines():
        match = _ATTACH_LINE_RE.match(line)
        if not match:
            continue
        epoch, message = int(match.group(1)), match.group(2)
        if message.startswith("Finished "):
            oks.append(epoch)
        elif message.startswith("Failed to start "):
            fails.append(epoch)
    last_ok = max(oks) if oks else None
    since = float("-inf") if count_since is None else count_since
    return {"last_ok": last_ok, "last_fail": max(fails) if fails else None,
            "fail_after_ok": sum(1 for t in fails if last_ok is None or t > last_ok),
            "ok_runs": sum(1 for t in oks if t >= since), "failed_runs": sum(1 for t in fails if t >= since)}


def read_unit_runs(unit: str, days: int, run: Callable[..., Any] = subprocess.run) -> Optional[dict[str, Any]]:
    """NixOS の user journal から timer で動く unit の成否を読み、timer の状態を添える。読めなければ None。
    読み取りのみ（journalctl --user と systemctl --user is-active）。"""
    try:
        journal = run(["journalctl", "--user", "-u", unit + ".service", "--since", "-%ddays" % days,
                       "-o", "short-unix", "--no-pager"],
                      capture_output=True, timeout=30, check=False, stdin=subprocess.DEVNULL)
        if journal.returncode != 0:
            return None
        timer = run(["systemctl", "--user", "is-active", unit + ".timer"],
                    capture_output=True, timeout=15, check=False, stdin=subprocess.DEVNULL)
    except (OSError, subprocess.TimeoutExpired):
        return None
    info = parse_attachment_journal(journal.stdout.decode("utf-8", "replace"))
    state = timer.stdout.decode("ascii", "replace").strip()
    info["timer"] = state if re.fullmatch(r"[a-z-]{1,16}", state) else "unknown"
    return info


def read_attachment_runs(run: Callable[..., Any] = subprocess.run) -> Optional[dict[str, Any]]:
    """日次取得（slack-attachment-db-refresh）の成否。"""
    return read_unit_runs(ATTACH_UNIT, ATTACH_JOURNAL_DAYS, run)


def attachments_level(
    last_ok_age_s: Optional[float],
    fail_after_ok: Optional[int],
    timer_state: Optional[str],
    warn_days: float = ATTACH_WARN_DAYS,
    fail_days: float = ATTACH_FAIL_DAYS,
) -> tuple[str, str]:
    """添付の日次取得の最後の成功からの経過。timer が active でなければ、経過が短くても WARN にする。"""
    if last_ok_age_s is None:
        return FAIL, "添付の日次取得の成功が journal に無い（直近 %d 日）" % ATTACH_JOURNAL_DAYS
    days = last_ok_age_s / 86400.0
    failed = "" if not fail_after_ok else "、その後の失敗 %d 回" % fail_after_ok
    note = "" if timer_state in (None, "active") else "。timer が %s（意図した停止か確認）" % timer_state
    if days > fail_days:
        return FAIL, "添付の日次取得の最後の成功から %.1f 日（%d 日超%s）。Slack は 90 日を過ぎた添付を返さない%s" % (
            days, int(fail_days), failed, note)
    if days > warn_days:
        return WARN, "添付の日次取得の最後の成功から %.1f 日（%d 日超%s）%s" % (days, int(warn_days), failed, note)
    if note:
        return WARN, "添付の日次取得の最後の成功から %.1f 日%s%s" % (days, failed, note)
    return OK, "添付の日次取得の最後の成功から %.1f 日%s" % (days, failed)


def read_attachment_sync_runs(run: Callable[..., Any] = subprocess.run,
                              now: Callable[[], float] = time.time) -> Optional[dict[str, dict[str, Any]]]:
    """NixOS の user journal から、添付の送り・写し・週次の照合の成否と、timer の状態を読む。
    読み取りのみ（journalctl --user と systemctl --user is-active / is-enabled）。どれか読めなければ None。"""
    result: dict[str, dict[str, Any]] = {}
    for _, _, unit, _, _ in ATTACH_SYNC_UNITS:
        outputs = []
        try:
            journal = run(["journalctl", "--user", "-u", unit + ".service", "--since",
                           "-%ddays" % ATTACH_SYNC_JOURNAL_DAYS, "-o", "short-unix", "--no-pager"],
                          capture_output=True, timeout=30, check=False, stdin=subprocess.DEVNULL)
            if journal.returncode != 0:
                return None
            for query in ("is-active", "is-enabled"):
                state = run(["systemctl", "--user", query, unit + ".timer"],
                            capture_output=True, timeout=15, check=False, stdin=subprocess.DEVNULL)
                text = state.stdout.decode("ascii", "replace").strip()
                outputs.append(text if re.fullmatch(r"[a-z-]{1,16}", text) else "unknown")
        except (OSError, subprocess.TimeoutExpired):
            return None
        info = parse_attachment_journal(journal.stdout.decode("utf-8", "replace"),
                                        now() - ATTACH_FAILURE_DAYS * 86400)
        info["timer"], info["installed"] = outputs[0], outputs[1] != "not-found"
        info["ran"] = info["last_ok"] is not None or info["last_fail"] is not None
        result[unit] = info
    return result


def attachment_sync_level(info: dict[str, Any], now: float, warn_days: float, fail_days: float) -> tuple[str, str]:
    """送り・写し・照合の最後の成功からの経過。timer を置く前（添付の反映前）は OK。"""
    if not info["installed"] and not info["ran"]:
        return OK, "timer は置いていない（添付の反映前）"
    failed = "" if not info["failed_runs"] else "。直近 %d 日の失敗 %d 回" % (ATTACH_FAILURE_DAYS, info["failed_runs"])
    if not info["installed"]:
        return WARN, "timer の unit が無いのに、実行の記録がある%s" % failed
    note = "" if info["timer"] == "active" else "。timer が %s（意図した停止か確認）" % info["timer"]
    if info["last_ok"] is None:
        if info["last_fail"] is not None:
            return FAIL, "直近 %d 日に成功が無く、失敗がある%s%s" % (ATTACH_SYNC_JOURNAL_DAYS, failed, note)
        return WARN, "成功の記録が無い%s" % note
    days = max(0.0, now - info["last_ok"]) / 86400.0
    message = "最後の成功から %.1f 日%s%s" % (days, failed, note)
    if days > fail_days:
        return FAIL, message
    return (WARN if days > warn_days or note else OK), message


def read_attachment_disk() -> Optional[int]:
    """添付の取得の置き場があるディスクの空き（バイト）。置き場が無ければホームのディスク。"""
    root = os.path.expanduser("~/slack-attachments")
    try:
        return shutil.disk_usage(root if os.path.isdir(root) else os.path.expanduser("~")).free
    except OSError:
        return None


_READONLY_DOC = "docs/ops/readonly-db-role.md"


def readonly_level(rc: Optional[str], row: Optional[list[str]]) -> tuple[str, str]:
    """読み取り専用の接続の状態。使えないときは DB の項目が「不明」になり、通知は「不明」を送らないので WARN にする。"""
    tail = "DB の項目は不明。書ける接続は使わない"
    if rc == "missing":
        return WARN, "読み取り専用の接続の設定が無い（~/.config/slacklogger/readonly/pg_service.conf）。%s" % tail
    if rc != "0" or row is None or len(row) < 4:
        return WARN, "読み取り専用の接続で読めない（rc=%s）。%s" % (rc, tail)
    identity, elevated, writable, default_ro = row[0], row[1], to_int(row[2]), row[3]
    if identity != "t":
        return WARN, "接続のロールが slacklogger_readonly でない。%s" % tail
    if elevated != "f":
        return WARN, "slacklogger_readonly に管理の属性か、他のロールへの所属がある。%s" % tail
    problems = []
    if writable is None or writable > 0:
        problems.append("書き込みか作成の権限が %s 件ある" % ("不明の" if writable is None else writable))
    if default_ro != "on":
        problems.append("default_transaction_read_only が on でない")
    if problems:
        return WARN, "slacklogger_readonly の設定が想定と違う: %s。権限の検査を行う" % "、".join(problems)
    return OK, "slacklogger_readonly で接続。書き込みと作成の権限は 0 件"


def parse_update_lines(text: str) -> Optional[list[tuple[int, int, bool]]]:
    """snapshot の 'upd|開始の epoch|パッケージの件数|エラーの有無' の行を、時刻の昇順の一覧にする。
    履歴を読めなかった（upd.history=ok が無い）ときは None。"""
    if parse_kv_lines(text).get("upd.history") != "ok":
        return None
    out: list[tuple[int, int, bool]] = []
    for line in text.splitlines():
        fields = line.split("|")
        if len(fields) != 4 or fields[0] != "upd":
            continue
        epoch, count = to_int(fields[1]), to_int(fields[2])
        if epoch is None or count is None:
            continue
        out.append((epoch, count, fields[3] == "1"))
    out.sort()
    return out


def updates_level(entries: Optional[list[tuple[int, int, bool]]], reboot_required: Optional[bool],
                  reboot_packages: Optional[int], timer_state: Optional[str],
                  now: float) -> tuple[str, str, dict[str, Any]]:
    """自動更新。/var/run/reboot-required がある、timer が止まっている、直近 7 日にエラーがあるときは WARN。"""
    facts: dict[str, Any] = {"timer": timer_state, "reboot_required": reboot_required,
                             "reboot_packages": reboot_packages}
    if reboot_required is None:
        return UNKNOWN, "自動更新の状態を読めない", facts
    jst = datetime.timezone(datetime.timedelta(hours=9))
    warns: list[str] = []
    if reboot_required:
        count = "" if not reboot_packages else "（要求したパッケージ %d 件）" % reboot_packages
        warns.append("再起動の要求（/var/run/reboot-required）がある%s。WSL の再起動は利用者の承認が要る" % count)
    if timer_state not in (None, "", "active"):
        warns.append("apt-daily-upgrade.timer が %s（自動更新が動かない）" % timer_state)
    if entries is None:
        history = "apt の履歴を読めない"
    elif not entries:
        history = "直近 %d 日に自動更新の記録は無い" % UPDATES_LOOKBACK_DAYS
        facts.update({"last_run_epoch": None, "last_day_packages": 0, "recent_packages": 0, "recent_errors": 0})
    else:
        last = entries[-1][0]
        day = datetime.datetime.fromtimestamp(last, jst).date()
        day_packages = sum(n for t, n, _ in entries if datetime.datetime.fromtimestamp(t, jst).date() == day)
        floor = now - UPDATES_RECENT_DAYS * 86400
        recent = sum(n for t, n, _ in entries if t >= floor)
        errors = sum(1 for t, _, failed in entries if failed and t >= floor)
        facts.update({"last_run_epoch": last, "last_day_packages": day_packages, "recent_packages": recent,
                      "recent_errors": errors})
        history = "直近の自動更新は %s、その日のパッケージ %d 件（直近 %d 日で %d 件）" % (
            datetime.datetime.fromtimestamp(last, jst).strftime("%m-%d %H:%M"), day_packages,
            UPDATES_RECENT_DAYS, recent)
        if errors:
            warns.append("直近 %d 日の自動更新でエラーが %d 回" % (UPDATES_RECENT_DAYS, errors))
    if warns:
        return WARN, "。".join(warns + [history]), facts
    if entries is None:
        return UNKNOWN, history + "。再起動の要求（/var/run/reboot-required）は無い", facts
    return OK, history + "。再起動の要求（/var/run/reboot-required）は無い", facts


def clock_skew_bounds(start: Optional[float], end: Optional[float], t0: float, t1: float) -> Optional[tuple[float, float]]:
    """WSL の時計が NixOS の時計より進んでいる秒数の範囲（下限, 上限）。正は WSL が進んでいる。
    start / end は WSL の snapshot の最初と最後の `date +%s`（秒未満は切り捨て）、t0 / t1 は NixOS で ssh の前後に読んだ時刻。
    start を読んだ NixOS の時刻は [t0, t1 - (end - start)] のどこか（ssh の接続と終了の分だけの幅）。切り捨てと
    WSL 側の経過の誤差として、両端に 1 秒を足す。実行中に WSL の時計が飛んで end - start が NixOS の前後の幅を
    超えたときは、幅に切り詰める（範囲は常に成り立つ）。ssh の接続が遅いほど範囲は広がり、判定は鈍る。"""
    if start is None:
        return None
    elapsed = 0.0 if end is None else min(max(0.0, end - start), max(0.0, t1 - t0))
    return start - (t1 - elapsed) - 1.0, start + 1.0 - t0


def clock_skew_level(bounds: Optional[tuple[float, float]], warn_s: float = CLOCK_WARN_S,
                     fail_s: float = CLOCK_FAIL_S) -> tuple[str, str]:
    """範囲の全体が warn_s を超えているときだけ WARN（範囲が 0 をまたぐなら、ずれは確定しない）。"""
    if bounds is None:
        return UNKNOWN, "WSL と NixOS の時計を比べられない"
    low, high = bounds
    if low > 0:
        direction, sure = "進んでいる", low
    elif high < 0:
        direction, sure = "遅れている", -high
    else:
        return OK, "WSL と NixOS の時計の差は %+.0f〜%+.0f 秒（%d 秒以内の想定）" % (low, high, int(warn_s))
    text = "WSL の時計が NixOS より少なくとも %.0f 秒%s（差は %+.0f〜%+.0f 秒）" % (sure, direction, low, high)
    if sure > fail_s:
        return FAIL, "%s。%d 秒超。期限・journal の時刻の比較が互いにずれている" % (text, int(fail_s))
    if sure > warn_s:
        return WARN, "%s。%d 秒超（collector・membership・directory の経過と期限の判定がずれ始める）" % (text, int(warn_s))
    return OK, "WSL と NixOS の時計の差は %+.0f〜%+.0f 秒（%d 秒以内の想定）" % (low, high, int(warn_s))


# collector.round は「unit が動いているか」と「ラウンドの要約行が長く途切れていないか」だけを見る。
# FAIL は unit が active でないときだけ。経過時間は WARN（45 分）までで、Slack を読めているかは collector.turns が見る。
# 要約行は turn が 1 件以上あったラウンドだけに出る。待ち（not_due）だけの時間が続くと、動いていても行が出ない。
# 要約行の間隔の実測（15 分ごとの診断を模擬。journal のラウンド行、2026-11-25 に取得）:
#   06PC の通常運転 11-12〜21（行 7,535 件）: 間隔の 99% 点 1,019 秒、最大 2,034 秒。
#     「最新ラウンドから 600 秒超」は診断 940 回のうち 320 回（34%）、1,800 秒超は 1 回、2,700 秒超は 0 回。
#   07PC 11-21 23:40〜（行 406 件）: 間隔の 99% 点 1,041 秒、最大 2,033 秒。
#     600 秒超は 341 回のうち 139 回（41%）、1,800 秒超は 1 回、2,700 秒超は 0 回。
# 旧閾値（WARN 600 秒）は 34〜41% で誤って WARN になり、11-22〜25 の通知 113 件のうち 78 件を占めた。
# 45 分（2,700 秒）は最大の間隔 2,034 秒の約 1.3 倍で、成功 turn の間隔の最大 42 分（collector.turns の根拠）より長い。
BACKUP_STATUS_SCHEMA = "k22-backup-status/1"
BACKUP_VERIFY_WARN_DAYS = 8.0


def backup_status_path() -> str:
    base = os.environ.get("XDG_STATE_HOME") or os.path.join(os.path.expanduser("~"), ".local", "state")
    return os.path.join(base, "slacklogger-ops", "k22-backup-status.json")


def read_backup_status(path: Optional[str] = None) -> Optional[dict[str, Any]]:
    """k22_encrypted_dump.py が書く状態ファイル（件数・区分・時刻だけ）を読む。無い・壊れていれば None。"""
    try:
        with open(path or backup_status_path(), encoding="utf-8") as fh:
            data = json.load(fh)
    except (OSError, ValueError):
        return None
    return data if isinstance(data, dict) and data.get("schema") == BACKUP_STATUS_SCHEMA else None


def _utc_epoch(text: Any) -> Optional[float]:
    import datetime as _dt
    try:
        return _dt.datetime.strptime(str(text), "%Y-%m-%dT%H:%M:%SZ").replace(tzinfo=_dt.timezone.utc).timestamp()
    except ValueError:
        return None


def backup_status_notes(status: Optional[dict[str, Any]], now: float,
                        verify_warn_days: float = BACKUP_VERIFY_WARN_DAYS) -> tuple[list[str], dict[str, Any], list[str]]:
    """状態ファイルから (気づいたこと, facts, 次のコマンド) を返す。気づいたことがあれば呼び出し側が WARN にする。
    見るのは、直近のダンプの失敗と、最後の復元の照合（不一致・失敗・8 日超）。欄が無ければ何も言わない。"""
    notes: list[str] = []
    facts: dict[str, Any] = {}
    nxt: list[str] = []
    if not status:
        return notes, facts, nxt
    dump = status.get("dump") or {}
    if dump.get("result") == "failed":
        phase = str((dump.get("failure") or {}).get("phase") or "unknown")[:40]
        notes.append("直近のダンプが失敗（段階: %s）" % phase)
        facts["dump_last_result"] = "failed"
        facts["dump_failure_phase"] = phase
        nxt.append("python3 -B scripts/ops/k22_encrypted_dump.py dump   # 失敗の段階は ~/.local/state/slacklogger-ops/k22-backup-status.json の dump.failure")
    verify = status.get("verify") or {}
    if verify:
        result = verify.get("result")
        facts["verify_result"] = result
        matched = _utc_epoch(verify.get("last_match_utc"))
        if matched is not None:
            facts["verify_match_age_days"] = round(max(0.0, now - matched) / 86400.0, 1)
        if result in ("mismatch", "failed"):
            notes.append("最後の復元の照合が%s" % ("不一致" if result == "mismatch" else "失敗"))
            nxt.append("python3 -B scripts/ops/k22_encrypted_dump.py verify   # 結果は状態ファイルの verify（docs/recovery.md §3）")
        elif matched is None:
            notes.append("復元の照合の成功の記録が無い")
            nxt.append("python3 -B scripts/ops/k22_encrypted_dump.py verify")
        elif now - matched > verify_warn_days * 86400.0:
            notes.append("最後の復元の照合の成功から %.1f 日（%d 日超）" % ((now - matched) / 86400.0, int(verify_warn_days)))
            nxt.append("python3 -B scripts/ops/k22_encrypted_dump.py verify")
    return notes, facts, nxt


def collector_level(active: bool, age_s: Optional[float], warn_s: float = COLLECTOR_WARN_S) -> tuple[str, str]:
    if not active:
        return FAIL, "collector の unit が active でない"
    if age_s is None:
        return UNKNOWN, "最新ラウンドの記録が無い"
    if age_s > warn_s:
        return WARN, "最新ラウンドから %d 秒（%d 分超。Slack を読めているかは collector.turns を参照）" % (
            age_s, int(warn_s // 60))
    return OK, "最新ラウンドから %d 秒" % age_s


# turn の成否（collector.turns）。unit が active でラウンドが回っていても、turn が全部失敗して
# Slack を読めていないことがある（2026-11-21 の 07PC: 実行ファイルが token の読み込み前にビルド元の
# ディレクトリを見て、約 3 時間すべて失敗。collector.round は OK のままだった）。
#
# 要約行は turn が 1 件以上あったラウンドだけに出る（1 ラウンド = 最大 1 turn）。各 turn を次に分ける。
#   S 成功（observed または backfills が 1。保存まで終えた）
#   F 失敗（failed が 1。lane は 60 秒から最大 30 分の間隔を空けて再試行される）
#   N 待ち（not_due。429 など）  P 保留（pending。取消・時間切れ）  K blocked  X その他
# 判定は「最後の成功からの経過」と「その後の失敗の回数」。値の根拠（06PC の通常運転 2026-11-12〜21、
# turn 7,550 件、成功の間隔 895 件）:
#   成功の間隔は中央値 17 分、99% 点 34 分、最大 42 分（429 が多かった 11-17・19）。
#   連続失敗は最大 5 回。成功が 30 分以上無く、その間の失敗が 5 回以上になったのは 11-17・18・19 だけ
#   （失敗が 1 日 29〜808 回の日。5 分刻みの評価 2,796 回のうち 11 回）。60 分以上になった例は無い。
# そこで、成功が 30 分以上無く、その間に失敗が 5 回以上なら WARN、60 分以上なら FAIL とする
# （60 分は通常の最大 42 分の約 1.4 倍）。失敗が 5 回に満たなければ、待ちだけなので判定しない。
# 失敗の割合は使わない（失敗 1 回の混じる日常と区別がつかず、成功の間隔のほうが安定している）。
# 2026-11-21 の 07PC の事故（全 turn が失敗）を同じ規則で再現すると、起動の 30 分後に WARN、60 分後に FAIL、
# 最初の成功（23:34）の約 1 分後に OK になる。
# 再起動しても成功の履歴は切らない。直した後の回復は「最初の成功」で判定する（再起動しただけで OK に
# 戻すと、直っていないのに「回復」と通知する）。06PC の 60 回の再起動のうち、最初の成功までが 10 分以内
# だったのは 51 回（中央値 0 秒）。10 分を超えた 9 回は 11-02・05・06・19（失敗の多かった日）で、起動後 10 分に
# 失敗が 5 回以上あった再起動も 11-06・19 だけ。
# 窓（直近 3 時間）に成功が 1 件も無いときだけ、起点を unit の起動時刻にする（新しく配置した直後と、
# 長い停止の後の起動は、起動から 30 分は判定しない）。
# failed_lanes_total（失敗が続くレーン数）は、回復すると 1 レーンずつ減る（約 20 分で 15 → 7）ため、
# 判定には使わず、メッセージに添える。
TURNS_WINDOW_S = 3 * 3600.0
TURNS_WARN_S = 1800.0
TURNS_FAIL_S = 3600.0
TURNS_MIN_FAILED = 5


def turn_outcome(turns: Optional[int], observed: Optional[int], backfills: Optional[int], not_due: Optional[int],
                 pending: Optional[int], blocked: Optional[int], failed: Optional[int]) -> Optional[str]:
    """1 ラウンドの要約の件数から、turn の区分（S / F / N / P / K / X）を返す。turn が無い・読めないときは None。"""
    values = (turns, observed, backfills, not_due, pending, blocked, failed)
    if any(v is None or v < 0 for v in values) or not turns:
        return None
    if failed:
        return "F"
    if observed or backfills:
        return "S"
    if not_due:
        return "N"
    if pending:
        return "P"
    if blocked:
        return "K"
    return "X"


def parse_turn_lines(text: str) -> Optional[list[tuple[int, str]]]:
    """snapshot の 'turn|epoch|turns|observed|backfills|not_due|pending|blocked|failed' 行を、
    (epoch, 区分) の昇順の一覧にする。読み取りの終端（turn.end=1）が無ければ None（記録を読めなかった）。"""
    if parse_kv_lines(text).get("turn.end") != "1":
        return None
    out: list[tuple[int, str]] = []
    for line in text.splitlines():
        if not line.startswith("turn|"):
            continue
        fields = line.split("|")
        if len(fields) != 9:
            continue
        epoch = to_int(fields[1])
        outcome = turn_outcome(*[to_int(f) for f in fields[2:9]])
        if epoch is None or outcome is None:
            continue
        out.append((epoch, outcome))
    out.sort(key=lambda item: item[0])
    return out


def collector_turns_level(
    entries: Optional[list[tuple[int, str]]],
    now: float,
    active: bool,
    started_at: Optional[float],
    failed_lanes: Optional[int] = None,
    window_s: float = TURNS_WINDOW_S,
    warn_s: float = TURNS_WARN_S,
    fail_s: float = TURNS_FAIL_S,
    min_failed: int = TURNS_MIN_FAILED,
) -> tuple[str, str, dict[str, Any]]:
    """turn の成否の判定。戻り値は (level, message, facts)。entries は parse_turn_lines の結果。"""
    facts: dict[str, Any] = {}
    if not active:
        return UNKNOWN, "collector の unit が active でないため判定しない（collector.round を参照）", facts
    if entries is None:
        return UNKNOWN, "turn の記録（journal）を読めない", facts
    since_start = None if started_at is None else max(0.0, now - started_at)
    facts["since_start_s"] = None if since_start is None else int(since_start)
    floor = now - window_s
    recent = [(t, o) for t, o in entries if floor <= t <= now + 60]
    facts.update({"turns": len(recent), "failed": sum(1 for _, o in recent if o == "F"),
                  "succeeded": sum(1 for _, o in recent if o == "S"), "failed_lanes_total": failed_lanes})
    if not recent:
        if since_start is not None and since_start < warn_s:
            return OK, "起動から %s。turn の記録はまだ無い（起動直後は判定を保留）" % _span_text(since_start), facts
        return UNKNOWN, "直近 %d 時間の turn の記録が無い（collector.round を参照）" % int(window_s // 3600), facts
    successes = [t for t, o in recent if o == "S"]
    last_success = max(successes) if successes else None
    if last_success is not None:
        ref = last_success
    else:
        # 窓に成功が無い。起動後の記録だけで数える（起動時刻が読めなければ窓の先頭から）。
        ref = floor if started_at is None else max(floor, started_at)
    since = max(0.0, now - ref)
    failed_after = sum(1 for t, o in recent if o == "F" and t > ref)
    facts.update({"since_success_s": int(since), "failed_since_success": failed_after,
                  "has_success": last_success is not None})
    if last_success is not None:
        scope = "最後の成功（observed / backfills）から %s" % _span_text(since)
    else:
        scope = "成功（observed / backfills）が無いまま %s" % _span_text(since)
    lanes = "" if not failed_lanes else "、失敗が続くレーン %d 件" % failed_lanes
    if failed_after >= min_failed and since >= fail_s:
        return FAIL, ("%s、その間の失敗 %d 回%s。unit は active でも Slack を読めていない疑い"
                      "（失敗の区分は journal の turn_failed の行で確認。直前に変えた実行ファイル・設定・配置も確認）" % (
                          scope, failed_after, lanes)), facts
    if failed_after >= min_failed and since >= warn_s:
        return WARN, ("%s、その間の失敗 %d 回%s。Slack の読み取りが失敗し続けている可能性"
                      "（60 分以上続くと FAIL）" % (scope, failed_after, lanes)), facts
    return OK, "%s、その間の失敗 %d 回（直近 %d 時間: turn %d 件、成功 %d 件、失敗 %d 件）" % (
        scope, failed_after, int(window_s // 3600), facts["turns"], facts["succeeded"], facts["failed"]), facts


def capacity_limits(
    installed: tuple[Optional[int], Optional[int]],
    script_mtime: Optional[float],
    started: Optional[float],
    fallback: tuple[int, int] = CAPACITY_FALLBACK_LIMITS_MIB,
) -> tuple[Optional[tuple[int, int]], Optional[tuple[int, int]]]:
    """(判定に使う上限, 次の起動から効く上限)。単位は MiB で、順は pgdata、合計。
    監視は起動した時の台本の値を使う。台本が起動より後に置かれていれば、台本の値は次の起動から効く。
    その間は効いている値を読めないので、台本の値と fallback の小さいほうで判定する。"""
    pg, agg = installed
    if pg is None or agg is None:
        return None, None
    if script_mtime is not None and started is not None and script_mtime <= started:
        return (pg, agg), None
    judged = (min(pg, fallback[0]), min(agg, fallback[1]))
    return judged, (None if judged == (pg, agg) else (pg, agg))


def capacity_size_result(kv: dict[str, str]) -> tuple[bool, str, dict[str, Any]]:
    """pgdata と合計の、上限に対する大きさ。戻り値は (WARN にするか, 文言, 事実)。"""
    limits, next_limits = capacity_limits(
        (to_int(kv.get("cap.limit_pg_mib")), to_int(kv.get("cap.limit_aggregate_mib"))),
        to_float(kv.get("cap.script_mtime")), to_float(kv.get("cap.started")))
    sizes = (("pgdata", to_int(kv.get("cap.pg_bytes")), "pg"),
             ("合計", to_int(kv.get("cap.aggregate_bytes")), "aggregate"))
    if limits is None or any(size is None for _, size, _ in sizes):
        return True, "pgdata・合計の大きさか上限を読めない（止まる前の通知が働かない）", {}
    facts: dict[str, Any] = {}
    parts, over = [], []
    for (label, size, name), limit in zip(sizes, limits):
        mib = size // 1048576
        facts["%s_mib" % name] = mib
        facts["%s_limit_mib" % name] = limit
        parts.append("%s %d／上限 %d MiB" % (label, mib, limit))
        if size * 100 > limit * 1048576 * CAPACITY_LIMIT_WARN_PERCENT:
            over.append(label)
    msg = "、".join(parts)
    if next_limits is not None:
        facts["next_pg_limit_mib"], facts["next_aggregate_limit_mib"] = next_limits
        msg += "。台本は監視の起動より新しく、次の起動から上限は pgdata %d・合計 %d MiB" % next_limits
    if over:
        msg += "。上限の %d%% を超えた：%s（上限を超えると収集と DB が止まる）" % (
            CAPACITY_LIMIT_WARN_PERCENT, "、".join(over))
    return bool(over), msg, facts


def attachment_store_level(size: Optional[int], state: Optional[str],
                           warn_bytes: int = ATTACHMENT_STORE_WARN_BYTES) -> tuple[str, str]:
    if state == "absent":
        return OK, "添付の置き場はまだ無い"
    if size is None:
        return UNKNOWN, "添付の置き場の大きさを読めない"
    gib = size / float(1 << 30)
    if size > warn_bytes:
        return WARN, "添付の置き場 %.1f GiB が %.0f GiB を超えた（C: の空きを使う。通知だけで何も止めない）" % (
            gib, warn_bytes / float(1 << 30))
    return OK, "添付の置き場 %.1f GiB" % gib


def capacity_level(
    c_free: Optional[int],
    stop_present: bool,
    receipt_age_s: Optional[float],
    floor: int = C_FLOOR_BYTES,
    warn_bytes: int = C_WARN_BYTES,
    age_warn_s: float = CAPACITY_AGE_WARN_S,
) -> tuple[str, str]:
    if c_free is None:
        return UNKNOWN, "容量監視の記録を読めない"
    gib = c_free / float(1 << 30)
    if stop_present:
        return FAIL, "容量監視が停止（stop_reason あり）。C: の空き %.1f GiB。自動で削除しない" % gib
    if c_free < floor:
        return FAIL, "C: の空き %.1f GiB が下限未満" % gib
    if c_free < warn_bytes:
        return WARN, "C: の空き %.1f GiB が %.0f GiB 未満（下限を切ると収集と DB が止まる）" % (
            gib, warn_bytes / float(1 << 30))
    if receipt_age_s is not None and receipt_age_s > age_warn_s:
        return WARN, "容量監視の記録が %d 秒更新されていない" % receipt_age_s
    return OK, "C: の空き %.1f GiB" % gib


def public_level(root: Optional[str], me: Optional[str], local_web: Optional[str],
                 tunnel: Optional[str]) -> tuple[str, str, str]:
    """公開URLの判定。戻り値は (level, message, hint)。hint は web / tunnel / edge / unknown。"""
    if root is None:
        return UNKNOWN, "公開URLを確認できない（ネットワーク側）", "unknown"
    if root == "200" and me == "401":
        return OK, "公開URL / は 200、/api/v1/me は 401（未ログインの期待どおり）", "none"
    if root != "200":
        if local_web is None or tunnel is None:
            return UNKNOWN, "公開URLが %s。WSL 内の確認が未実施" % root, "unknown"
        if local_web != "200":
            return FAIL, "公開URLが %s。WSL 内の web（8086）も応答しない" % root, "web"
        if tunnel != "200":
            return FAIL, "公開URLが %s。WSL 内の web は正常、トンネルが未接続" % root, "tunnel"
        return FAIL, "公開URLが %s。WSL 内は正常（Cloudflare 側か経路の問題）" % root, "edge"
    return WARN, "公開URL / は 200 だが、/api/v1/me が %s（想定は 401）" % me, "unknown"


# ---------------------------------------------------------------------------
# 収集（外部接続は Context 経由。テストでは runner と http_get を差し替える）
# ---------------------------------------------------------------------------


def curl_code(url: str) -> str:
    try:
        cp = subprocess.run(
            ["curl", "-s", "-o", "/dev/null", "-m", "20", "-w", "%{http_code}", url],
            capture_output=True, timeout=30, check=False, stdin=subprocess.DEVNULL,
        )
        return cp.stdout.decode("ascii", "replace").strip() or "000"
    except (OSError, subprocess.TimeoutExpired):
        return "000"


@dataclass
class Options:
    ssh_timeout: int = 60
    collector_warn_s: float = COLLECTOR_WARN_S
    watchdog_age_warn_s: float = WATCHDOG_AGE_WARN_S
    keepalive_exit_warn_s: float = KEEPALIVE_EXIT_WARN_S
    turns_warn_s: float = TURNS_WARN_S
    turns_fail_s: float = TURNS_FAIL_S
    turns_min_failed: int = TURNS_MIN_FAILED
    resource_age_warn_s: float = RESOURCE_AGE_WARN_S
    admission_warn_hours: tuple[float, float, float] = ADMISSION_WARN_HOURS
    membership_warn_h: float = MEMBERSHIP_WARN_HOURS
    directory_warn_h: float = DIRECTORY_WARN_HOURS
    directory_fail_h: float = DIRECTORY_FAIL_HOURS
    attach_warn_days: float = ATTACH_WARN_DAYS
    attach_fail_days: float = ATTACH_FAIL_DAYS
    clock_warn_s: float = CLOCK_WARN_S
    clock_fail_s: float = CLOCK_FAIL_S
    win_host: str = HOST_WIN
    wsl_host: str = HOST_WSL


def host_args(opts: Options) -> str:
    """既定と違う接続先のときだけ、復旧・診断の「次:」のコマンドへ足す引数。既定なら空。"""
    parts = []
    if opts.win_host != HOST_WIN:
        parts.append("--win-host %s" % opts.win_host)
    if opts.wsl_host != HOST_WSL:
        parts.append("--wsl-host %s" % opts.wsl_host)
    return " ".join(parts)


def with_host_args(cmd: str, opts: Options) -> str:
    """「次:」のコマンドが slacklogger_recover.py / slacklogger_health.py なら、接続先の引数を足す。

    足さないと、別の接続先を診断した結果の提案を、そのまま実行すると既定の接続先（本番）に向かってしまう。
    """
    extra = host_args(opts)
    if not extra:
        return cmd
    for script in ("slacklogger_recover.py", "slacklogger_health.py"):
        if script in cmd:
            return cmd.replace(script, "%s %s" % (script, extra), 1)
    return cmd


class Context:
    """1回の診断で ssh を一度ずつだけ行うためのキャッシュ。"""

    def __init__(self, runner: Runner, opts: Options, now: Callable[[], float] = time.time,
                 http_get: Callable[[str], str] = curl_code,
                 backup_mtime: Callable[[], Optional[float]] = newest_backup_mtime,
                 attach_runs: Callable[[], Optional[dict[str, Any]]] = read_attachment_runs,
                 backup_status: Optional[Callable[[], Optional[dict[str, Any]]]] = None,
                 sync_runs: Callable[[], Optional[dict[str, dict[str, Any]]]] = read_attachment_sync_runs,
                 disk_free: Callable[[], Optional[int]] = read_attachment_disk) -> None:
        self.sync_runs = sync_runs
        self.disk_free = disk_free
        self._sync: Any = False
        self.backup_status = backup_status
        self.runner = runner
        self.opts = opts
        self.now = now
        self.http_get = http_get
        self.backup_mtime = backup_mtime
        self.attach_runs = attach_runs
        self._win: Optional[dict[str, Any]] = None
        self._snap: Optional[dict[str, Any]] = None
        self.wsl_running: Optional[bool] = None

    def attachment_sync(self) -> Optional[dict[str, dict[str, Any]]]:
        if self._sync is False:
            self._sync = self.sync_runs()
        return self._sync

    def win(self) -> dict[str, Any]:
        if self._win is None:
            self._win = self._collect_win()
        return self._win

    def _collect_win(self) -> dict[str, Any]:
        res: dict[str, Any] = {"ssh": None, "wsl_running": None, "keepalive": None,
                               "watchdog": None, "watchdog_age_s": None, "watchdog_state": None,
                               "keepalive_probe": None}
        host, timeout = self.opts.win_host, self.opts.ssh_timeout
        p = self.runner(host, CMD_WSL_LIST, timeout=timeout)
        res["ssh"] = ssh_category(p)
        if res["ssh"] == "ok":
            res["wsl_running"] = wsl_running_has(p.stdout, WSL_DISTRO)
        self.wsl_running = res["wsl_running"]
        res["keepalive"] = _task_exists(self.runner(host, CMD_KEEPALIVE_QUERY, timeout=timeout))
        res["watchdog"] = _task_exists(self.runner(host, CMD_WATCHDOG_QUERY, timeout=timeout))
        if res["ssh"] == "ok" and res["watchdog"] is not False:
            # Watchdog が無い構成（Keepalive のみ）では、記録のファイルも無いので読まない。
            log = self.runner(host, CMD_WATCHDOG_LOG, timeout=timeout)
            lines = log.stdout.decode("utf-8", "replace").strip().splitlines() if ssh_category(log) == "ok" else []
            parsed = parse_watchdog_tail(lines[-1], self.now()) if lines else None
            if parsed is not None:
                res["watchdog_age_s"], res["watchdog_state"] = int(parsed[0]), parsed[1]
        if res["ssh"] == "ok" and res["keepalive"] is True:
            probe = self.runner(host, CMD_KEEPALIVE_PROBE, timeout=timeout)
            if ssh_category(probe) == "ok":
                res["keepalive_probe"] = parse_keepalive_probe(probe.stdout.decode("utf-8", "replace"))
        return res

    def wsl(self) -> dict[str, Any]:
        if self._snap is None:
            self._snap = self._collect_wsl()
        return self._snap

    def _collect_wsl(self) -> dict[str, Any]:
        win = self.win()
        if win["ssh"] != "ok":
            # WSL は Windows 機を経由して接続するため、Windows に届かなければ WSL も未確認にする。
            return {"category": "win_unreachable"}
        if win["wsl_running"] is False:
            return {"category": "not_running"}
        t0 = self.now()  # 時計の比較（clock_skew_bounds）用に、ssh の前後の NixOS の時刻を持つ
        p = self.runner(self.opts.wsl_host, bash_command(WSL_SNAPSHOT_SH), timeout=self.opts.ssh_timeout * 2)
        t1 = self.now()
        category = ssh_category(p)
        if category != "ok":
            return {"category": category}
        text = p.stdout.decode("utf-8", "replace")
        return {"category": "ok", "kv": parse_kv_lines(text), "rows": parse_db_rows(text),
                "turns": parse_turn_lines(text), "updates": parse_update_lines(text), "local_window": (t0, t1)}


def _task_exists(p: Proc) -> Optional[bool]:
    if ssh_category(p) == "ok":
        return True
    if p.rc == 1 and not p.timed_out:
        return False
    return None


def _wsl_unavailable(snap: dict[str, Any], key: str, title: str) -> Optional[Check]:
    category = snap.get("category")
    if category == "ok":
        return None
    if category == "not_running":
        return Check(key, title, UNKNOWN, "WSL 停止中のため未確認（win.wsl を参照）")
    if category == "win_unreachable":
        return Check(key, title, UNKNOWN, "Windows 機に接続できないため未確認（win.ssh を参照）")
    return Check(key, title, UNKNOWN, "WSL に接続できず未確認（区分: %s）" % category)


def _rows(snap: dict[str, Any], tag: str) -> Optional[list[str]]:
    rows = snap.get("rows", {}).get(tag)
    if not rows:
        return None
    return rows[0]


def _admission(ctx: Context) -> tuple[str, str, dict[str, Any]]:
    snap = ctx.wsl()
    row = _rows(snap, "adm") if snap.get("category") == "ok" else None
    if row is None or len(row) < 4:
        note = "（db.readonly を参照）" if snap.get("kv", {}).get("db.adm.rc") == "no_readonly" else ""
        return UNKNOWN, "収集許可（admission）を読めない%s" % note, {}
    n, flags, remaining, expired = to_int(row[0]), to_int(row[1]), to_float(row[2]), to_int(row[3])
    level, msg = admission_level(n, flags, remaining, expired, ctx.opts.admission_warn_hours)
    facts = {"rows": n, "flags_true": flags, "remaining_h": remaining, "expired": expired}
    return level, msg, facts


# ---------------------------------------------------------------------------
# 各チェック
# ---------------------------------------------------------------------------


def check_win_ssh(ctx: Context) -> Check:
    host = ctx.opts.win_host
    key, title = "win.ssh", "Windows 機（%s）への接続" % host
    category = ctx.win()["ssh"]
    if category == "ok":
        return Check(key, title, OK, "接続 OK")
    return Check(key, title, UNKNOWN, "接続できず（区分: %s）。電源・ネットワーク・ssh 鍵を確認" % category,
                 {"category": category}, ["ssh -o BatchMode=yes %s true" % host])


def check_win_wsl(ctx: Context) -> Check:
    key, title = "win.wsl", "WSL（%s）の起動状態" % WSL_DISTRO
    running = ctx.win()["wsl_running"]
    if running is None:
        return Check(key, title, UNKNOWN, "状態を確認できず（win.ssh を参照）")
    if running:
        return Check(key, title, OK, "%s 起動中" % WSL_DISTRO, {"running": True})
    return Check(key, title, FAIL, "WSL が停止中。Keepalive タスクが動いていない可能性", {"running": False},
                 ["%s --step wsl-start" % RECOVER,
                  "%s --step wsl-start --apply   # Keepalive を手動起動（Tier1）" % RECOVER])


def check_win_tasks(ctx: Context) -> Check:
    """Keepalive と Watchdog の両方がある構成と、Keepalive だけの構成（Watchdog タスクが無い）を見分けて判定する。"""
    key, title = "win.tasks", "Keepalive / Watchdog タスクと見張りの記録"
    win = ctx.win()
    host = ctx.opts.win_host
    probe = win.get("keepalive_probe")
    facts: dict[str, Any] = {"keepalive": win["keepalive"], "watchdog": win["watchdog"],
                             "watchdog_age_s": win["watchdog_age_s"], "watchdog_state": win["watchdog_state"]}
    if win["keepalive"] is False:
        return Check(key, title, FAIL, "Keepalive タスクが未登録（WSL が自動起動しない）", facts,
                     ["ssh %s 'schtasks /query /tn \"%s\"'" % (host, KEEPALIVE_TASK)])
    if win["keepalive"] is None:
        return Check(key, title, UNKNOWN, "Keepalive の登録を確認できず", facts)
    if win["watchdog"] is False:
        title = "Keepalive タスクとループ（Watchdog なし）"
        facts = {"layout": "keepalive_only", "keepalive": True, "watchdog": False}
        if probe is not None:
            facts.update({k: probe.get(k) for k in (
                "state", "loops", "wsl_children", "loop_age_s", "log_present",
                "last_exit_age_s", "last_exit_code", "last_exit_elapsed_s", "restarts")})
        level, msg = keepalive_only_level(probe, ctx.opts.keepalive_exit_warn_s)
        next_cmd: list[str] = []
        if level != OK:
            next_cmd = ["ssh %s 'schtasks /query /tn \"%s\" /v /fo LIST'   # 読むだけ（手順: "
                        "docs/ops/persistent-services-and-keepalive.md §5.7）" % (host, KEEPALIVE_TASK)]
        return Check(key, title, level, msg, facts, next_cmd)
    facts["layout"] = "keepalive_watchdog"
    age = win["watchdog_age_s"]
    if age is None:
        return Check(key, title, WARN, "Watchdog のログを読めない", facts)
    if age > ctx.opts.watchdog_age_warn_s:
        return Check(key, title, WARN, "Watchdog の最終記録が %d 秒前（5分間隔の想定を超過）" % age, facts)
    return Check(key, title, OK, "Keepalive 登録あり。Watchdog の最終記録 %d 秒前（%s）" % (age, win["watchdog_state"]), facts)


def check_wsl_ssh(ctx: Context) -> Check:
    host = ctx.opts.wsl_host
    key, title = "wsl.ssh", "WSL（%s）への接続（ProxyJump 経由）" % host
    snap = ctx.wsl()
    category = snap.get("category")
    if category == "ok":
        return Check(key, title, OK, "接続 OK")
    if category in ("not_running", "win_unreachable"):
        return _wsl_unavailable(snap, key, title) or Check(key, title, UNKNOWN, "未確認")
    return Check(key, title, FAIL, "WSL に接続できない（区分: %s）" % category, {"category": category},
                 ["ssh -o BatchMode=yes %s true" % host])


def check_wsl_linger(ctx: Context) -> Check:
    key, title = "wsl.linger", "linger（ログオン無しでも user unit を動かす設定）"
    skip = _wsl_unavailable(ctx.wsl(), key, title)
    if skip:
        return skip
    value = ctx.wsl()["kv"].get("linger")
    if value == "yes":
        return Check(key, title, OK, "linger 有効")
    return Check(key, title, WARN, "linger が有効でない（ログオン無しでは user unit が止まる）", {"linger": value},
                 ["（要承認・手動。手順: docs/ops/recovery-playbook.md）loginctl enable-linger slackdev"])


def check_system_units(ctx: Context) -> Check:
    key, title = "wsl.system", "system unit（bao / postgres / capacity / collector）"
    skip = _wsl_unavailable(ctx.wsl(), key, title)
    if skip:
        return skip
    kv = ctx.wsl()["kv"]
    states = {u: kv.get("sys.%s.active" % u) for u in SYSTEM_UNITS}
    restarts = {_SYS_SHORT[u]: to_int(kv.get("sys.%s.nrestarts" % u)) for u in SYSTEM_UNITS}
    stopped = [_SYS_SHORT[u] for u in SYSTEM_UNITS if states[u] != "active"]
    facts = {"active": len(SYSTEM_UNITS) - len(stopped), "nrestarts": restarts}
    if not stopped:
        return Check(key, title, OK, "4 本すべて active", facts)
    return Check(key, title, FAIL, "停止中: %s（root 権限が必要。承認が要る）" % ", ".join(stopped), facts,
                 ["%s --tier 2 --step system-start %s" % (RECOVER, APPROVAL_ARG)])


def check_user_units(ctx: Context) -> Check:
    key, title = "wsl.user", "unit（directory / membership / avatars / web / tunnel）"
    skip = _wsl_unavailable(ctx.wsl(), key, title)
    if skip:
        return skip
    kv = ctx.wsl()["kv"]
    stopped, missing, transient = [], [], []
    facts: dict[str, Any] = {}
    for unit in USER_UNITS:
        short = unit.replace("slacklogger-", "")
        active = kv.get("usr.%s.active" % unit)
        source = kv.get("usr.%s.source" % unit)
        facts[short] = {"active": active, "source": source, "restarts": to_int(kv.get("usr.%s.nrestarts" % unit))}
        if active != "active":
            stopped.append(short)
            if kv.get("usr.%s.unitfile" % unit) != "yes":
                missing.append(short)
        if source == "transient":
            transient.append(short)
    if missing:
        return Check(key, title, FAIL, "停止中で定義ファイルも無い: %s（手順書の定義で再作成が必要）" % ", ".join(missing),
                     facts, ["%s --step user-units   # 定義が無いものは実行されない" % RECOVER])
    if stopped:
        return Check(key, title, FAIL, "停止中: %s" % ", ".join(stopped), facts,
                     ["%s --step user-units --apply   # 起動順に起動（Tier1）" % RECOVER])
    if transient:
        return Check(key, title, WARN, "transient（WSL 再起動で消える）: %s" % ", ".join(transient), facts)
    return Check(key, title, OK, "5 本すべて active、永続定義", facts)


def os_users_level(kv: dict[str, str]) -> tuple[str, str, dict[str, Any]]:
    """サービスの利用者の分離。切り替えの前は OK。"""
    switched = kv.get("osu.switched")
    system_units = [u.replace("slacklogger-", "") for u in USER_UNITS if kv.get("usr.%s.scope" % u) == "system"]
    if switched is None:
        return UNKNOWN, "利用者の分離の状態を読めない", {}
    if switched == "no":
        if system_units:
            return FAIL, "切り替えの印が無いのに system unit がある: %s（切り替えか戻しの途中の疑い）" % ", ".join(
                system_units), {"switched": False, "system_units": len(system_units)}
        return OK, "切り替え前（全サービスが slackdev）", {"switched": False}
    mismatch = kv.get("osu.mismatch", "").split()
    interop, mnt_c = kv.get("osu.interop"), kv.get("osu.mnt_c", "")
    facts = {"switched": True, "mismatch": len(mismatch), "system_units": len(system_units),
             "interop": interop, "mnt_c_mode": mnt_c}
    problems = []
    if len(system_units) != len(USER_UNITS):
        problems.append("user unit のままのものがある")
    if mismatch:
        problems.append("専用の利用者で動いていない: %s" % ", ".join(mismatch))
    if interop != "disabled":
        problems.append("WSL の interop が止まっていない（root になれる経路）")
    if mnt_c and not re.fullmatch(r"[0-7]?[0-7]00", mnt_c):
        problems.append("/mnt/c を root 以外が開ける")
    if problems:
        return FAIL, "。".join(problems), facts
    return OK, "7 本が専用の利用者。interop は停止、/mnt/c は root だけ", facts


def check_os_users(ctx: Context) -> Check:
    key, title = "wsl.os_users", "サービスの利用者の分離"
    skip = _wsl_unavailable(ctx.wsl(), key, title)
    if skip:
        return skip
    level, msg, facts = os_users_level(ctx.wsl()["kv"])
    next_cmd = [] if level == OK else ["（root での確認と対処は docs/ops/os-users.md。変える操作は承認が要る）"]
    return Check(key, title, level, msg, facts, next_cmd)


def capacity_result(ctx: Context) -> tuple[str, str, dict[str, Any]]:
    """容量監視の記録（WSL 内の receipt）から、判定・文言・事実を作る。復旧側と共有する。"""
    kv = ctx.wsl()["kv"]
    c_free = to_int(kv.get("cap.c_free_bytes"))
    stop = kv.get("cap.stop") == "present"
    observed = to_float(kv.get("cap.observed_unix"))
    age = None if observed is None else ctx.now() - observed
    level, msg = capacity_level(c_free, stop, age)
    facts = {"c_free_gib": None if c_free is None else round(c_free / float(1 << 30), 1),
             "stop_reason_present": stop, "receipt_age_s": None if age is None else int(age)}
    if c_free is None or level == FAIL:
        return level, msg, facts
    size_warn, size_msg, size_facts = capacity_size_result(kv)
    facts.update(size_facts)
    if size_warn:
        level = WARN
    return level, "%s。%s" % (msg, size_msg), facts


def check_capacity(ctx: Context) -> Check:
    key, title = "wsl.capacity", "容量監視（C: の空き・上限に対する大きさ・停止の有無・記録の新しさ）"
    skip = _wsl_unavailable(ctx.wsl(), key, title)
    if skip:
        return skip
    level, msg, facts = capacity_result(ctx)
    next_cmd = []
    if level != OK:
        next_cmd = ["ssh %s 'df -B1 /mnt/c | tail -n 1'   # C: の空きを読むだけ" % ctx.opts.wsl_host,
                    "（自動で削除しない。手順: docs/ops/restart-after-wsl-or-capacity-stop.md §4）"]
    return Check(key, title, level, msg, facts, next_cmd)


def check_attachment_store(ctx: Context) -> Check:
    key, title = "wsl.attachment_store", "添付の置き場の大きさ（07PC）"
    skip = _wsl_unavailable(ctx.wsl(), key, title)
    if skip:
        return skip
    kv = ctx.wsl()["kv"]
    size, state = to_int(kv.get("attstore.bytes")), kv.get("attstore.state")
    level, msg = attachment_store_level(size, state)
    facts = {"size_gib": None if size is None else round(size / float(1 << 30), 1), "absent": state == "absent"}
    next_cmd = [] if level == OK else [
        "ssh %s 'du -sxB1 %s; df -B1 /mnt/c | tail -n 1'   # 読むだけ" % (ctx.opts.wsl_host, ATTACHMENT_STORE_DIR)]
    return Check(key, title, level, msg, facts, next_cmd)


def check_web_local(ctx: Context) -> Check:
    key, title = "wsl.web", "web（WSL 内 127.0.0.1:8086）"
    skip = _wsl_unavailable(ctx.wsl(), key, title)
    if skip:
        return skip
    code = ctx.wsl()["kv"].get("web.local")
    if code == "200":
        return Check(key, title, OK, "HTTP 200")
    return Check(key, title, FAIL, "HTTP %s（web が応答しない）" % code, {"http": code},
                 ["%s --step user-units --apply" % RECOVER])


def check_tunnel(ctx: Context) -> Check:
    key, title = "wsl.tunnel", "トンネル（cloudflared の接続状態）"
    skip = _wsl_unavailable(ctx.wsl(), key, title)
    if skip:
        return skip
    code = ctx.wsl()["kv"].get("tunnel.ready")
    if code == "200":
        return Check(key, title, OK, "cloudflared の ready が 200（接続済み）")
    return Check(key, title, FAIL, "cloudflared の ready が %s（未接続の疑い）" % code, {"http": code},
                 ["%s --step user-units --apply" % RECOVER])


def check_db_readonly(ctx: Context) -> Check:
    key, title = "db.readonly", "DB の読み取り専用の接続（slacklogger_readonly）"
    snap = ctx.wsl()
    if snap.get("category") != "ok":
        return _wsl_unavailable(snap, key, title) or Check(key, title, UNKNOWN, "未確認")
    rc = snap["kv"].get("db.ro.rc")
    row = _rows(snap, "ro")
    level, msg = readonly_level(rc, row)
    facts: dict[str, Any] = {"rc": rc}
    if row is not None and len(row) >= 4:
        facts.update({"identity": row[0] == "t", "elevated": row[1] != "f", "writable": to_int(row[2]),
                      "default_read_only": row[3] == "on"})
    next_cmd = []
    if level != OK:
        next_cmd = ["python3 -B scripts/ops/readonly-role/render.py check | ssh %s 'PGSERVICEFILE=$HOME/.config/slacklogger/readonly/pg_service.conf "
                    "psql service=slacklogger_readonly -X -q -f -'   # 権限の検査（読むだけ。%s）" % (ctx.opts.wsl_host, _READONLY_DOC),
                    "（ロールと接続の設定の作成・付け直しは利用者の承認後。%s）" % _READONLY_DOC]
    return Check(key, title, level, msg, facts, next_cmd)


def check_admission(ctx: Context) -> Check:
    key, title = "db.admission", "収集許可（admission）の残り時間"
    level, msg, facts = _admission(ctx)
    if level == UNKNOWN:
        return Check(key, title, UNKNOWN, msg, facts)
    next_cmd: list[str] = []
    if level in (WARN, FAIL):
        next_cmd = [
            "docs/ops/admission-renewal-runbook.md §5（facts 取得と生成は承認後）",
            "%s --tier 2 --step admission-dry --admission-dir <WSL の out ディレクトリ> %s" % (RECOVER, APPROVAL_ARG),
        ]
    return Check(key, title, level, msg, facts, next_cmd)


def check_membership(ctx: Context) -> Check:
    key, title = "db.membership", "参加情報（membership）の鮮度"
    snap = ctx.wsl()
    if snap.get("category") != "ok":
        return _wsl_unavailable(snap, key, title) or Check(key, title, UNKNOWN, "未確認")
    sync = _rows(snap, "msync")
    active = _rows(snap, "mact")
    if sync is None or active is None or len(sync) < 3 or len(active) < 3:
        return Check(key, title, UNKNOWN, "参加情報の鮮度を読めない（db.readonly を参照）",
                     {"rc_msync": snap["kv"].get("db.msync.rc"), "rc_mact": snap["kv"].get("db.mact.rc")})
    level, msg = membership_level(
        to_int(sync[0]), to_int(sync[1]), to_float(sync[2]),
        to_int(active[0]), to_int(active[1]), to_float(active[2]),
        ctx.opts.membership_warn_h,
    )
    facts = {"sync_rows": to_int(sync[0]), "sync_min_remaining_h": to_float(sync[2]),
             "active_members_rows": to_int(active[0]), "active_expired": to_int(active[1]),
             "active_min_remaining_h": to_float(active[2])}
    next_cmd = []
    if level != OK:
        next_cmd = ["%s --only wsl.user   # membership unit を含む user unit の状態を確認" % HEALTH]
    return Check(key, title, level, msg, facts, next_cmd)


def check_directory(ctx: Context) -> Check:
    key, title = "db.directory", "利用者登録（directory）の鮮度"
    snap = ctx.wsl()
    if snap.get("category") != "ok":
        return _wsl_unavailable(snap, key, title) or Check(key, title, UNKNOWN, "未確認")
    row = _rows(snap, "dir")
    if row is None or len(row) < 6:
        return Check(key, title, UNKNOWN, "利用者登録の鮮度を読めない（db.readonly を参照。rc=%s）" % snap["kv"].get("db.dir.rc"))
    state_n, state_expired, state_min = to_int(row[0]), to_int(row[1]), to_float(row[2])
    acc_n, acc_expired, acc_min = to_int(row[3]), to_int(row[4]), to_float(row[5])
    level, msg = directory_level(state_n, state_expired, state_min, acc_n, acc_expired, acc_min,
                                 ctx.opts.directory_warn_h, ctx.opts.directory_fail_h)
    facts = {"state_rows": state_n, "state_expired": state_expired, "state_min_remaining_h": state_min,
             "eligible_accounts": acc_n, "accounts_expired": acc_expired, "accounts_min_remaining_h": acc_min}
    next_cmd = []
    if level in (WARN, FAIL):
        next_cmd = ["%s --only wsl.user   # directory unit（slacklogger-team-directory）の状態を確認" % HEALTH,
                    "（unit の出力は残らない。原因の確認は docs/ops/persistent-services-and-keepalive.md の周期と期限、"
                    "docs/slack-login.md を参照）"]
    return Check(key, title, level, msg, facts, next_cmd)


def check_attachment_retirements(ctx: Context) -> Check:
    # 本番では削除待ちを処理しないので、行は公開し直した後も残る（docs/attachments.md の「残すもの」）。
    # 保存済みに戻っていない添付があるときだけ知らせる。その添付は Web に出ない。
    key, title = "db.attachment_retirements", "添付の本体の削除待ち"
    snap = ctx.wsl()
    if snap.get("category") != "ok":
        return _wsl_unavailable(snap, key, title) or Check(key, title, UNKNOWN, "未確認")
    row = _rows(snap, "retire")
    count, hidden = (to_int(row[0]), to_int(row[1])) if row and len(row) == 2 else (None, None)
    if snap["kv"].get("db.retire.rc") != "0" or count is None or hidden is None:
        return Check(key, title, UNKNOWN, "削除待ちの件数を読めない（db.readonly を参照。rc=%s）" % snap["kv"].get("db.retire.rc"))
    facts = {"rows": count, "not_ready": hidden}
    if count == 0:
        return Check(key, title, OK, "file_object_retirements は 0 件", facts)
    if hidden == 0:
        return Check(key, title, OK,
                     "file_object_retirements は %d 件で、該当する添付はすべて保存済みに戻っている" % count, facts)
    return Check(key, title, WARN,
                 "file_object_retirements が %d 件。うち添付 %d 件は保存済みに戻っておらず、Web に出ない。"
                 "本体を消す処理は動かさない。次の取り込みの後も残る場合は "
                 "docs/ops/attachment-storage-runbook.md の対処を行う" % (count, hidden), facts)


def check_attachment_ledger(ctx: Context) -> Check:
    # 保留の理由ごとの件数と、07PC の保存先を読み戻して照合した時刻（verified_at）の古さ。
    # 保留は取り込みの通常の結果なので、件数だけでは WARN にしない。
    # 一度公開した後に大きさが変わり、新しい版が保存されていない添付は、Web に出ないので WARN にする。
    key, title = "db.attachment_ledger", "添付の台帳（保留と読み戻し）"
    snap = ctx.wsl()
    if snap.get("category") != "ok":
        return _wsl_unavailable(snap, key, title) or Check(key, title, UNKNOWN, "未確認")
    present = _rows(snap, "ledgerp")
    if snap["kv"].get("db.ledgerp.rc") != "0" or present is None:
        return Check(key, title, UNKNOWN, "台帳の表の有無を読めない（db.readonly を参照。rc=%s）" % snap["kv"].get("db.ledgerp.rc"))
    if to_int(present[0]) == 0:
        return Check(key, title, OK, "台帳の表は無い（添付の反映前）", {"present": False})
    row = _rows(snap, "ledger")
    counts = [to_int(value) for value in row[:7]] if row and len(row) == 9 else [None]
    outdated = to_int(row[8]) if row and len(row) == 9 else None
    if snap["kv"].get("db.ledger.rc") != "0" or None in counts or outdated is None:
        return Check(key, title, UNKNOWN, "台帳の件数を読めない（rc=%s）。0024 を当てた後は、読み取り専用のロールの "
                     "apply が要る（docs/ops/readonly-db-role.md）" % snap["kv"].get("db.ledger.rc"))
    published, no_file_row, unresolved, not_ready, quarantined, stored_only, unverified = counts
    oldest = to_float(row[7])
    facts = {"present": True, "published": published, "held_no_file_row": no_file_row,
             "held_unresolved": unresolved, "held_not_ready": not_ready, "held_quarantined": quarantined,
             "held_stored_only": stored_only, "unverified": unverified, "oldest_verified_days": oldest,
             "new_size_not_stored": outdated}
    if sum(counts[:6]) == 0:
        return Check(key, title, OK, "台帳は空", facts)
    message = ("公開 %d 件。現在の版の保留 %d 件（添付の行なし %d、未解決 %d、公開前 %d）。隔離 %d 件、"
               "保管のみ %d 件" % (published, no_file_row + unresolved + not_ready, no_file_row, unresolved,
                               not_ready, quarantined, stored_only))
    problems = []
    if unverified:
        problems.append("読み戻しの記録が無い行が %d 件" % unverified)
    if oldest is not None and oldest > LEDGER_VERIFY_WARN_DAYS:
        problems.append("読み戻しから %d 日を超える行がある（最も古いものは %.0f 日前）"
                        % (int(LEDGER_VERIFY_WARN_DAYS), oldest))
    next_cmd = []
    if problems:
        next_cmd.append("journalctl --user -u slacklogger-attachments-copy-verify.service --since -30days "
                        "--no-pager | tail -n 20   # 週次の照合の件数と区分だけが出る")
    if outdated:
        problems.append("大きさが変わり、新しい版を保存していない添付が %d 件（Web に出ない。次の日次の取得と"
                        "取り込みの後も残る場合は docs/ops/attachment-storage-runbook.md §8）" % outdated)
        next_cmd.append("journalctl --user -u slack-attachment-db-refresh.service -u "
                        "slacklogger-attachments-send.service --since -2days --no-pager | tail -n 40"
                        "   # 日次の取得と送りの件数と区分")
    if not problems:
        if oldest is not None:
            message += "。最も古い読み戻しは %.0f 日前" % oldest
        return Check(key, title, OK, message, facts)
    return Check(key, title, WARN, "%s。%s" % ("。".join(problems), message), facts, next_cmd)


def check_collector_round(ctx: Context) -> Check:
    key, title = "collector.round", "collector の最新ラウンド"
    skip = _wsl_unavailable(ctx.wsl(), key, title)
    if skip:
        return skip
    kv = ctx.wsl()["kv"]
    active = kv.get("sys.%s.active" % COLLECTOR_UNIT) == "active"
    epoch = to_float(kv.get("collector.epoch"))
    summary = parse_collector_summary("slack-collect-public: " + kv.get("collector.summary", "")) or {}
    age = None if epoch is None else ctx.now() - epoch
    level, msg = collector_level(active, age, ctx.opts.collector_warn_s)
    facts = {"round": summary.get("round"), "blocked_lanes_total": summary.get("blocked_lanes_total"),
             "failed_lanes_total": summary.get("failed_lanes_total"),
             "pending_lanes_total": summary.get("pending_lanes_total"),
             "all_backfills_complete": summary.get("all_backfills_complete"),
             "age_s": None if age is None else int(age)}
    next_cmd = []
    if level == FAIL:
        next_cmd = ["ssh %s 'systemctl is-active %s'" % (ctx.opts.wsl_host, COLLECTOR_UNIT),
                    "%s --tier 2 --step system-start %s" % (RECOVER, APPROVAL_ARG)]
    return Check(key, title, level, msg, facts, next_cmd)


def check_collector_turns(ctx: Context) -> Check:
    key, title = "collector.turns", "collector の turn の成否（Slack を読めているか）"
    skip = _wsl_unavailable(ctx.wsl(), key, title)
    if skip:
        return skip
    snap = ctx.wsl()
    kv = snap["kv"]
    active = kv.get("sys.%s.active" % COLLECTOR_UNIT) == "active"
    # 時刻は WSL の時計で揃える（journal と起動時刻が同じ時計。WSL の時計のずれの影響を受けない）。
    now = to_float(kv.get("now_epoch")) or ctx.now()
    summary = parse_collector_summary("slack-collect-public: " + kv.get("collector.summary", "")) or {}
    level, msg, facts = collector_turns_level(
        snap.get("turns"), now, active, to_float(kv.get("collector.started")), summary.get("failed_lanes_total"),
        warn_s=ctx.opts.turns_warn_s, fail_s=ctx.opts.turns_fail_s, min_failed=ctx.opts.turns_min_failed)
    next_cmd: list[str] = []
    if level in (WARN, FAIL):
        next_cmd = [
            "ssh %s 'systemctl show -p ActiveEnterTimestamp,NRestarts %s'   # 起動時刻と再起動回数（読むだけ）" % (
                ctx.opts.wsl_host, COLLECTOR_UNIT),
            "ssh %s 'journalctl -u %s --since=-3h -o cat | grep turn_failed | sort | uniq -c'   # 失敗の区分（読むだけ）" % (
                ctx.opts.wsl_host, COLLECTOR_UNIT),
            "（区分を確かめ、直前に配置・変更した実行ファイル、設定、token の配置も確認する。"
            "手順: docs/ops/staged-rollout-runbook.md §4 の 6）",
        ]
    return Check(key, title, level, msg, facts, next_cmd)


def check_collector_lanes(ctx: Context) -> Check:
    key, title = "collector.lanes", "collector のレーン（観測・補完の blocked / 連続失敗 / backfill）"
    snap = ctx.wsl()
    if snap.get("category") != "ok":
        return _wsl_unavailable(snap, key, title) or Check(key, title, UNKNOWN, "未確認")
    row = _rows(snap, "lanes")
    if row is None or len(row) < 5:
        return Check(key, title, UNKNOWN, "レーンの状態を読めない（rc=%s）" % snap["kv"].get("db.lanes.rc"))
    obs_b, bf_b, failing = to_int(row[0]), to_int(row[1]), to_int(row[2])
    bf_done, total = to_int(row[3]), to_int(row[4])
    admission_lvl, _, _ = _admission(ctx)
    level, msg = lanes_level(obs_b, bf_b, failing, admission_lvl)
    facts = {"observation_blocked": obs_b, "backfill_blocked": bf_b, "failing": failing,
             "backfill_complete": bf_done, "lanes_total": total}
    next_cmd = []
    if obs_b is not None and bf_b is not None and (obs_b + bf_b) > 0:
        if admission_lvl == FAIL:
            next_cmd = ["先に収集許可を更新する（上の db.admission の手順）"]
        elif bf_b > 0:
            next_cmd = ["補完の blocked は、--retry-blocked の効果の見込みを利用者と確かめてから"
                        "（docs/ops/recovery-playbook.md §3.8、§4.6）"]
    return Check(key, title, level, msg, facts, next_cmd)


def check_collector_observation(ctx: Context) -> Check:
    key, title = "collector.observation", "collector の観測レーンの blocked（理由別）"
    snap = ctx.wsl()
    if snap.get("category") != "ok":
        return _wsl_unavailable(snap, key, title) or Check(key, title, UNKNOWN, "未確認")
    row = _rows(snap, "lanes")
    if row is None or len(row) < 5:
        return Check(key, title, UNKNOWN, "観測レーンの blocked を読めない（rc=%s）" % snap["kv"].get("db.lanes.rc"))
    blocked = to_int(row[0])
    parsed = observation_reasons(snap)
    reasons, max_lag = parsed if parsed is not None else (None, None)
    admission_lvl, _, _ = _admission(ctx)
    level, msg = observation_blocked_level(blocked, reasons, max_lag, admission_lvl)
    facts = {"observation_blocked": blocked, "reasons": reasons, "max_lag_days": max_lag}
    next_cmd = []
    if level in (WARN, FAIL) and admission_lvl != FAIL:
        next_cmd = ["docs/ops/recovery-playbook.md §4.7（観測 blocked の取り直し。承認が要る。対象の UUID は WSL の読み取り SQL で得る）",
                    "docs/ops/collection-audit.md「詳しく見るもの」（scripts/ops/collection_audit.sql。読み取りのみ。"
                    "§2 に遅れたレーンの観測 blocked の理由がラベルで出る）"]
    return Check(key, title, level, msg, facts, next_cmd)


def check_collector_lag(ctx: Context) -> Check:
    key, title = "collector.lag", "collector の観測の遅れと 90 日線"
    snap = ctx.wsl()
    if snap.get("category") != "ok":
        return _wsl_unavailable(snap, key, title) or Check(key, title, UNKNOWN, "未確認")
    row = _rows(snap, "lag")
    if row is None or len(row) < 6:
        return Check(key, title, UNKNOWN, "観測の遅れを読めない（rc=%s）" % snap["kv"].get("db.lag.rc"))
    n, median_h, max_days = to_int(row[0]), to_float(row[1]), to_float(row[2])
    over_warn, over_fail, days_to_line = to_int(row[3]), to_int(row[4]), to_float(row[5])
    sched = _rows(snap, "sched")
    continuation = to_int(sched[0]) if sched and len(sched) >= 2 else None
    stale_cutoff = to_int(sched[1]) if sched and len(sched) >= 2 else None
    obs_blocked = to_int(sched[2]) if sched and len(sched) >= 3 else None
    level, msg = lag_level(n, median_h, max_days, over_warn, over_fail, days_to_line, stale_cutoff, obs_blocked)
    facts = {"lanes": n, "median_h": median_h, "max_days": max_days,
             "over_%dd" % int(LAG_WARN_DAYS): over_warn, "over_%dd" % int(LAG_FAIL_DAYS): over_fail,
             "days_to_90d_line": days_to_line, "continuation": continuation, "stale_cutoff": stale_cutoff,
             "observation_blocked": obs_blocked}
    next_cmd = []
    if level in (WARN, FAIL):
        next_cmd = ["%s --only collector   # 速度（ラウンド・観測）と blocked / failed を併せて見る" % HEALTH,
                    "ssh %s 'journalctl -u %s --since -2h --no-pager | grep -c -i ratelimit'   # 429 の有無" % (
                        ctx.opts.wsl_host, COLLECTOR_UNIT)]
    return Check(key, title, level, msg, facts, next_cmd)


def check_autoregister(ctx: Context) -> Check:
    key, title = "wsl.autoregister", "新チャンネルの自動登録 timer"
    skip = _wsl_unavailable(ctx.wsl(), key, title)
    if skip:
        return skip
    kv = ctx.wsl()["kv"]
    timer_state = kv.get("autoreg.timer")
    result = kv.get("autoreg.result") or None
    exit_code = to_int(kv.get("autoreg.exit"))
    finished = to_float(kv.get("autoreg.finished_epoch"))
    age = None if finished is None else max(0.0, ctx.now() - finished)
    level, msg = autoreg_level(timer_state, kv.get("autoreg.enabled"), result, exit_code, age)
    facts = {"timer": timer_state, "enabled": kv.get("autoreg.enabled"), "last_result": result,
             "last_exit": exit_code, "last_age_s": None if age is None else int(age)}
    next_cmd = []
    if level == WARN and timer_state not in (None, "", "active"):
        next_cmd = ["ssh %s 'export XDG_RUNTIME_DIR=/run/user/$(id -u); systemctl --user start slacklogger-auto-register.timer'"
                    "   # 意図した停止でなければ再開（docs/ops/auto-register-new-channels.md）" % ctx.opts.wsl_host]
    elif level in (WARN, FAIL):
        next_cmd = ["ssh %s 'cat ~/auto-register/status/last.json'   # 結果の区分（ID は含まない）" % ctx.opts.wsl_host]
    return Check(key, title, level, msg, facts, next_cmd)


def check_backup_age(ctx: Context) -> Check:
    key, title = "backup.age", "別置きの暗号化ダンプ（NixOS）の新しさ"
    mtime = ctx.backup_mtime()
    age = None if mtime is None else max(0.0, ctx.now() - mtime)
    level, msg = backup_level(age)
    facts = {"age_days": None if age is None else round(age / 86400.0, 1), "pattern": BACKUP_GLOB}
    next_cmd = []
    if level in (WARN, FAIL):
        next_cmd = ["python3 -B scripts/ops/k22_encrypted_dump.py dump   # 暗号化ダンプを 1 本取る（docs/recovery.md）"]
    notes, status_facts, status_next = backup_status_notes(ctx.backup_status() if ctx.backup_status else None, ctx.now())
    if notes:
        facts.update(status_facts)
        msg = "%s。%s" % (msg, "。".join(notes))
        next_cmd += [c for c in status_next if c not in next_cmd]
        if level == OK:
            level = WARN
    else:
        facts.update(status_facts)
    return Check(key, title, level, msg, facts, next_cmd)


def check_public_url(ctx: Context) -> Check:
    key, title = "public.url", "公開URL（/ と /api/v1/me）"
    root = ctx.http_get(PUBLIC_URL + "/")
    me = ctx.http_get(PUBLIC_URL + "/api/v1/me")
    snap = ctx.wsl()
    local_web = snap["kv"].get("web.local") if snap.get("category") == "ok" else None
    tunnel = snap["kv"].get("tunnel.ready") if snap.get("category") == "ok" else None
    level, msg, hint = public_level(root, me, local_web, tunnel)
    facts = {"root_http": root, "me_http": me, "local_web_http": local_web, "tunnel_http": tunnel}
    next_cmd: list[str] = []
    if hint in ("web", "tunnel"):
        next_cmd = ["%s --step user-units --apply" % RECOVER]
    elif hint == "edge":
        next_cmd = ["curl -s -o /dev/null -w '%%{http_code}' %s/   # 公開側の再確認" % PUBLIC_URL,
                    "（Cloudflare の Worker / Tunnel の状態を利用者が確認）"]
    return Check(key, title, level, msg, facts, next_cmd)


def check_custom_emoji(ctx: Context) -> Check:
    key, title = "wsl.custom_emoji", "オリジナルの絵文字の毎日の取得"
    skip = _wsl_unavailable(ctx.wsl(), key, title)
    if skip:
        return skip
    kv = ctx.wsl()["kv"]
    timer_state, result = kv.get("emoji.timer"), kv.get("emoji.result") or None
    mtime = to_float(kv.get("emoji.index_mtime"))
    age = None if mtime is None else max(0.0, ctx.now() - mtime)
    level, msg = custom_emoji_level(timer_state, kv.get("emoji.enabled"), result, age)
    facts = {"timer": timer_state, "enabled": kv.get("emoji.enabled"), "last_result": result,
             "index_age_s": None if age is None else int(age)}
    next_cmd = []
    if level == WARN:
        next_cmd = ["ssh %s 'journalctl --user -u slacklogger-custom-emoji.service --since -3days --no-pager | tail -n 20'"
                    "   # 件数と区分だけが出る。手動の実行は承認後（docs/slack-avatar-cache.md）" % ctx.opts.wsl_host]
    return Check(key, title, level, msg, facts, next_cmd)


def check_resource_log(ctx: Context) -> Check:
    key, title = "resource.log", "資源ログ（~/resource-log）の最終追記"
    skip = _wsl_unavailable(ctx.wsl(), key, title)
    if skip:
        return skip
    kv = ctx.wsl()["kv"]
    mtime = to_float(kv.get("resource.mtime"))
    if mtime is None:
        return Check(key, title, UNKNOWN, "資源ログが見つからない（%s）" % RESOURCE_LOG_GLOB)
    age = ctx.now() - mtime
    facts = {"age_s": int(age), "last_ts": kv.get("resource.ts") or None}
    if age > ctx.opts.resource_age_warn_s:
        return Check(key, title, WARN, "最終追記から %d 秒（1分間隔の想定を超過）" % age, facts)
    return Check(key, title, OK, "最終追記から %d 秒" % age, facts)


def check_clock(ctx: Context) -> Check:
    key, title = "wsl.clock", "時計（WSL と NixOS の差）"
    snap = ctx.wsl()
    if snap.get("category") != "ok":
        return _wsl_unavailable(snap, key, title) or Check(key, title, UNKNOWN, "未確認")
    kv = snap["kv"]
    window = snap.get("local_window")
    bounds = None
    if window:
        bounds = clock_skew_bounds(to_float(kv.get("now_epoch")), to_float(kv.get("now_epoch_end")), window[0], window[1])
    level, msg = clock_skew_level(bounds, ctx.opts.clock_warn_s, ctx.opts.clock_fail_s)
    facts = {"skew_low_s": None if bounds is None else round(bounds[0], 1),
             "skew_high_s": None if bounds is None else round(bounds[1], 1)}
    next_cmd = []
    if level in (WARN, FAIL):
        next_cmd = ["ssh %s 'date -u +%%FT%%TZ'; date -u +%%FT%%TZ   # WSL と NixOS の時刻を並べて読む" % ctx.opts.wsl_host,
                    "ssh %s 'w32tm /query /status'   # Windows 機の時刻同期の状態（読むだけ。時刻の合わせ直しは利用者の承認後）" % ctx.opts.win_host]
    return Check(key, title, level, msg, facts, next_cmd)


def check_updates(ctx: Context) -> Check:
    key, title = "wsl.updates", "WSL の自動更新（unattended-upgrades）と再起動の要求"
    snap = ctx.wsl()
    if snap.get("category") != "ok":
        return _wsl_unavailable(snap, key, title) or Check(key, title, UNKNOWN, "未確認")
    kv = snap["kv"]
    reboot = {"yes": True, "no": False}.get(kv.get("upd.reboot", ""))
    timer = kv.get("upd.timer") or None
    if timer is not None and not re.fullmatch(r"[a-z-]{1,16}", timer):
        timer = "unknown"
    level, msg, facts = updates_level(snap.get("updates"), reboot, to_int(kv.get("upd.reboot_pkgs")), timer, ctx.now())
    next_cmd = []
    if level == WARN:
        next_cmd = ["ssh %s 'cat /var/run/reboot-required.pkgs; tail -n 30 /var/log/apt/history.log'   # 更新されたパッケージを読む（読むだけ）"
                    % ctx.opts.wsl_host,
                    "（再起動は自分の WSL の wsl --terminate Ubuntu-24.04 だけ。利用者の承認後。"
                    "docs/ops/restart-after-wsl-or-capacity-stop.md）"]
    return Check(key, title, level, msg, facts, next_cmd)


def check_attachments(ctx: Context) -> Check:
    key, title = "attachments.fetch", "添付の日次取得（NixOS）の最後の成功"
    info = ctx.attach_runs()
    if info is None:
        return Check(key, title, UNKNOWN, "添付の日次取得の記録（user journal）を読めない")
    last_ok = info.get("last_ok")
    age = None if last_ok is None else max(0.0, ctx.now() - last_ok)
    level, msg = attachments_level(age, info.get("fail_after_ok"), info.get("timer"),
                                   ctx.opts.attach_warn_days, ctx.opts.attach_fail_days)
    facts = {"last_ok_age_h": None if age is None else round(age / 3600.0, 1),
             "failed_after_ok": info.get("fail_after_ok"), "ok_runs": info.get("ok_runs"),
             "failed_runs": info.get("failed_runs"), "timer": info.get("timer")}
    next_cmd = []
    if level in (WARN, FAIL):
        next_cmd = ["systemctl --user status %s.service %s.timer --no-pager   # 状態を読むだけ" % (ATTACH_UNIT, ATTACH_UNIT),
                    "journalctl --user -u %s.service --since -3days --no-pager | tail -n 40   # 件数と結果だけが出る" % ATTACH_UNIT,
                    "（原因を直したら、手動の実行は利用者の承認後。手順: ~/slack-attachments/README.md）"]
    return Check(key, title, level, msg, facts, next_cmd)


def attachment_sync_check(key: str, title: str, unit: str, warn_days: float,
                          fail_days: float) -> Callable[[Context], Check]:
    def check(ctx: Context) -> Check:
        runs = ctx.attachment_sync()
        if runs is None:
            return Check(key, title, UNKNOWN, "user journal か timer の状態を読めない")
        info = runs[unit]
        level, message = attachment_sync_level(info, ctx.now(), warn_days, fail_days)
        age = None if info["last_ok"] is None else round(max(0.0, ctx.now() - info["last_ok"]) / 3600.0, 1)
        facts = {"installed": info["installed"], "timer": info["timer"], "last_ok_age_h": age,
                 "failed_runs_14d": info["failed_runs"], "ok_runs_14d": info["ok_runs"],
                 "failed_after_ok": info["fail_after_ok"]}
        next_cmd = []
        if level in (WARN, FAIL):
            next_cmd = ["systemctl --user status %s.service %s.timer --no-pager   # 状態を読むだけ" % (unit, unit),
                        "journalctl --user -u %s.service --since -3days --no-pager | tail -n 40   # 件数と区分だけが出る" % unit,
                        "（手順は docs/ops/attachment-storage-runbook.md。手動の実行は利用者の承認後）"]
        return Check(key, title, level, message, facts, next_cmd)
    return check


def check_attachment_disk(ctx: Context) -> Check:
    key, title = "attachments.disk", "添付の置き場の空き（NixOS）"
    free = ctx.disk_free()
    if free is None:
        return Check(key, title, UNKNOWN, "空き容量を読めない")
    gib = free / 2**30
    facts = {"free_gib": round(gib, 1)}
    message = "空き %.0f GiB。取得は %d GiB を下回ると止まる" % (gib, int(ATTACH_DISK_FAIL_GIB))
    level = FAIL if gib < ATTACH_DISK_FAIL_GIB else WARN if gib < ATTACH_DISK_WARN_GIB else OK
    next_cmd = []
    if level != OK:
        next_cmd = ["du -sh ~/slack-attachments ~/slack-attachments-encrypted ~/slack-attachments-copy   # 読むだけ"]
    return Check(key, title, level, message, facts, next_cmd)


CHECKS: list[tuple[str, Callable[[Context], Check]]] = [
    ("win.ssh", check_win_ssh),
    ("win.wsl", check_win_wsl),
    ("win.tasks", check_win_tasks),
    ("wsl.ssh", check_wsl_ssh),
    ("wsl.linger", check_wsl_linger),
    ("wsl.system", check_system_units),
    ("wsl.user", check_user_units),
    ("wsl.os_users", check_os_users),
    ("wsl.capacity", check_capacity),
    ("wsl.attachment_store", check_attachment_store),
    ("wsl.web", check_web_local),
    ("wsl.tunnel", check_tunnel),
    ("db.readonly", check_db_readonly),
    ("db.admission", check_admission),
    ("db.membership", check_membership),
    ("db.directory", check_directory),
    ("db.attachment_retirements", check_attachment_retirements),
    ("db.attachment_ledger", check_attachment_ledger),
    ("collector.round", check_collector_round),
    ("collector.turns", check_collector_turns),
    ("collector.lanes", check_collector_lanes),
    ("collector.observation", check_collector_observation),
    ("collector.lag", check_collector_lag),
    ("wsl.autoregister", check_autoregister),
    ("wsl.custom_emoji", check_custom_emoji),
    ("public.url", check_public_url),
    ("resource.log", check_resource_log),
    ("wsl.clock", check_clock),
    ("wsl.updates", check_updates),
    ("backup.age", check_backup_age),
    ("attachments.fetch", check_attachments),
    *[(entry[0], attachment_sync_check(*entry)) for entry in ATTACH_SYNC_UNITS],
    ("attachments.disk", check_attachment_disk),
]


def run_checks(ctx: Context, only: Optional[list[str]] = None) -> list[Check]:
    results: list[Check] = []
    for key, fn in CHECKS:
        if only and not any(key.startswith(prefix) for prefix in only):
            continue
        try:
            check = fn(ctx)
            check.next_cmd = [with_host_args(cmd, ctx.opts) for cmd in check.next_cmd]
            results.append(check)
        except Exception as exc:  # 1つの判定の失敗で全体を止めない。例外の文言は出さない。
            results.append(Check(key, key, UNKNOWN, "判定中にエラー（%s）" % type(exc).__name__))
    return results


def _display_width(text: str) -> int:
    return sum(2 if unicodedata.east_asian_width(ch) in ("W", "F") else 1 for ch in text)


def _pad(text: str, width: int) -> str:
    return text + " " * max(0, width - _display_width(text))


def render_text(checks: list[Check], generated_at: str) -> str:
    lines = ["SlackLogger 診断（読み取りのみ） %s" % generated_at]
    for check in checks:
        lines.append("[%s] %s %s" % (_pad(check.level, 7), _pad(check.title, 44), redact(check.message)))
        for cmd in check.next_cmd:
            if check.level in (FAIL, WARN, UNKNOWN):
                lines.append("           次: %s" % redact(cmd))
    levels = [c.level for c in checks]
    code = exit_code_for(levels)
    overall = {0: "全て OK", 1: "WARN または不明あり", 2: "FAIL あり"}[code]
    counts = {lv: levels.count(lv) for lv in (OK, WARN, FAIL, UNKNOWN)}
    lines.append("総合: %s（終了コード %d）  OK %d / WARN %d / FAIL %d / 不明 %d" % (
        overall, code, counts[OK], counts[WARN], counts[FAIL], counts[UNKNOWN]))
    return "\n".join(lines)


def render_json(checks: list[Check], generated_at: str) -> str:
    levels = [c.level for c in checks]
    doc = {
        "generated_at": generated_at,
        "exit_code": exit_code_for(levels),
        "checks": [c.to_dict() for c in checks],
    }
    return json.dumps(doc, ensure_ascii=False, indent=2)


def main(argv: Optional[list[str]] = None, runner: Optional[Runner] = None,
         http_get: Callable[[str], str] = curl_code, now: Callable[[], float] = time.time,
         backup_mtime: Callable[[], Optional[float]] = newest_backup_mtime,
         attach_runs: Callable[[], Optional[dict[str, Any]]] = read_attachment_runs,
         backup_status: Optional[Callable[[], Optional[dict[str, Any]]]] = None,
         sync_runs: Callable[[], Optional[dict[str, dict[str, Any]]]] = read_attachment_sync_runs,
         disk_free: Callable[[], Optional[int]] = read_attachment_disk) -> int:
    parser = argparse.ArgumentParser(description="SlackLogger の1コマンド診断（読み取り専用）")
    parser.add_argument("--json", action="store_true", help="JSON で出力する")
    parser.add_argument("--only", action="append", default=None,
                        help="判定の接頭辞（例: db.admission, collector, wsl.user）。複数指定可")
    parser.add_argument("--ssh-timeout", type=int, default=60, help="ssh の制限時間（秒）")
    parser.add_argument("--win-host", type=host_arg, default=HOST_WIN,
                        help="Windows 機の接続先（~/.ssh/config の別名。既定: %s）" % HOST_WIN)
    parser.add_argument("--wsl-host", type=host_arg, default=HOST_WSL,
                        help="WSL の接続先（~/.ssh/config の別名。既定: %s）" % HOST_WSL)
    args = parser.parse_args(argv)
    opts = Options(ssh_timeout=args.ssh_timeout, win_host=args.win_host, wsl_host=args.wsl_host)
    if backup_status is None and backup_mtime is newest_backup_mtime:
        backup_status = read_backup_status  # 実機の既定のときだけ状態ファイルを読む（試験は注入する）
    ctx = Context(runner or run_ssh, opts, now=now, http_get=http_get, backup_mtime=backup_mtime,
                  attach_runs=attach_runs, backup_status=backup_status,
                  sync_runs=sync_runs, disk_free=disk_free)
    checks = run_checks(ctx, args.only)
    generated = jst_now_iso(now())
    print(render_json(checks, generated) if args.json else render_text(checks, generated))
    return exit_code_for([c.level for c in checks])


if __name__ == "__main__":
    sys.exit(main())
