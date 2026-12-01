"""診断・復旧の単体テスト用の偽の環境（外部接続なし、合成データだけを使う）。

FakeEnv は ssh の代わりに呼ばれる runner で、Windows・WSL の状態（起動・unit・容量・DB の件数）を
メモリ上で模擬する。呼び出しは calls に記録する。実在の ID・チャンネル名・接続文字列は含まない。
"""
from __future__ import annotations

import base64
import datetime as dt
import os
import re
import sys

ROOT = os.path.abspath(os.path.join(os.path.dirname(__file__), "..", ".."))
sys.path.insert(0, os.path.join(ROOT, "scripts", "ops"))

from slacklogger_ops_common import (  # noqa: E402
    COLLECTOR_UNIT,
    HOST_WIN,
    HOST_WSL,
    SYSTEM_UNITS,
    USER_UNITS,
    Proc,
    WSL_DISTRO,
)

JST = dt.timezone(dt.timedelta(hours=9))
NOW = dt.datetime(2026, 10, 21, 22, 40, 0, tzinfo=JST).timestamp()
BASH_RE = re.compile(r"echo ([A-Za-z0-9+/=]+) \| base64 -d")
MUTATING_MARKERS = (
    "schtasks /run", "systemctl start", "systemctl --user start", "systemctl restart",
    "install -o", "daemon-reload", "reset-failed", "rm -f", "psql", "enable-linger",
)


def decode_bash(command: str):
    """bash_command() で包んだスクリプトを元に戻す。包まれていなければ None。"""
    match = BASH_RE.search(command)
    if not match:
        return None
    return base64.b64decode(match.group(1)).decode("utf-8")


def is_mutating(command: str) -> bool:
    return any(marker in command for marker in MUTATING_MARKERS)


class FakeEnv:
    """本番の現状（2026-10-21 22:40 JST 時点の読み取り結果）に近い合成の状態。"""

    def __init__(self, now: float = NOW, win_host: str = HOST_WIN, wsl_host: str = HOST_WSL):
        self.win_host = win_host
        self.wsl_host = wsl_host
        self.clock_value = now
        self.calls: list[tuple[str, str, bytes | None]] = []
        self.force: dict[str, Proc] = {}
        self.win_ssh_ok = True
        # Windows のタスクとループ。既定は Keepalive と Watchdog の両方がある構成（06PC 型）。
        self.keepalive_task = True
        self.watchdog_task = True
        self.keepalive_state = "Running"
        self.keepalive_loops = 1
        self.keepalive_children = 1
        self.keepalive_loop_age_s = 7200
        self.keepalive_log_present = True
        self.keepalive_last_exit: dict | None = None  # {"age_s": 秒, "code": "1", "elapsed_s": 秒}
        self.keepalive_restarts = 0
        self.wsl_running = True
        self.keepalive_starts_wsl = True
        self.active = {u: True for u in SYSTEM_UNITS}
        self.active.update({u: True for u in USER_UNITS})
        self.unit_file = {u: True for u in USER_UNITS}
        # 利用者を分けた後は "system"
        self.unit_scope = "user"
        self.os_users = {"switched": "no"}
        self.linger = "yes"
        self.c_free = 76_953_276_416
        self.stop = False
        # 容量の大きさと上限、添付の置き場。None の欄は出力しない。
        self.capacity = {
            "cap.pg_bytes": 1_219_551_232, "cap.aggregate_bytes": 1_409_703_936,
            "cap.limit_pg_mib": 8192, "cap.limit_aggregate_mib": 10240,
            "cap.script_mtime": int(now) - 7200, "cap.started": int(now) - 3600,
            "attstore.bytes": 14_000_000_000, "attstore.state": None,
        }
        self.admission = {"n": 140, "flags": 140, "remaining": 165.1, "expired": 0}
        self.lanes = {"obs_blocked": 93, "bf_blocked": 90, "failing": 1, "bf_complete": 0, "total": 140}
        self.membership = {"sync_n": 140, "sync_expired": 0, "sync_min": 47.3,
                           "active_n": 7304, "active_expired": 0, "active_min": 47.3}
        # 利用者登録（directory）: 周期 6 時間・有効 96 時間なので、正常時の残りは 90〜96 時間。
        self.directory = {"state_n": 1, "state_expired": 0, "state_min": 94.3,
                          "acc_n": 162, "acc_expired": 0, "acc_min": 94.3}
        self.dir_rc = "0"
        # DB の読み取り専用の接続。ro_rc は "0"・"missing"（接続の設定が無い）・"2"（接続できない）など。
        # ro_row は 自分のロールか|管理の属性か所属があるか|書き込みの権限の件数|default_transaction_read_only。
        self.ro_rc = "0"
        self.ro_row: str | None = "t|f|0|on"
        # 自動更新。(何秒前, パッケージの件数, エラー) の一覧。None は apt の履歴を読めない。
        self.updates: list[tuple[int, int, bool]] | None = [(2 * 86400, 2, False), (16 * 3600, 2, False)]
        self.reboot_required = False
        self.reboot_packages = 0
        self.updates_timer = "active"
        # WSL の時計が NixOS より進んでいる秒数（負なら遅れ）と、snapshot の実行にかかった（WSL の）秒数。
        self.clock_skew_s = 0
        self.snapshot_elapsed_s = 0
        # 観測の遅れ（collector_channel_state の scan_through から）。正常時の中央値は 24 時間前後。
        self.lag = {"n": 140, "median_h": 2.1, "max_days": 0.2, "over7d": 0, "over30d": 0, "days_to_90": 64.0}
        # 予定表: 取得途中の件数、古い cutoff のまま待つ件数（blocked でないもの）、観測 blocked の件数（None は lanes に合わせる）。
        self.sched = {"continuation": 5, "stale_cutoff": 0, "obs_blocked": None}
        # 観測 blocked の理由別: {理由: (件数, 最大の遅れ[日])}。None は lanes の obs_blocked 件が store_uncertain で 9.9 日遅れの状態。
        self.obs_reasons: dict[str, tuple[int, float]] | None = None
        self.obsblk_rc = "0"
        self.retirements = 0
        self.retired_not_ready = 0
        self.retire_rc = "0"
        # 添付の台帳。None は migration 0024 の前（表が無い）。verified_days は最も古い読み戻しからの日数。
        self.ledger: dict | None = {"published": 7000, "no_file_row": 40, "unresolved": 7300, "not_ready": 3,
                                    "quarantined": 149, "stored_only": 60, "unverified": 0, "verified_days": 3.0,
                                    "outdated": 0}
        self.ledger_rc = "0"
        self.ledgerp_rc = "0"
        # 自動登録 timer（10 分周期）と直近の実行。
        self.autoreg = {"timer": "active", "enabled": "enabled", "result": "no_candidates", "exit": 0,
                        "finished_age_s": 300}
        self.emoji = {"timer": "active", "enabled": "enabled", "result": "success", "index_age_s": 18 * 3600}
        # collector の turn の記録（直近 3 時間の要約行）。(何秒前, 区分) の一覧。区分は S（成功）、F（失敗）、
        # N（not_due）、P（pending）、K（blocked）。既定は通常運転: 成功が約 17 分おきで、失敗 1 件が混じる。
        self.turns: list[tuple[int, str]] | None = [
            (60, "S"), (1080, "S"), (1500, "F"), (2100, "S"), (3120, "N"), (3600, "S"), (4600, "S"), (5700, "S"),
            (6700, "S"), (7800, "S"), (8800, "S"), (9900, "S"),
        ]  # None は journal を読めない状態（終端の行が出ない）
        self.collector_started_age_s: int | None = 3 * 86400
        self.collector_epoch = int(now) - 60
        self.collector_round = 661
        self.dropin_exists = False
        self.dropin_content: list[str] = []
        self.restart_count = 0
        self.psql_rc = 0
        self.receipt_ok = True
        self.web_local = "200"
        self.tunnel_ready = "200"

    # --- 時刻 ---
    def clock(self) -> float:
        self.clock_value += 1.0
        return self.clock_value

    def now(self) -> float:
        return self.clock_value

    def sleep(self, seconds: float) -> None:  # テストでは待たない
        self.clock_value += seconds

    # --- 応答の組み立て ---
    def _lanes_total(self) -> int:
        return self.lanes["obs_blocked"] + self.lanes["bf_blocked"]

    def summary_text(self) -> str:
        return (
            "round=%d targets=140 enabled_targets=140 turns=1 observed=1 backfills=0 not_due=0 pending=0 "
            "blocked=0 cursor_recovery_held=0 failed=0 clock_paused=false blocked_lanes_total=%d "
            "failed_lanes_total=%d pending_lanes_total=108 cursor_recovery_held_lanes_total=0 "
            "all_backfills_complete=false"
        ) % (self.collector_round, self._lanes_total(), self.lanes["failing"])

    def snapshot(self) -> str:
        lines = ["now_epoch=%d" % int(self.now() + self.clock_skew_s), "linger=%s" % self.linger]
        for unit in SYSTEM_UNITS:
            lines.append("sys.%s.active=%s" % (unit, "active" if self.active.get(unit) else "inactive"))
            lines.append("sys.%s.nrestarts=0" % unit)
        lines += ["osu.%s=%s" % item for item in self.os_users.items()]
        for unit in USER_UNITS:
            lines.append("usr.%s.scope=%s" % (unit, self.unit_scope))
            lines.append("usr.%s.unitfile=%s" % (unit, "yes" if self.unit_file.get(unit) else "no"))
            lines.append("usr.%s.active=%s" % (unit, "active" if self.active.get(unit) else "inactive"))
            lines.append("usr.%s.enabled=enabled" % unit)
            lines.append("usr.%s.nrestarts=0" % unit)
            lines.append("usr.%s.source=persistent" % unit)
        lines += [
            "cap.c_free_bytes=%d" % self.c_free,
            "cap.stop=%s" % ("present" if self.stop else "none"),
            "cap.observed_unix=%.1f" % (self.now() - 1),
            *["%s=%s" % item for item in self.capacity.items() if item[1] is not None],
            "collector.epoch=%d" % self.collector_epoch,
            "collector.summary=%s" % self.summary_text(),
            "collector.started=%s" % ("" if self.collector_started_age_s is None
                                      else int(self.now()) - self.collector_started_age_s),
            *self.turn_lines(),
            "web.local=%s" % self.web_local,
            "tunnel.ready=%s" % self.tunnel_ready,
            "resource.mtime=%d" % (int(self.now()) - 30),
            "resource.ts=2026-10-21T22:39:30+09:00",
        ]
        a, lanes, m = self.admission, self.lanes, self.membership
        lines += [
            "db.adm.rc=0",
            "db.adm|%d|%d|%s|%d" % (a["n"], a["flags"], a["remaining"], a["expired"]),
            "db.lanes.rc=0",
            "db.lanes|%d|%d|%d|%d|%d" % (lanes["obs_blocked"], lanes["bf_blocked"], lanes["failing"],
                                       lanes["bf_complete"], lanes["total"]),
            "db.msync.rc=0",
            "db.msync|%d|%d|%s" % (m["sync_n"], m["sync_expired"], m["sync_min"]),
            "db.mact.rc=0",
            "db.mact|%d|%d|%s" % (m["active_n"], m["active_expired"], m["active_min"]),
            "db.dir.rc=%s" % self.dir_rc,
        ]
        d = self.directory
        if self.dir_rc == "0":
            lines.append("db.dir|%d|%d|%s|%d|%d|%s" % (d["state_n"], d["state_expired"], d["state_min"],
                                                       d["acc_n"], d["acc_expired"], d["acc_min"]))
        lag, sched, ar = self.lag, self.sched, self.autoreg
        lines += [
            "db.lag.rc=0",
            "db.lag|%d|%s|%s|%d|%d|%s" % (lag["n"], lag["median_h"], lag["max_days"], lag["over7d"],
                                         lag["over30d"], lag["days_to_90"]),
            "db.sched.rc=0",
            "db.sched|%d|%d|%d" % (sched["continuation"], sched["stale_cutoff"],
                                  lanes["obs_blocked"] if sched.get("obs_blocked") is None else sched["obs_blocked"]),
            "db.obsblk.rc=%s" % self.obsblk_rc,
            *self.obsblk_lines(),
            "db.retire.rc=%s" % self.retire_rc,
            *(["db.retire|%d|%d" % (self.retirements, self.retired_not_ready)]
              if self.retire_rc == "0" else []),
            *self.ledger_lines(),
            "autoreg.timer=%s" % ar["timer"],
            "autoreg.enabled=%s" % ar["enabled"],
        ]
        if ar["result"] is not None:
            lines.append("autoreg.result=%s" % ar["result"])
            lines.append("autoreg.exit=%s" % ar["exit"])
            if ar["finished_age_s"] is not None:
                lines.append("autoreg.finished_epoch=%d" % int(self.now() - ar["finished_age_s"]))
        em = self.emoji
        lines += ["emoji.timer=%s" % em["timer"], "emoji.enabled=%s" % em["enabled"], "emoji.result=%s" % em["result"],
                  "emoji.index_mtime=%s" % ("" if em["index_age_s"] is None else int(self.now() - em["index_age_s"]))]
        lines += self.update_lines()
        lines.append("now_epoch_end=%d" % int(self.now() + self.clock_skew_s + self.snapshot_elapsed_s))
        return "\n".join(self.apply_readonly(lines)) + "\n"

    def apply_readonly(self, lines: list[str]) -> list[str]:
        """DB の接続の確認の行を足す。確認が通らないときは、実機と同じく各問い合わせを rc=no_readonly にする。"""
        head = ["db.ro.rc=%s" % self.ro_rc]
        if self.ro_rc == "0" and self.ro_row is not None:
            head.append("db.ro|%s" % self.ro_row)
        if self.ro_rc == "0" and (self.ro_row or "").startswith("t|f|"):
            return head + lines
        tags = [line.split(".")[1] for line in lines if line.startswith("db.") and ".rc=" in line]
        return head + ["db.%s.rc=no_readonly" % tag for tag in tags] + [
            line for line in lines if not line.startswith("db.")]

    def update_lines(self) -> list[str]:
        lines = ["upd.timer=%s" % self.updates_timer,
                 "upd.reboot=%s" % ("yes" if self.reboot_required else "no")]
        if self.reboot_required:
            lines.append("upd.reboot_pkgs=%d" % self.reboot_packages)
        if self.updates is None:
            return lines + ["upd.history=unreadable"]
        for age_s, count, failed in sorted(self.updates, key=lambda item: -item[0]):
            lines.append("upd|%d|%d|%d" % (int(self.now()) - age_s, count, 1 if failed else 0))
        return lines + ["upd.history=ok"]

    def ledger_lines(self) -> list[str]:
        """snapshot の台帳の行。表が無ければ件数の問い合わせは実行されない。"""
        lines = ["db.ledgerp.rc=%s" % self.ledgerp_rc]
        if self.ledgerp_rc != "0":
            return lines
        lines.append("db.ledgerp|%d" % (0 if self.ledger is None else 1))
        if self.ledger is None:
            return lines
        lines.append("db.ledger.rc=%s" % self.ledger_rc)
        if self.ledger_rc == "0":
            keys = ("published", "no_file_row", "unresolved", "not_ready", "quarantined", "stored_only",
                    "unverified")
            days = self.ledger["verified_days"]
            lines.append("db.ledger|%s|%s|%d" % ("|".join(str(self.ledger[key]) for key in keys),
                                                 "" if days is None else days, self.ledger["outdated"]))
        return lines

    def obsblk_lines(self) -> list[str]:
        """観測 blocked の理由別の行（'db.obsblk|理由|件数|最大の遅れ[日]'）。"""
        reasons = self.obs_reasons
        if reasons is None:
            reasons = {"store_uncertain": (self.lanes["obs_blocked"], 9.9)} if self.lanes["obs_blocked"] else {}
        return ["db.obsblk|%s|%d|%s" % (reason, count, lag)
                for reason, (count, lag) in sorted(reasons.items(), key=lambda kv: -kv[1][0])]

    def turn_lines(self) -> list[str]:
        """snapshot の turn 行（'turn|epoch|turns|observed|backfills|not_due|pending|blocked|failed'）と終端。"""
        if self.turns is None:
            return []
        counts = {"S": (1, 0, 0, 0, 0), "F": (0, 0, 0, 0, 1), "N": (0, 0, 1, 0, 0), "P": (0, 0, 0, 1, 0),
                  "K": (0, 0, 0, 0, 0)}
        lines = []
        for age_s, code in sorted(self.turns, key=lambda item: -item[0]):
            observed, backfills, not_due, pending, failed = counts[code]
            blocked = 1 if code == "K" else 0
            lines.append("turn|%d|1|%d|%d|%d|%d|%d|%d" % (int(self.now()) - age_s, observed, backfills, not_due,
                                                         pending, blocked, failed))
        return lines + ["turn.end=1"]

    def keepalive_probe_output(self) -> str:
        """keepalive の確認（PowerShell）の出力に相当する合成データ。PID・利用者名・コマンドラインは含まない。"""
        lines = ["keepalive.state=%s" % self.keepalive_state,
                 "keepalive.loops=%d" % self.keepalive_loops,
                 "keepalive.wsl_children=%d" % self.keepalive_children]
        if self.keepalive_loops > 0:
            lines.append("keepalive.loop_age_s=%d" % self.keepalive_loop_age_s)
        lines.append("keepalive.log=%s" % ("True" if self.keepalive_log_present else "False"))
        if self.keepalive_last_exit:
            ex = self.keepalive_last_exit
            lines += ["keepalive.last_exit_age_s=%d" % ex["age_s"], "keepalive.last_exit_code=%s" % ex["code"],
                      "keepalive.last_exit_elapsed_s=%d" % ex["elapsed_s"]]
        lines.append("keepalive.restarts=%d" % self.keepalive_restarts)
        return "\n".join(lines) + "\n"

    def _receipt_output(self) -> bytes:
        if not self.receipt_ok:
            return b"receipt=ng\ndry_rollback=1\napply_commit=1\n"
        return b"receipt=ok\ndry_rollback=1\napply_commit=1\n"

    def _jst_time(self, seconds_ago: float) -> str:
        return dt.datetime.fromtimestamp(self.now() - seconds_ago, JST).strftime("%Y-%m-%d %H:%M:%S")

    # --- runner 本体 ---
    def __call__(self, host: str, command: str, stdin: bytes | None = None, timeout: int = 60) -> Proc:
        self.calls.append((host, command, stdin))
        for needle, proc in self.force.items():
            if needle in command:
                return proc
        if host == self.win_host:
            return self._windows(command, stdin)
        if host == self.wsl_host:
            return self._wsl(command)
        return Proc(255, b"", b"Could not resolve hostname")

    def _windows(self, command: str, stdin: bytes | None) -> Proc:
        if not self.win_ssh_ok:
            return Proc(255, b"", b"Connection timed out")
        if command.startswith("wsl.exe --list --running"):
            text = "Ubuntu-24.04\r\n" if self.wsl_running else "There are no running distributions.\r\n"
            return Proc(0, text.encode("utf-16-le"))
        if command.startswith("schtasks /run"):
            if self.keepalive_starts_wsl:
                self.wsl_running = True
                return Proc(0)
            return Proc(1)
        if command.startswith("schtasks /query"):
            if "SlackLogger-WSL-Keepalive" in command:
                return Proc(0 if self.keepalive_task else 1)
            if "SlackLogger-WSL-Watchdog" in command:
                return Proc(0 if self.watchdog_task else 1)
            return Proc(1)
        if command.startswith("powershell -NoProfile -NonInteractive -EncodedCommand "):
            script = base64.b64decode(command.rsplit(" ", 1)[1]).decode("utf-16-le")
            if "keepalive.state" in script:
                return Proc(0, self.keepalive_probe_output().encode("utf-8"))
            return Proc(1)
        if "Get-Content" in command:
            if not self.watchdog_task:
                return Proc(1)
            return Proc(0, ("%s Running\n" % self._jst_time(60)).encode("utf-8"))
        prefix = "wsl -d %s -u root -- " % WSL_DISTRO
        if command.startswith(prefix):
            return self._root(command[len(prefix):], stdin)
        return Proc(1)

    def _root(self, cmd: str, stdin: bytes | None) -> Proc:
        if cmd.startswith("systemctl reset-failed "):
            return Proc(0)
        if cmd.startswith("systemctl start "):
            self.active[cmd.split()[-1]] = True
            return Proc(0)
        if cmd.startswith("install -o root"):
            self.dropin_exists = True
            self.dropin_content = (stdin or b"").decode("utf-8").splitlines()
            return Proc(0)
        if cmd.startswith("rm -f"):
            self.dropin_exists = False
            return Proc(0)
        if cmd == "systemctl daemon-reload":
            return Proc(0)
        if cmd.startswith("systemctl restart "):
            unit = cmd.split()[-1]
            self.active[unit] = True
            if unit == COLLECTOR_UNIT:
                self.restart_count += 1
                self.collector_epoch = int(self.now()) + 1
                self.collector_round += 1
            return Proc(0)
        return Proc(1)

    def _wsl(self, command: str) -> Proc:
        # WSL へは Windows 機を経由するため、どちらかが届かなければ届かない。
        if not (self.wsl_running and self.win_ssh_ok):
            return Proc(255, b"", b"Connection timed out")
        decoded = decode_bash(command)
        if decoded is not None:
            if "renewal-receipt" in decoded:
                return Proc(0, self._receipt_output())
            text = self.snapshot()
            self.clock_value += self.snapshot_elapsed_s  # 実行に時間がかかった状態（NixOS の時計も進む）
            return Proc(0, text.encode("utf-8"))
        if "systemctl --user start " in command:
            self.active[command.split()[-1]] = True
            return Proc(0)
        if "systemctl --user is-active " in command or command.startswith("systemctl is-active "):
            unit = command.split()[-1]
            if self.active.get(unit):
                return Proc(0, b"active\n")
            return Proc(3, b"inactive\n")
        if "systemctl --user reset-failed" in command:
            return Proc(0)
        if command.startswith("test -e "):
            return Proc(0, b"present\n" if self.dropin_exists else b"none\n")
        if command.startswith("systemctl cat "):
            text = (
                "# /etc/systemd/system/%s.service\n"
                "ExecStart=/opt/x/slacklogger slack-collect-public --plan /p/plan.json --windows /p/w.json\n"
                "# /etc/systemd/system/%s.service.d/20-windows.conf\n"
                "ExecStart=\n"
                "ExecStart=/opt/x/slacklogger slack-collect-public --plan /p/plan.json --windows /p/w.json\n"
            ) % (COLLECTOR_UNIT, COLLECTOR_UNIT)
            return Proc(0, text.encode("utf-8"))
        if command.startswith("journalctl "):
            return Proc(0, ("%d.123456 host slacklogger[1]:  slack-collect-public: %s\n" % (
                self.collector_epoch, self.summary_text())).encode("utf-8"))
        if "psql" in command:
            if "renewal-apply.sql" in command and self.psql_rc == 0:
                # COMMIT された模擬。収集許可が延長された状態になる。
                self.admission.update({"remaining": 168.0, "expired": 0})
            return Proc(0, ("rc=%d\n" % self.psql_rc).encode("utf-8"))
        if command.startswith("journalctl"):
            return Proc(0)
        return Proc(0)
