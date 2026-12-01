#!/usr/bin/env python3
"""SlackLogger の復旧手順の実行（標準ライブラリのみ）。既定は dry-run で、何も実行しない。

段階:
  Tier1（承認不要。安全・冪等な既存手順の再実行だけ）
    wsl-start   WSL が停止しているときだけ、Keepalive タスクを手動で起動する
    user-units  停止している unit を起動順（directory → membership → avatars → web → tunnel）に起動する。
                利用者を分けた後は system unit なので、Windows 経由の root で起動する
  Tier2（本番の状態を変える。--i-have-user-approval に利用者本人の回答の文言が必須）
    system-start    停止している system unit を起動順（bao → postgres → capacity → collector）に起動する（root）
    admission-dry   収集許可の更新（生成済みの SQL）を owner 接続で dry-run する（ROLLBACK で終わる）
    admission-apply 同じ SQL を COMMIT する（dry-run を先に行い、ログで確認できたときだけ）
    retry-blocked   collector の一時 drop-in で --retry-blocked を1回だけ付けて再起動し、後で元に戻す（root）
                    観測の blocked が store_uncertain だけなら実行しない（戻らない。取り直しは手作業）。補完の blocked
                    だけなら「必要: いいえ」と出し、--step で指定されたときだけ実行する
  Tier3（このプログラムは実行しない。案内だけ。--guide で表示）

安全の仕組み:
  - 既定は dry-run。--apply を付けたときだけ実行する。dry-run は読み取り（ssh で状態を見る）だけ。
  - Tier2 は承認の引用が空・定型語（承認済み等）・短すぎる場合は拒否する（終了コード 3）。
  - 各手順の前に事前条件を見て、満たさなければ実行せず理由を出す（終了コード 4）。
  - 各手順の後に状態を確認し、失敗したら中断する（終了コード 2）。
  - ログ（~/.local/state/slacklogger-ops/recover.log）は --apply のときだけ追記する。秘密・出力本文は書かない。

終了コード: 0=完了（dry-run を含む）、2=手順の失敗で中断、3=拒否（承認・引数）、4=事前条件を満たさず未実行。
使い方:
  python3 -B scripts/ops/slacklogger_recover.py                      # 既定の Tier1 の計画だけ表示
  python3 -B scripts/ops/slacklogger_recover.py --step user-units --apply
  python3 -B scripts/ops/slacklogger_recover.py --tier 2 --step admission-dry \\
      --admission-dir /home/slackdev/admission-renew-YYYY-MM-DD/out --i-have-user-approval "<利用者の回答>"
  python3 -B scripts/ops/slacklogger_recover.py --win-host pc07 --wsl-host slacklogger07-wsl   # 接続先を変える

接続先の既定は slacklogger-win（Windows）と slacklogger-wsl（WSL）。--win-host / --wsl-host で
~/.ssh/config の別名に変えられる。計画の2行目に、実際の接続先を表示する。
"""
from __future__ import annotations

import argparse
import datetime as _dt
import json
import os
import re
import sys
import time
from dataclasses import dataclass, field
from typing import Any, Callable, Optional

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import slacklogger_health as H  # noqa: E402
from slacklogger_ops_common import (  # noqa: E402
    COLLECTOR_UNIT,
    FAIL,
    HOST_WIN,
    HOST_WSL,
    OK,
    OWNER_URL_FILE,
    SYSTEM_UNITS,
    UNKNOWN,
    USER_UNITS,
    WARN,
    WSL_DISTRO,
    Runner,
    bash_command,
    effective_exec_start,
    host_arg,
    jst_now_iso,
    parse_collector_summary,
    redact,
    run_ssh,
    ssh_category,
    to_int,
    validate_approval,
    wsl_running_has,
)

TIER1_STEPS = ("wsl-start", "user-units")
TIER2_STEPS = ("system-start", "admission-dry", "admission-apply", "retry-blocked")
ALL_STEPS = TIER1_STEPS + TIER2_STEPS

DROPIN_DIR = "/etc/systemd/system/%s.service.d" % COLLECTOR_UNIT
DROPIN_PATH = DROPIN_DIR + "/90-retry-blocked-once.conf"

CMD_KEEPALIVE_START = 'schtasks /run /tn "%s"' % H.KEEPALIVE_TASK
CMD_WSL_LIST = H.CMD_WSL_LIST
ADMISSION_DIR_RE = re.compile(r"^/[A-Za-z0-9_./-]+$")
ADMISSION_DRY_WINDOW_S = 24 * 3600

GUIDE_TIER3 = [
    "Tier3（このプログラムは実行しない。利用者本人が判断し、手順書の該当節に従う）:",
    "- DB の変更（スキーマ、migration、行の削除・修正）: docs/ops/recovery-playbook.md の「Tier3」",
    "- 再デプロイ（web・avatars のバンドル切替、Worker の版の切替）: 各 runbook（worker-ui-deploy-runbook 等）",
    "- 設定の変更（settings*.json、容量監視の閾値、drop-in の恒久変更）",
    "- Windows のタスク設定（パスワードの登録は利用者本人が行う。Keepalive / Watchdog の変更）",
    "- .wslconfig、wsl --shutdown、linger の有効化（停止を伴う）",
    "- 容量の回復（ファイルの削除、vhdx の圧縮）。自動では行わない",
    "- Slack 側の操作（トークンの再発行、アプリ権限の変更）",
]


@dataclass
class Item:
    step: str
    tier: int
    needed: bool
    ready: bool
    reason: str
    actions: list[str] = field(default_factory=list)
    # 必要とは言えないが、--step で指定されたら実行できる（承認は Tier2 のとおり別に要る）
    optional: bool = False


@dataclass
class Env:
    runner: Runner
    http_get: Callable[[str], str]
    sleep: Callable[[float], None]
    clock: Callable[[], float]
    state_dir: str
    admission_dir: Optional[str] = None
    owner_url_file: str = OWNER_URL_FILE
    win_host: str = HOST_WIN
    wsl_host: str = HOST_WSL


def _fresh_ctx(env: Env) -> H.Context:
    return H.Context(env.runner, H.Options(win_host=env.win_host, wsl_host=env.wsl_host),
                     now=env.clock, http_get=env.http_get)


def _snapshot_ok(ctx: H.Context) -> bool:
    return ctx.wsl().get("category") == "ok"


def _kv(ctx: H.Context) -> dict[str, str]:
    return ctx.wsl().get("kv", {}) if _snapshot_ok(ctx) else {}


# ---------------------------------------------------------------------------
# 計画（事前条件）
# ---------------------------------------------------------------------------


def plan_wsl_start(ctx: H.Context) -> Item:
    win = ctx.win()
    needed = win.get("wsl_running") is False
    ready = needed and win.get("ssh") == "ok"
    reason = "WSL は起動中（不要）" if not needed else (
        "WSL 停止を検出。Keepalive を起動できる" if ready else "Windows 機に接続できないため実行不可")
    return Item("wsl-start", 1, needed, ready, reason, [
        "schtasks /run で Keepalive タスクを起動する（WSL の起動）",
        "wsl.exe --list --running で Ubuntu-24.04 の起動を最大180秒確認する",
    ])


def _inactive_user_units(kv: dict[str, str]) -> list[str]:
    return [u for u in USER_UNITS if kv.get("usr.%s.active" % u) != "active"]


def _unit_scope(kv: dict[str, str], unit: str) -> str:
    """利用者を分けた後は system unit（root で起動する）。"""
    return "system" if kv.get("usr.%s.scope" % unit) == "system" else "user"


def _start_command(kv: dict[str, str], unit: str) -> str:
    if _unit_scope(kv, unit) == "system":
        return "wsl -d %s -u root -- systemctl start %s" % (WSL_DISTRO, unit)
    return "systemctl --user start %s" % unit


def plan_user_units(ctx: H.Context) -> Item:
    actions = ["systemctl start（起動順）: 停止中の unit だけ"]
    if not _snapshot_ok(ctx):
        return Item("user-units", 1, False, False, "WSL に接続できないため判定できない", actions)
    kv = _kv(ctx)
    inactive = _inactive_user_units(kv)
    if not inactive:
        return Item("user-units", 1, False, True, "5 本は active（不要）", actions)
    missing = [u for u in inactive if kv.get("usr.%s.unitfile" % u) != "yes"]
    if kv.get("sys.%s.active" % SYSTEM_UNITS[1]) != "active":
        return Item("user-units", 1, True, False,
                    "DB（postgres）が停止中。先に system-start（Tier2）が必要", actions)
    if missing:
        return Item("user-units", 1, True, False,
                    "定義ファイルが無い unit がある（%s）。手順書の定義での再作成は、利用者の判断（Tier2）" %
                    ", ".join(m.replace("slacklogger-", "") for m in missing), actions)
    return Item("user-units", 1, True, True,
                "停止中: %s" % ", ".join(u.replace("slacklogger-", "") for u in inactive),
                [_start_command(kv, u) for u in inactive])


def plan_system_start(ctx: H.Context) -> Item:
    actions = ["ssh %s 'wsl -d %s -u root -- systemctl start <unit>'（順: bao → postgres → capacity → collector）"
               % (ctx.opts.win_host, WSL_DISTRO)]
    if not _snapshot_ok(ctx):
        return Item("system-start", 2, False, False, "WSL に接続できないため判定できない", actions)
    kv = _kv(ctx)
    stopped = [u for u in SYSTEM_UNITS if kv.get("sys.%s.active" % u) != "active"]
    if not stopped:
        return Item("system-start", 2, False, True, "system unit 4 本は active（不要）", actions)
    cap_level, cap_msg, _ = H.capacity_result(ctx)
    if cap_level == FAIL:
        return Item("system-start", 2, True, False, "容量監視が下限・停止の状態のため起動しない: " + cap_msg, actions)
    return Item("system-start", 2, True, True,
                "停止中: %s（%s）" % (", ".join(u.replace("slacklogger-k22-", "") for u in stopped), cap_msg),
                actions)


def _admission_state(ctx: H.Context) -> tuple[str, str]:
    level, msg, _ = H._admission(ctx)
    return level, msg


def plan_admission(ctx: H.Context, step: str, env: Env) -> Item:
    level, msg = _admission_state(ctx)
    needed = level in (WARN, FAIL)
    if step == "admission-dry":
        actions = ["owner 接続で renewal-dry.sql を実行（末尾が ROLLBACK であることを確認してから）"]
    else:
        actions = ["owner 接続で renewal-apply.sql を実行（COMMIT）",
                   "直前の admission-dry が成功していることを運用ログで確認する"]
    if level == UNKNOWN:
        return Item(step, 2, False, False, "収集許可を読めないため判定できない: " + msg, actions)
    if not env.admission_dir:
        return Item(step, 2, needed, False, "--admission-dir が無い（生成済みの out ディレクトリを指定する）", actions)
    if not ADMISSION_DIR_RE.match(env.admission_dir) or ".." in env.admission_dir:
        return Item(step, 2, needed, False, "--admission-dir の形式が不正（WSL の絶対パスのみ）", actions)
    if not needed:
        return Item(step, 2, False, True, "収集許可は十分（不要）: " + msg, actions)
    if step == "admission-apply" and not has_recent_dry_ok(env):
        return Item(step, 2, needed, False, "直近24時間に admission-dry の成功記録が無い（先に dry-run する）", actions)
    return Item(step, 2, needed, True, msg, actions)


def plan_retry_blocked(ctx: H.Context) -> Item:
    actions = [
        "collector の有効な ExecStart を読み、--retry-blocked を付けた一時 drop-in を置く（root）",
        "daemon-reload 後、collector を再起動し、最初のラウンドの要約行を最大15分待つ",
        "一時 drop-in を削除し、daemon-reload 後にもう一度再起動して元の定義に戻す（root）",
    ]
    if not _snapshot_ok(ctx):
        return Item("retry-blocked", 2, False, False, "WSL に接続できないため判定できない", actions)
    kv = _kv(ctx)
    lanes = H._rows(ctx.wsl(), "lanes")
    if not lanes or len(lanes) < 2:
        return Item("retry-blocked", 2, False, False, "レーンの状態を読めない", actions)
    obs, bf = to_int(lanes[0]) or 0, to_int(lanes[1]) or 0
    if obs + bf == 0:
        return Item("retry-blocked", 2, False, True, "blocked のレーンは 0 件（不要）", actions)
    # 観測の blocked は理由で分ける。store_uncertain は --retry-blocked では戻らない（同じ受領記録で再評価して
    # 同じ理由に戻る）。取り直しは手作業（docs/ops/recovery-playbook.md §4.7。このスクリプトに段は無い）。
    parsed = H.observation_reasons(ctx.wsl())
    reasons = parsed[0] if parsed is not None else None
    stuck = reasons.get("store_uncertain", 0) if reasons else 0
    obs_open = obs > 0 and (reasons is None or sum(n for r, n in reasons.items() if r != "store_uncertain") > 0)
    stuck_note = "観測の store_uncertain %d 件は --retry-blocked では戻らない（取り直しは docs/ops/recovery-playbook.md §4.7）" % stuck
    if obs > 0 and not obs_open and bf == 0:
        return Item("retry-blocked", 2, False, True,
                    "観測の blocked %d 件はすべて store_uncertain。--retry-blocked では戻らない（同じ受領記録で再評価して"
                    "同じ理由に戻る）。取り直しは docs/ops/recovery-playbook.md §4.7（承認が要る手作業）" % obs, actions)
    level, msg = _admission_state(ctx)
    if level == FAIL:
        return Item("retry-blocked", 2, True, False,
                    "収集許可が期限切れのため、先に admission-dry / admission-apply で更新する（%s）" % msg, actions)
    if kv.get("sys.%s.active" % COLLECTOR_UNIT) != "active":
        return Item("retry-blocked", 2, obs_open, False, "collector が active でない（先に system-start）", actions)
    if obs_open:
        note = "。観測の理由を読めない（効果は理由による）" if reasons is None else (
            "。" + stuck_note if stuck else "")
        return Item("retry-blocked", 2, True, True,
                    "blocked %d 件（観測 %d、補完 %d。収集許可は %s）%s" % (obs + bf, obs, bf, level, note), actions)
    # 補完の blocked だけ（観測は store_uncertain のみ、または無し）。勧めない。10-30 の試行では効かなかった。
    note = "。" + stuck_note if stuck else ""
    return Item("retry-blocked", 2, False, True,
                "補完の blocked %d 件。10-30 の試行では約 1 分で再び blocked に戻った。実行の前に、効果の見込みを"
                "利用者と確かめる（docs/ops/recovery-playbook.md §3.8、§4.6）。指定すれば実行する%s" % (bf, note),
                actions, optional=True)


def build_items(env: Env, steps: list[str]) -> list[Item]:
    items: list[Item] = []
    for step in steps:
        ctx = _fresh_ctx(env)
        if step == "wsl-start":
            items.append(plan_wsl_start(ctx))
        elif step == "user-units":
            items.append(plan_user_units(ctx))
        elif step == "system-start":
            items.append(plan_system_start(ctx))
        elif step in ("admission-dry", "admission-apply"):
            items.append(plan_admission(ctx, step, env))
        elif step == "retry-blocked":
            items.append(plan_retry_blocked(ctx))
    return items


# ---------------------------------------------------------------------------
# 実行（各手順は事後に状態を確認する）
# ---------------------------------------------------------------------------


def _wsl_root(command: str) -> str:
    return "wsl -d %s -u root -- %s" % (WSL_DISTRO, command)


def _user_systemctl(args: str) -> str:
    return 'export XDG_RUNTIME_DIR=/run/user/$(id -u); systemctl --user %s' % args


def _wait(env: Env, timeout_s: float, interval_s: float, probe: Callable[[], bool]) -> bool:
    deadline = env.clock() + timeout_s
    while True:
        if probe():
            return True
        if env.clock() >= deadline:
            return False
        env.sleep(interval_s)


def exec_wsl_start(env: Env) -> tuple[bool, str]:
    p = env.runner(env.win_host, CMD_KEEPALIVE_START, timeout=60)
    if p.rc != 0:
        return False, "Keepalive の起動に失敗（区分: %s）" % ssh_category(p)

    def running() -> bool:
        q = env.runner(env.win_host, CMD_WSL_LIST, timeout=60)
        return ssh_category(q) == "ok" and wsl_running_has(q.stdout, WSL_DISTRO)

    if _wait(env, 180, 10, running):
        return True, "WSL（%s）の起動を確認" % WSL_DISTRO
    return False, "180 秒以内に WSL が起動しなかった"


def exec_user_units(env: Env) -> tuple[bool, str]:
    ctx = _fresh_ctx(env)
    kv = _kv(ctx)
    for unit in _inactive_user_units(kv):
        short = unit.replace("slacklogger-", "")
        system = _unit_scope(kv, unit) == "system"
        if system:
            env.runner(env.win_host, _wsl_root("systemctl reset-failed %s" % unit), timeout=60)
            p = env.runner(env.win_host, _wsl_root("systemctl start %s" % unit), timeout=180)
        else:
            env.runner(env.wsl_host, _user_systemctl("reset-failed %s" % unit), timeout=60)
            p = env.runner(env.wsl_host, _user_systemctl("start %s" % unit), timeout=180)
        if p.rc != 0:
            return False, "%s の起動に失敗（区分: %s）" % (short, ssh_category(p))

        def active(u: str = unit, is_system: bool = system) -> bool:
            command = "systemctl is-active %s" % u if is_system else _user_systemctl("is-active %s" % u)
            return env.runner(env.wsl_host, command, timeout=60).stdout.strip() == b"active"

        if not _wait(env, 60, 5, active):
            return False, "%s が60秒以内に active にならなかった" % short
    still = _inactive_user_units(_kv(_fresh_ctx(env)))
    if still:
        return False, "起動後も停止中: %s" % ", ".join(u.replace("slacklogger-", "") for u in still)
    return True, "5 本の active を確認"


def exec_system_start(env: Env) -> tuple[bool, str]:
    for unit in SYSTEM_UNITS:
        if env.runner(env.wsl_host, "systemctl is-active %s" % unit, timeout=60).stdout.strip() == b"active":
            continue
        p = env.runner(env.win_host, _wsl_root("systemctl start %s" % unit), timeout=300)
        if p.rc != 0:
            return False, "%s の起動に失敗（区分: %s）" % (unit, ssh_category(p))

        def active(u: str = unit) -> bool:
            return env.runner(env.wsl_host, "systemctl is-active %s" % u, timeout=60).stdout.strip() == b"active"

        if not _wait(env, 120, 5, active):
            return False, "%s が120秒以内に active にならなかった" % unit
    return True, "system unit 4 本の active を確認"


_RECEIPT_TEMPLATE = r"""
cd "__DIR__" || exit 3
python3 - <<'PY'
import json
try:
    d = json.load(open('renewal-receipt.safe.json'))
    v = d.get('validation') or {}
    c = d.get('counts') or {}
    rows = c.get('renewal_rows')
    ok = bool(v) and all(val == 'passed' for k, val in v.items() if k not in ('database_precheck', 'sql_execution'))
    ok = ok and isinstance(rows, int) and rows >= 1 and rows == c.get('targets')
    print('receipt=%s' % ('ok' if ok else 'ng'))
except Exception:
    print('receipt=unreadable')
PY
echo "dry_rollback=$(grep -v '^[[:space:]]*$' renewal-dry.sql | tail -n 1 | grep -c '^ROLLBACK;$')"
echo "apply_commit=$(grep -v '^[[:space:]]*$' renewal-apply.sql | tail -n 1 | grep -c '^COMMIT;$')"
"""


def _receipt_script(admission_dir: str) -> str:
    # 引数は検証済み（ADMISSION_DIR_RE）のパスだけ。書式化には % を使わない。
    return _RECEIPT_TEMPLATE.replace("__DIR__", admission_dir)


def exec_admission(env: Env, stage: str) -> tuple[bool, str]:
    assert env.admission_dir
    p = env.runner(env.wsl_host, bash_command(_receipt_script(env.admission_dir)), timeout=60)
    if ssh_category(p) != "ok":
        return False, "receipt を読めない（区分: %s）" % ssh_category(p)
    kv = H.parse_kv_lines(p.stdout.decode("utf-8", "replace"))
    if kv.get("receipt") != "ok":
        return False, "receipt の検査が不合格（生成の検証が全て passed か、行数の一致を確認）"
    if stage == "dry" and kv.get("dry_rollback") != "1":
        return False, "renewal-dry.sql の末尾が ROLLBACK ではない"
    if stage == "apply" and (kv.get("apply_commit") != "1" or kv.get("dry_rollback") != "1"):
        return False, "renewal-apply.sql の末尾が COMMIT ではない"
    target = "renewal-dry.sql" if stage == "dry" else "renewal-apply.sql"
    cmd = 'cd "%s" && psql "$(cat %s)" -X -q -v ON_ERROR_STOP=1 -f %s >/dev/null 2>&1; echo "rc=$?"' % (
        env.admission_dir, env.owner_url_file, target)
    q = env.runner(env.wsl_host, cmd, timeout=900)
    rc = H.parse_kv_lines(q.stdout.decode("utf-8", "replace")).get("rc")
    if ssh_category(q) != "ok" or rc != "0":
        return False, "%s の実行が失敗（rc=%s）。出力は表示しない" % (target, rc)
    if stage == "dry":
        return True, "renewal-dry.sql を ROLLBACK で実行（DB は変更されていない）"
    after = _fresh_ctx(env)
    level, msg, _ = H._admission(after)
    if level != OK:
        return False, "適用後の確認が想定外: %s" % msg
    return True, "適用後の収集許可を確認: %s" % msg


def has_recent_dry_ok(env: Env) -> bool:
    path = os.path.join(env.state_dir, "recover.log")
    if not os.path.exists(path):
        return False
    now = env.clock()
    with open(path, encoding="utf-8") as f:
        for line in f:
            try:
                rec = json.loads(line)
            except ValueError:
                continue
            if rec.get("step") != "admission-dry" or rec.get("event") != "ok":
                continue
            if rec.get("admission_dir") != env.admission_dir:
                continue
            try:
                stamp = _dt.datetime.fromisoformat(rec["ts"]).timestamp()
            except (KeyError, ValueError):
                continue
            if 0 <= now - stamp <= ADMISSION_DRY_WINDOW_S:
                return True
    return False


def _dropin_cleanup(env: Env) -> None:
    env.runner(env.win_host, _wsl_root("rm -f %s" % DROPIN_PATH), timeout=60)
    env.runner(env.win_host, _wsl_root("systemctl daemon-reload"), timeout=60)


def _collector_summary(env: Env) -> Optional[dict[str, Any]]:
    cmd = ("journalctl -u %s -n 300 -o short-unix --no-pager 2>/dev/null | "
           "grep 'slack-collect-public: round=' | tail -n 1") % COLLECTOR_UNIT
    p = env.runner(env.wsl_host, cmd, timeout=60)
    if ssh_category(p) != "ok":
        return None
    line = p.stdout.decode("utf-8", "replace").strip()
    if not line:
        return None
    epoch = to_int(line.split(" ", 1)[0].split(".", 1)[0])
    summary = parse_collector_summary(line)
    if summary is None:
        return None
    summary["_epoch"] = epoch
    return summary


def exec_retry_blocked(env: Env) -> tuple[bool, str]:
    probe = env.runner(env.wsl_host, "test -e %s && echo present || echo none" % DROPIN_PATH, timeout=60)
    if probe.stdout.strip() == b"present":
        return False, "一時 drop-in が既に残っている（手動で確認する。自動では削除しない）"
    cat = env.runner(env.wsl_host, "systemctl cat %s" % COLLECTOR_UNIT, timeout=60)
    if ssh_category(cat) != "ok":
        return False, "unit 定義を読めない（区分: %s）" % ssh_category(cat)
    exec_start = effective_exec_start(cat.stdout.decode("utf-8", "replace"))
    if not exec_start or "--retry-blocked" in exec_start:
        return False, "有効な ExecStart が読めない、または既に --retry-blocked を含む"
    before = _collector_summary(env)
    before_blocked = before.get("blocked_lanes_total") if before else None
    content = "[Service]\nExecStart=\nExecStart=%s --retry-blocked\n" % exec_start

    def restored_restart(since: float, wait_round: bool = True) -> bool:
        # 一時 drop-in を外し、元の定義で再起動する。wait_round なら、再起動後のラウンドが届くまで待つ。
        _dropin_cleanup(env)
        if env.runner(env.win_host, _wsl_root("systemctl restart %s" % COLLECTOR_UNIT), timeout=300).rc != 0:
            return False
        return _wait(env, 600, 30, lambda: _round_since(env, since)) if wait_round else True

    p = env.runner(env.win_host, _wsl_root("install -o root -g root -m 644 /dev/stdin %s" % DROPIN_PATH),
                   stdin=content.encode("utf-8"), timeout=60)
    if p.rc != 0:
        _dropin_cleanup(env)
        return False, "一時 drop-in の配置に失敗（区分: %s）。collector は再起動していない" % ssh_category(p)
    env.runner(env.win_host, _wsl_root("systemctl daemon-reload"), timeout=60)
    restart_at = env.clock()
    p = env.runner(env.win_host, _wsl_root("systemctl restart %s" % COLLECTOR_UNIT), timeout=300)
    if p.rc != 0:
        restored_restart(restart_at, wait_round=False)
        return False, "collector の再起動に失敗（区分: %s）。元の定義で再起動を試行" % ssh_category(p)
    if not _wait(env, 900, 30, lambda: _round_since(env, restart_at)):
        restored_restart(restart_at)
        return False, "15 分以内に再起動後のラウンドを確認できなかった。元の定義で再起動を試行"
    after = _collector_summary(env) or {}
    if not restored_restart(env.clock()):
        return False, "元の定義での再起動後のラウンドを確認できなかった。手動で確認（drop-in は削除済み）"
    return True, "blocked_lanes_total: 再試行前 %s → 再試行後 %s（元の定義に戻して再起動済み）" % (
        before_blocked, after.get("blocked_lanes_total"))


def _round_since(env: Env, since: float) -> bool:
    s = _collector_summary(env)
    return bool(s and s.get("_epoch") and s["_epoch"] >= since)


EXECUTORS: dict[str, Callable[..., tuple[bool, str]]] = {
    "wsl-start": lambda env: exec_wsl_start(env),
    "user-units": lambda env: exec_user_units(env),
    "system-start": lambda env: exec_system_start(env),
    "admission-dry": lambda env: exec_admission(env, "dry"),
    "admission-apply": lambda env: exec_admission(env, "apply"),
    "retry-blocked": lambda env: exec_retry_blocked(env),
}


# ---------------------------------------------------------------------------
# 運用ログ・表示・入口
# ---------------------------------------------------------------------------


def log_event(env: Env, event: str, item_step: str, tier: int, detail: str,
              approval: Optional[str] = None) -> None:
    os.makedirs(env.state_dir, mode=0o700, exist_ok=True)
    rec: dict[str, Any] = {"ts": jst_now_iso(env.clock()), "tier": tier, "step": item_step,
                           "event": event, "detail": redact(detail)[:300],
                           "win_host": env.win_host, "wsl_host": env.wsl_host}
    if env.admission_dir and item_step.startswith("admission"):
        rec["admission_dir"] = env.admission_dir
    if approval is not None:
        rec["approval"] = redact(approval)[:300]
    path = os.path.join(env.state_dir, "recover.log")
    with open(path, "a", encoding="utf-8") as f:
        f.write(json.dumps(rec, ensure_ascii=False) + "\n")
    os.chmod(path, 0o600)


def render_plan(items: list[Item], apply: bool, win_host: str = HOST_WIN, wsl_host: str = HOST_WSL) -> str:
    lines = ["SlackLogger 復旧の計画（%s）" % ("実行" if apply else "dry-run。何も実行しない"),
             "接続先: Windows=%s、WSL=%s" % (win_host, wsl_host)]
    for item in items:
        yes = lambda b: "はい" if b else "いいえ"  # noqa: E731
        lines.append("[Tier%d] %-15s 必要: %s  実行可能: %s  理由: %s" % (
            item.tier, item.step, yes(item.needed), yes(item.ready), redact(item.reason)))
        for action in item.actions:
            lines.append("          - %s" % redact(action))
    return "\n".join(lines)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="SlackLogger の復旧（既定は dry-run）")
    parser.add_argument("--apply", action="store_true", help="実行する（無ければ計画の表示だけ）")
    parser.add_argument("--step", action="append", default=None,
                        help="実行する手順。複数指定可。無指定は Tier1 の必要な手順")
    parser.add_argument("--tier", type=int, choices=(1, 2), default=None,
                        help="指定した段階の手順だけを許す（不一致は拒否）。Tier2 は --step と承認の引用を付ける")
    parser.add_argument("--i-have-user-approval", dest="approval", default=None,
                        help="Tier2 に必須。利用者本人の回答の文言をそのまま渡す")
    parser.add_argument("--admission-dir", default=None,
                        help="admission-dry / admission-apply の out ディレクトリ（WSL の絶対パス）")
    parser.add_argument("--owner-url-file", default=OWNER_URL_FILE,
                        help="owner 接続の URL ファイル（WSL 上。内容は表示しない）")
    parser.add_argument("--win-host", type=host_arg, default=HOST_WIN,
                        help="Windows 機の接続先（~/.ssh/config の別名。既定: %s）" % HOST_WIN)
    parser.add_argument("--wsl-host", type=host_arg, default=HOST_WSL,
                        help="WSL の接続先（~/.ssh/config の別名。既定: %s）" % HOST_WSL)
    parser.add_argument("--guide", action="store_true", help="Tier3（実行しない手順）の案内を表示する")
    return parser


def main(argv: Optional[list[str]] = None, runner: Optional[Runner] = None,
         sleep: Callable[[float], None] = time.sleep, clock: Callable[[], float] = time.time,
         http_get: Callable[[str], str] = H.curl_code, state_dir: Optional[str] = None) -> int:
    args = build_parser().parse_args(argv)
    if args.guide:
        print("\n".join(GUIDE_TIER3))
        return 0
    steps = list(args.step or [])
    for step in steps:
        if step not in ALL_STEPS:
            print("拒否: 不明な手順 %s（%s のいずれか）" % (step, ", ".join(ALL_STEPS)))
            return 3
    if not steps:
        steps = list(TIER1_STEPS)
    if args.tier is not None:
        mismatched = [s for s in steps if (2 if s in TIER2_STEPS else 1) != args.tier]
        if mismatched:
            print("拒否: --tier %d と手順 %s が一致しない（Tier2 の手順は --tier 2 と --step で指定する）" % (
                args.tier, ", ".join(mismatched)))
            return 3
    if any(s in TIER2_STEPS for s in steps):
        ok, msg = validate_approval(args.approval)
        if not ok:
            print("拒否: " + msg)
            return 3
    env = Env(
        runner=runner or run_ssh,
        http_get=http_get,
        sleep=sleep,
        clock=clock,
        state_dir=state_dir or os.environ.get("SLACKLOGGER_OPS_STATE") or
        os.path.expanduser("~/.local/state/slacklogger-ops"),
        admission_dir=args.admission_dir,
        owner_url_file=args.owner_url_file,
        win_host=args.win_host,
        wsl_host=args.wsl_host,
    )
    items = build_items(env, steps)
    print(render_plan(items, args.apply, env.win_host, env.wsl_host))
    if not args.apply:
        print("dry-run のため、何も実行していません。実行するには --apply を付けます。")
        return 0

    code = 0
    for item in items:
        if not item.needed and not item.optional:
            continue
        if not item.ready:
            print("未実行（事前条件を満たさない）: %s: %s" % (item.step, redact(item.reason)))
            log_event(env, "skipped", item.step, item.tier, item.reason, args.approval)
            code = 4
            break
        log_event(env, "start", item.step, item.tier, "実行開始", args.approval if item.tier == 2 else None)
        ok, detail = EXECUTORS[item.step](env)
        if not ok:
            log_event(env, "failed", item.step, item.tier, detail, args.approval if item.tier == 2 else None)
            print("中断: %s: %s" % (item.step, redact(detail)))
            return 2
        log_event(env, "ok", item.step, item.tier, detail, args.approval if item.tier == 2 else None)
        print("完了: %s: %s" % (item.step, redact(detail)))
    return code


if __name__ == "__main__":
    sys.exit(main())
