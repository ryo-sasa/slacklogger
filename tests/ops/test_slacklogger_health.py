"""slacklogger_health.py の単体テスト（外部接続なし。合成データと偽の runner だけを使う）。

実行: python3 -B -m unittest discover -s tests/ops -p 'test_*.py' -v
"""
from __future__ import annotations

import contextlib
import datetime as dt
import io
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import fakes  # noqa: E402  （scripts/ops を sys.path に入れる）
import slacklogger_health as H  # noqa: E402
from slacklogger_ops_common import (  # noqa: E402
    C_FLOOR_BYTES,
    FAIL,
    OK,
    UNKNOWN,
    WARN,
    Proc,
    bash_command,
    exit_code_for,
    host_arg,
    parse_collector_summary,
    parse_db_rows,
    parse_kv_lines,
    parse_watchdog_tail,
    redact,
    ssh_category,
    wsl_running_has,
)


def attach_info(env: fakes.FakeEnv, ok_age_s=5 * 3600.0, fail_after_ok=0, timer="active"):
    """添付の日次取得の記録（read_attachment_runs の戻り値）の合成データ。ok_age_s=None は成功の記録なし。"""
    return {"last_ok": None if ok_age_s is None else env.now() - ok_age_s, "last_fail": None,
            "fail_after_ok": fail_after_ok, "ok_runs": 13, "failed_runs": fail_after_ok, "timer": timer}


_UNSET = object()


def sync_info(env: fakes.FakeEnv, ok_age_s=5 * 3600.0, failed=0, timer="active", installed=True, ran=None):
    """送り・写し・照合の 1 本分の記録（read_attachment_sync_runs の値）の合成データ。"""
    last_ok = None if ok_age_s is None else env.now() - ok_age_s
    return {"last_ok": last_ok, "last_fail": env.now() - 60 if failed else None, "fail_after_ok": 0,
            "ok_runs": 0 if ok_age_s is None else 9, "failed_runs": failed, "timer": timer,
            "installed": installed, "ran": last_ok is not None or bool(failed) if ran is None else ran}


def all_synced(env: fakes.FakeEnv, **changes):
    """3 本の記録。キーは unit 名。changes は unit 名の末尾（send・copy・verify）ごとの sync_info の引数。"""
    names = {"send": "slacklogger-attachments-send", "copy": "slacklogger-attachments-copy",
             "verify": "slacklogger-attachments-copy-verify"}
    return {unit: sync_info(env, **changes.get(short, {})) for short, unit in names.items()}


def run_health(env: fakes.FakeEnv, argv=None, http=None, backup_age_s=86400.0, attach=_UNSET, backup_status=None,
               sync=_UNSET, disk_gib=90.0):
    """診断を実行し、(終了コード, 出力) を返す。backup_age_s=None は暗号化ダンプが無い状態。
    attach は添付の日次取得の記録: 既定は 5 時間前に成功、None は journal を読めない、dict はそのまま使う。
    """
    if http is None:
        http = lambda url: "401" if url.endswith("/api/v1/me") else "200"  # noqa: E731
    if backup_age_s is None:
        backup_mtime = lambda: None  # noqa: E731
    else:
        backup_mtime = lambda: env.now() - backup_age_s  # noqa: E731
    info = attach_info(env) if attach is _UNSET else attach
    synced = all_synced(env) if sync is _UNSET else sync
    out = io.StringIO()
    with contextlib.redirect_stdout(out):
        code = H.main(argv or [], runner=env, http_get=http, now=env.now, backup_mtime=backup_mtime,
                      attach_runs=lambda: info, backup_status=(lambda: backup_status) if backup_status else None,
                      sync_runs=lambda: synced,
                      disk_free=lambda: None if disk_gib is None else int(disk_gib * 2**30))
    return code, out.getvalue()


class LevelTests(unittest.TestCase):
    def test_admission_stages(self):
        cases = [
            (165.1, 0, OK, "165.1"),
            (72.1, 0, OK, "72.1"),
            (72.0, 0, WARN, "72時間以内"),
            (30.0, 0, WARN, "72時間以内"),
            (24.0, 0, WARN, "24時間以内"),
            (23.9, 0, WARN, "24時間以内"),
            (6.0, 0, FAIL, "6時間以内"),
            (5.9, 0, FAIL, "6時間以内"),
            (0.0, 0, FAIL, "期限切れ"),
            (-1.0, 0, FAIL, "期限切れ"),
            (100.0, 1, FAIL, "期限切れ 1 件"),
        ]
        for remaining, expired, level, text in cases:
            with self.subTest(remaining=remaining, expired=expired):
                got, msg = H.admission_level(140, 140, remaining, expired)
                self.assertEqual(got, level)
                self.assertIn(text, msg)

    def test_admission_other_failures(self):
        self.assertEqual(H.admission_level(None, None, None, None)[0], UNKNOWN)
        self.assertEqual(H.admission_level(0, 0, None, 0)[0], FAIL)
        self.assertEqual(H.admission_level(140, 139, 100.0, 0)[0], FAIL)  # 公開条件が偽の行がある

    def test_membership_levels(self):
        self.assertEqual(H.membership_level(140, 0, 47.3, 7304, 0, 47.3)[0], OK)
        self.assertEqual(H.membership_level(140, 0, 11.9, 7304, 0, 11.9)[0], WARN)
        self.assertEqual(H.membership_level(140, 0, 0.0, 7304, 0, 0.0)[0], FAIL)
        self.assertEqual(H.membership_level(140, 1, 30.0, 7304, 0, 30.0)[0], FAIL)
        self.assertEqual(H.membership_level(None, 0, 30.0, 7304, 0, 30.0)[0], UNKNOWN)
        self.assertEqual(H.membership_level(0, 0, None, 0, 0, None)[0], FAIL)

    def test_lanes_levels(self):
        self.assertEqual(H.lanes_level(0, 0, 0, OK)[0], OK)
        self.assertEqual(H.lanes_level(93, 90, 1, OK)[0], WARN)  # 現況: 収集許可は有効、blocked 183 件
        self.assertEqual(H.lanes_level(93, 90, 1, FAIL)[0], FAIL)  # 許可の期限切れが原因
        self.assertEqual(H.lanes_level(0, 0, 2, OK)[0], WARN)
        self.assertEqual(H.lanes_level(None, 0, 0, OK)[0], UNKNOWN)

    def test_collector_levels(self):
        self.assertEqual(H.collector_level(True, 60)[0], OK)
        self.assertEqual(H.collector_level(True, 601)[0], OK)      # 旧閾値（WARN 600 秒）は通常運転の 34〜41% で誤報になった
        self.assertEqual(H.collector_level(True, 1801)[0], OK)     # 旧閾値（FAIL 1800 秒）。通常運転でも 1 回あった
        self.assertEqual(H.collector_level(True, 2034)[0], OK)     # 実測の最大の間隔
        self.assertEqual(H.collector_level(True, 2700)[0], OK)
        self.assertEqual(H.collector_level(True, 2701)[0], WARN)   # 45 分超
        self.assertEqual(H.collector_level(True, 10 ** 6)[0], WARN)  # 経過時間では FAIL にしない（turns が見る）
        self.assertEqual(H.collector_level(False, 5)[0], FAIL)     # unit が active でないときだけ FAIL
        self.assertEqual(H.collector_level(False, None)[0], FAIL)
        self.assertEqual(H.collector_level(True, None)[0], UNKNOWN)
        self.assertEqual(H.COLLECTOR_WARN_S, 2700.0)
        self.assertFalse(hasattr(H, "COLLECTOR_FAIL_S"))
        self.assertFalse(hasattr(H.Options(), "collector_fail_s"))

    def test_collector_round_check_through_the_runner(self):
        for age_s, level in ((60, OK), (1500, OK), (2100, OK), (2700, OK), (3000, WARN), (86400, WARN)):
            with self.subTest(age_s=age_s):
                env = fakes.FakeEnv()
                env.collector_epoch = int(env.now()) - age_s
                _, check = check_of(env, "collector.round")
                self.assertEqual(check["level"], level, check["message"])
        env = fakes.FakeEnv()
        env.collector_epoch = int(env.now()) - 86400
        env.active[H.COLLECTOR_UNIT] = False
        code, check = check_of(env, "collector.round")
        self.assertEqual((code, check["level"]), (2, FAIL))

    def test_capacity_levels(self):
        big = 76_953_276_416
        self.assertEqual(H.capacity_level(big, False, 1)[0], OK)
        self.assertEqual(H.capacity_level(C_FLOOR_BYTES - 1, False, 1)[0], FAIL)
        self.assertEqual(H.capacity_level(C_FLOOR_BYTES * 2 - 1, False, 1)[0], WARN)
        self.assertEqual(H.capacity_level(big, True, 1)[0], FAIL)  # stop_reason あり
        self.assertEqual(H.capacity_level(big, False, 3600)[0], WARN)  # 記録が古い
        self.assertEqual(H.capacity_level(None, False, 1)[0], UNKNOWN)

    def test_capacity_c_free_warns_below_50_gib(self):
        gib = 1 << 30
        self.assertEqual(H.capacity_level(50 * gib, False, 1)[0], OK)
        self.assertEqual(H.capacity_level(50 * gib - 1, False, 1)[0], WARN)

    def test_capacity_limits_effective_and_next(self):
        # 起動より前に置いた台本は効いている。
        self.assertEqual(H.capacity_limits((32768, 40960), 100, 200), ((32768, 40960), None))
        # 起動より後に置いた大きい上限は、次の起動から。判定は小さいほう。
        self.assertEqual(H.capacity_limits((32768, 40960), 300, 200), ((8192, 10240), (32768, 40960)))
        # 起動時刻が読めないときも、小さいほうで判定する。
        self.assertEqual(H.capacity_limits((32768, 40960), 100, None), ((8192, 10240), (32768, 40960)))
        # 起動より後に置いた小さい上限は、早めに判定に使う。
        self.assertEqual(H.capacity_limits((3072, 8192), 300, 200), ((3072, 8192), None))
        self.assertEqual(H.capacity_limits((None, 40960), 100, 200), (None, None))

    def test_capacity_size_warns_over_80_percent_of_the_judged_limit(self):
        mib = 1 << 20
        def run(pg_mib, agg_mib, **changes):
            env = fakes.FakeEnv()
            env.capacity.update({"cap.pg_bytes": int(pg_mib * mib), "cap.aggregate_bytes": int(agg_mib * mib)})
            env.capacity.update(changes)
            return check_of(env, "wsl.capacity")[1]
        self.assertEqual(run(1163, 1344)["level"], OK)
        self.assertEqual(run(6553, 8192)["level"], OK)  # ちょうど 80% 以下
        check = run(6554, 7000)
        self.assertEqual(check["level"], WARN)
        self.assertIn("上限の 80% を超えた：pgdata（", check["message"])
        check = run(1163, 8193)
        self.assertEqual(check["level"], WARN)
        self.assertIn("上限の 80% を超えた：合計（", check["message"])
        new = {"cap.limit_pg_mib": 32768, "cap.limit_aggregate_mib": 40960}
        self.assertEqual(run(6554, 8193, **new)["level"], OK)  # 起動の後は新しい上限で判定
        self.assertEqual(run(26215, 26300, **new)["level"], WARN)
        pending = run(6554, 7000, **new, **{"cap.script_mtime": int(fakes.NOW) - 60})
        self.assertEqual(pending["level"], WARN)
        self.assertEqual((pending["facts"]["pg_limit_mib"], pending["facts"]["next_pg_limit_mib"]), (8192, 32768))
        self.assertIn("次の起動から上限は pgdata 32768・合計 40960 MiB", pending["message"])

    def test_capacity_unreadable_limit_is_warn_and_stop_stays_fail(self):
        env = fakes.FakeEnv()
        env.capacity["cap.limit_pg_mib"] = None
        check = check_of(env, "wsl.capacity")[1]
        self.assertEqual(check["level"], WARN)
        self.assertIn("上限を読めない", check["message"])
        env = fakes.FakeEnv()
        env.stop = True
        env.capacity["cap.limit_pg_mib"] = None
        self.assertEqual(check_of(env, "wsl.capacity")[1]["level"], FAIL)

    def test_attachment_store(self):
        gib = 1 << 30
        self.assertEqual(H.attachment_store_level(100 * gib, None)[0], OK)
        self.assertEqual(H.attachment_store_level(100 * gib + 1, None)[0], WARN)
        self.assertEqual(H.attachment_store_level(None, "absent")[0], OK)
        self.assertEqual(H.attachment_store_level(None, "unreadable")[0], UNKNOWN)
        self.assertEqual(H.attachment_store_level(None, None)[0], UNKNOWN)
        env = fakes.FakeEnv()
        env.capacity["attstore.bytes"] = 101 * gib
        check = check_of(env, "wsl.attachment_store")[1]
        self.assertEqual((check["level"], check["facts"]["size_gib"]), (WARN, 101.0))

    def test_lag_levels(self):
        self.assertEqual(H.lag_level(172, 2.1, 0.3, 0, 0, 64.0)[0], OK)
        level, msg = H.lag_level(170, 25.6, 26.4, 4, 0, 63.6)
        self.assertEqual(level, WARN)
        self.assertIn("7 日超 4 件", msg)
        self.assertIn("90 日線まで 64 日", msg)
        self.assertEqual(H.lag_level(170, 25.6, 31.0, 1, 1, 59.0)[0], FAIL)  # 30 日超のレーン
        self.assertEqual(H.lag_level(170, 25.6, 2.0, 0, 0, 19.9)[0], FAIL)  # 90 日線まで 20 日未満
        self.assertEqual(H.lag_level(170, 25.6, 2.0, 0, 0, 29.0)[0], WARN)  # 90 日線まで 30 日未満
        self.assertEqual(H.lag_level(170, 49.0, 2.5, 0, 0, 64.0)[0], WARN)  # 中央値が 1 周期超
        level, msg = H.lag_level(170, 25.6, 2.1, 0, 0, 64.0, stale_cutoff=2)
        self.assertEqual(level, WARN)
        self.assertIn("古い cutoff", msg)
        self.assertEqual(H.lag_level(0, 0.0, 0.0, 0, 0, None)[0], FAIL)
        self.assertEqual(H.lag_level(None, None, None, None, None, None)[0], UNKNOWN)

    def test_autoreg_levels(self):
        level, msg = H.autoreg_level("active", "enabled", "no_candidates", 0, 300.0)
        self.assertEqual(level, OK)
        self.assertIn("no_candidates", msg)
        self.assertEqual(H.autoreg_level("inactive", "enabled", "no_candidates", 0, 300.0)[0], WARN)
        self.assertEqual(H.autoreg_level("active", "enabled", None, None, None)[0], WARN)
        self.assertEqual(H.autoreg_level("active", "enabled", "unreadable", None, None)[0], WARN)
        self.assertEqual(H.autoreg_level("active", "enabled", "needs_operator", 1, 300.0)[0], FAIL)
        self.assertEqual(H.autoreg_level("active", "enabled", "slack_unavailable", 2, 300.0)[0], WARN)
        self.assertEqual(H.autoreg_level("active", "enabled", "no_candidates", 0, 7200.0)[0], WARN)
        self.assertEqual(H.autoreg_level(None, None, None, None, None)[0], UNKNOWN)
        self.assertEqual(H.autoreg_level("", None, None, None, None)[0], UNKNOWN)

    def test_backup_levels(self):
        self.assertEqual(H.backup_level(86400.0)[0], OK)
        self.assertEqual(H.backup_level(7.5 * 86400)[0], WARN)
        self.assertEqual(H.backup_level(31 * 86400)[0], FAIL)
        level, msg = H.backup_level(None)
        self.assertEqual(level, FAIL)
        self.assertIn("見つからない", msg)

    def test_newest_backup_mtime_reads_names_only(self):
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            self.assertIsNone(H.newest_backup_mtime(os.path.join(tmp, "slacklogger-backup-*", "*.pgdump.age")))
            os.makedirs(os.path.join(tmp, "slacklogger-backup-20261022"))
            older = os.path.join(tmp, "slacklogger-backup-20261022", "a.pgdump.age")
            newer = os.path.join(tmp, "slacklogger-backup-20261022", "b.pgdump.age")
            for path, age in ((older, 500), (newer, 100)):
                with open(path, "wb") as handle:
                    handle.write(b"not read")
                os.utime(path, (fakes.NOW - age, fakes.NOW - age))
            got = H.newest_backup_mtime(os.path.join(tmp, "slacklogger-backup-*", "*.pgdump.age"))
            self.assertEqual(int(got), int(fakes.NOW - 100))

    def test_public_levels(self):
        self.assertEqual(H.public_level("200", "401", "200", "200")[0], OK)
        level, _, hint = H.public_level("502", "502", "200", "200")
        self.assertEqual((level, hint), (FAIL, "edge"))
        level, _, hint = H.public_level("502", "502", "000", "200")
        self.assertEqual((level, hint), (FAIL, "web"))
        level, _, hint = H.public_level("502", "502", "200", "000")
        self.assertEqual((level, hint), (FAIL, "tunnel"))
        self.assertEqual(H.public_level("200", "500", "200", "200")[0], WARN)
        self.assertEqual(H.public_level(None, None, "200", "200")[0], UNKNOWN)
        self.assertEqual(H.public_level("502", "502", None, None)[0], UNKNOWN)


def _probe(**over):
    """keepalive の確認の読み取り結果（正常な Keepalive のみ構成）に上書きを重ねる。"""
    base = {"state": "Running", "loops": 1, "wsl_children": 1, "loop_age_s": 7200, "log_present": True,
            "last_exit_age_s": None, "last_exit_code": None, "last_exit_elapsed_s": None, "restarts": 0}
    base.update(over)
    return base


class KeepaliveOnlyLevelTests(unittest.TestCase):
    """Watchdog が無い構成（Keepalive のみ）の判定。Task Scheduler の 5 分ごとのトリガーが見張り役。"""

    def test_running_with_loop_and_child_is_ok(self):
        level, msg = H.keepalive_only_level(_probe())
        self.assertEqual(level, OK)
        self.assertIn("Running", msg)
        self.assertIn("Watchdog なし", msg)
        self.assertIn("ループ 1 個", msg)
        self.assertIn("wsl.exe の子 1 個", msg)
        self.assertIn("run exit の記録なし", msg)

    def test_old_run_exit_is_shown_but_ok(self):
        level, msg = H.keepalive_only_level(_probe(last_exit_age_s=2976, last_exit_code="1", last_exit_elapsed_s=588))
        self.assertEqual(level, OK)
        self.assertIn("最後の run exit は 49 分前（コード 1、稼働 9 分）", msg)

    def test_run_exit_within_ten_minutes_is_warn(self):
        for age, level in ((60, WARN), (600, WARN), (601, OK)):
            with self.subTest(age=age):
                got, msg = H.keepalive_only_level(_probe(last_exit_age_s=age, last_exit_code="0xC000013A",
                                                          last_exit_elapsed_s=3000))
                self.assertEqual(got, level)
                if level == WARN:
                    self.assertIn("run exit", msg)
                    self.assertIn("0xC000013A", msg)
                    self.assertIn("起き直した", msg)

    def test_state_not_running_is_fail_and_mentions_the_five_minute_trigger(self):
        for state in ("Ready", "Queued", "Unknown"):
            with self.subTest(state=state):
                level, msg = H.keepalive_only_level(_probe(state=state, loops=0, wsl_children=0))
                self.assertEqual(level, FAIL)
                self.assertIn(state, msg)
                self.assertIn("5 分ごとのトリガー", msg)

    def test_disabled_task_is_fail_without_claiming_it_will_restart(self):
        level, msg = H.keepalive_only_level(_probe(state="Disabled", loops=0, wsl_children=0))
        self.assertEqual(level, FAIL)
        self.assertIn("無効", msg)
        self.assertIn("起動しない", msg)

    def test_running_without_loop_is_fail(self):
        level, msg = H.keepalive_only_level(_probe(loops=0, wsl_children=0))
        self.assertEqual(level, FAIL)
        self.assertIn("ループが無い", msg)
        self.assertIn("5 分ごとのトリガー", msg)

    def test_more_than_one_loop_or_missing_child_is_warn(self):
        level, msg = H.keepalive_only_level(_probe(loops=2))
        self.assertEqual(level, WARN)
        self.assertIn("2 個", msg)
        level, msg = H.keepalive_only_level(_probe(wsl_children=0))
        self.assertEqual(level, WARN)
        self.assertIn("wsl.exe が無い", msg)

    def test_unreadable_probe_is_unknown(self):
        self.assertEqual(H.keepalive_only_level(None)[0], UNKNOWN)
        self.assertEqual(H.keepalive_only_level(_probe(state=None))[0], UNKNOWN)
        self.assertEqual(H.keepalive_only_level(_probe(loops=None))[0], UNKNOWN)


class KeepaliveProbeParserTests(unittest.TestCase):
    def test_full_output(self):
        env = fakes.FakeEnv()
        env.keepalive_last_exit = {"age_s": 2976, "code": "1", "elapsed_s": 588}
        env.keepalive_restarts = 1
        got = H.parse_keepalive_probe(env.keepalive_probe_output())
        self.assertEqual(got["state"], "Running")
        self.assertEqual((got["loops"], got["wsl_children"], got["loop_age_s"]), (1, 1, 7200))
        self.assertIs(got["log_present"], True)
        self.assertEqual((got["last_exit_age_s"], got["last_exit_code"], got["last_exit_elapsed_s"]), (2976, "1", 588))
        self.assertEqual(got["restarts"], 1)

    def test_missing_or_garbage_output_is_none(self):
        self.assertIsNone(H.parse_keepalive_probe(""))
        self.assertIsNone(H.parse_keepalive_probe("keepalive.state=Running\n"))  # loops / wsl_children が無い
        self.assertIsNone(H.parse_keepalive_probe("Get-ScheduledTask : 権限がありません\n"))

    def test_unexpected_text_is_dropped_not_displayed(self):
        text = ("keepalive.state=Run ning; rm -rf\nkeepalive.loops=1\nkeepalive.wsl_children=1\n"
                "keepalive.last_exit_code=postgresql://u:p@h/db\nkeepalive.last_exit_age_s=abc\n")
        got = H.parse_keepalive_probe(text)
        self.assertIsNone(got["state"])
        self.assertIsNone(got["last_exit_code"])
        self.assertIsNone(got["last_exit_age_s"])

    def test_empty_state_is_none(self):
        got = H.parse_keepalive_probe("keepalive.state=\nkeepalive.loops=0\nkeepalive.wsl_children=0\n")
        self.assertIsNone(got["state"])


class KeepaliveProbeCommandTests(unittest.TestCase):
    """Windows 機で実行する PowerShell は、読むだけで、PID・利用者名・コマンドライン全文を出さない。"""

    def script(self) -> str:
        prefix = "powershell -NoProfile -NonInteractive -EncodedCommand "
        self.assertTrue(H.CMD_KEEPALIVE_PROBE.startswith(prefix))
        import base64
        return base64.b64decode(H.CMD_KEEPALIVE_PROBE[len(prefix):]).decode("utf-16-le")

    def test_only_read_only_cmdlets(self):
        import re
        allowed = {"Get-ScheduledTask", "Get-CimInstance", "Where-Object", "ForEach-Object", "Sort-Object",
                   "Select-Object", "Join-Path", "Test-Path", "Get-Content", "Get-Date"}
        used = set(re.findall(r"\b[A-Z][a-z]+-[A-Z][A-Za-z]+\b", self.script()))
        self.assertTrue(used, "コマンドレットを検出できない")
        self.assertEqual(used - allowed, set(), "許可していないコマンドレットがある")
        for word in ("schtasks", "Start-", "Stop-", "Restart-", "Set-", "Remove-", "taskkill", "wsl.exe -",
                     "Invoke-", "Out-File", "Add-Content", "Set-Content"):
            self.assertNotIn(word, self.script())

    def test_never_prints_process_ids_user_names_or_command_lines(self):
        import re
        script = self.script()
        # CommandLine は「含むか」の比較（-like）にだけ使う
        self.assertEqual(len(re.findall(r"CommandLine", script)),
                         len(re.findall(r"\(\[string\]\$_\.CommandLine\) -like", script)))
        for word in ("USERNAME", "UserName", "UserId", "Sid", "SID", "GetOwner", "Write-"):
            self.assertNotIn(word, script)
        # 出力する行の見出しは keepalive.* だけ
        outputs = re.findall(r"^'([^']+)'\+", script, re.MULTILINE) + re.findall(r"\{'([^']+)'\+", script)
        self.assertTrue(outputs)
        for head in outputs:
            self.assertTrue(head.startswith("keepalive."), head)

    def test_command_fits_in_the_cmd_exe_limit(self):
        self.assertLess(len(H.CMD_KEEPALIVE_PROBE), 7000)  # cmd.exe の1行は 8191 文字まで


NOW = 1_800_000_000.0  # 純粋関数の試験用の「今」（秒）


def _turns(spec):
    """[(何分前, 区分), ...] を (epoch, 区分) の一覧にする。"""
    return [(int(NOW - minutes * 60), code) for minutes, code in spec]


def _failing(minutes_total, step=3, ago_start=0):
    """ago_start 分前から minutes_total 分間、step 分おきに失敗した turn の一覧。"""
    return [(ago_start + m, "F") for m in range(0, int(minutes_total) + 1, step)]


class TurnOutcomeTests(unittest.TestCase):
    def test_outcome_codes(self):
        cases = [
            ((1, 1, 0, 0, 0, 0, 0), "S"),   # observed
            ((1, 0, 1, 0, 0, 0, 0), "S"),   # backfills
            ((1, 0, 0, 0, 0, 0, 1), "F"),
            ((1, 0, 0, 1, 0, 0, 0), "N"),
            ((1, 0, 0, 0, 1, 0, 0), "P"),
            ((1, 0, 0, 0, 0, 1, 0), "K"),
            ((1, 0, 0, 0, 0, 0, 0), "X"),
            ((1, 1, 0, 0, 1, 0, 0), "S"),   # observed のあと続きがある（pending=1）
            ((1, 1, 0, 0, 0, 0, 1), "F"),   # 失敗が優先
        ]
        for values, code in cases:
            with self.subTest(values=values):
                self.assertEqual(H.turn_outcome(*values), code)

    def test_no_turn_or_unreadable_is_none(self):
        self.assertIsNone(H.turn_outcome(0, 0, 0, 0, 0, 0, 0))   # turn が無いラウンド
        self.assertIsNone(H.turn_outcome(None, 0, 0, 0, 0, 0, 0))
        self.assertIsNone(H.turn_outcome(1, 0, 0, 0, 0, 0, None))
        self.assertIsNone(H.turn_outcome(1, -1, 0, 0, 0, 0, 0))


class ParseTurnLinesTests(unittest.TestCase):
    def test_reads_sorted_entries(self):
        text = ("now_epoch=1\nturn|200|1|0|0|0|0|0|1\nturn|100|1|1|0|0|0|0|0\nturn|300|1|0|0|1|0|0|0\n"
                "turn.end=1\nweb.local=200\n")
        self.assertEqual(H.parse_turn_lines(text), [(100, "S"), (200, "F"), (300, "N")])

    def test_missing_end_marker_means_unreadable(self):
        self.assertIsNone(H.parse_turn_lines("turn|100|1|1|0|0|0|0|0\n"))
        self.assertIsNone(H.parse_turn_lines(""))

    def test_empty_section_is_readable_but_empty(self):
        self.assertEqual(H.parse_turn_lines("turn.end=1\n"), [])

    def test_malformed_lines_are_skipped(self):
        text = ("turn|100|1|1|0|0|0|0|0\n"
                "turn|abc|1|1|0|0|0|0|0\n"       # 時刻が数でない
                "turn|110|1|1|0|0|0|0\n"          # 欄が足りない
                "turn|120|1|1|0|0|0|0|0|9\n"      # 欄が多い
                "turn|130|0|0|0|0|0|0|0\n"        # turn が無い
                "turn|140|1|||0|0|0|0\n"          # 件数が空
                "turn.end=1\n")
        self.assertEqual(H.parse_turn_lines(text), [(100, "S")])


class CollectorTurnsLevelTests(unittest.TestCase):
    """unit が active でラウンドが回っていても、turn が失敗し続けているかの判定。"""

    def level(self, spec, started_min_ago=3 * 24 * 60, active=True, failed_lanes=None, **kw):
        started = None if started_min_ago is None else NOW - started_min_ago * 60
        return H.collector_turns_level(_turns(spec), NOW, active, started, failed_lanes, **kw)

    def test_normal_operation_is_ok(self):
        # 成功が 17 分おき、失敗 1 件が混じる（06PC の通常運転）
        spec = [(1, "S"), (18, "S"), (25, "F"), (35, "S"), (52, "N"), (60, "S"), (77, "S"), (94, "S")]
        level, msg, facts = self.level(spec)
        self.assertEqual(level, OK)
        self.assertIn("最後の成功（observed / backfills）から 1 分", msg)
        self.assertEqual(facts["failed_since_success"], 0)
        self.assertEqual(facts["succeeded"], 6)

    def test_all_failures_for_an_hour_is_fail(self):
        # 2026-11-21 の 07PC の状況: ラウンドは回る（turn がある）が、成功が 1 件も無い
        level, msg, facts = self.level(_failing(70), started_min_ago=80)
        self.assertEqual(level, FAIL)
        self.assertIn("成功（observed / backfills）が無いまま", msg)
        self.assertIn("Slack を読めていない疑い", msg)
        self.assertIn("失敗の区分は journal の turn_failed の行で確認", msg)
        self.assertFalse(facts["has_success"])
        self.assertGreaterEqual(facts["failed_since_success"], 20)

    def test_all_failures_for_half_an_hour_is_warn(self):
        level, msg, _ = self.level(_failing(40), started_min_ago=45)
        self.assertEqual(level, WARN)
        self.assertIn("60 分以上続くと FAIL", msg)

    def test_a_few_minutes_of_failures_is_still_ok(self):
        level, _, _ = self.level(_failing(15), started_min_ago=20)
        self.assertEqual(level, OK)

    def test_boundaries_of_time_and_count(self):
        def at(minutes_since_success, failed):
            spec = [(minutes_since_success, "S")] + [(minutes_since_success - 1 - i, "F") for i in range(failed)]
            return self.level(spec)[0]
        self.assertEqual(at(29.9, 5), OK)     # 30 分に届かない
        self.assertEqual(at(30, 5), WARN)
        self.assertEqual(at(59.9, 5), WARN)
        self.assertEqual(at(60, 5), FAIL)
        self.assertEqual(at(120, 4), OK)      # 失敗が 5 回に満たない（待ちだけ）
        self.assertEqual(at(120, 5), FAIL)

    def test_waiting_only_is_not_a_failure(self):
        # 429 で待つだけ（not_due）。失敗が無いので、成功が 1 時間以上無くても判定しない
        spec = [(m, "N") for m in range(1, 90, 3)] + [(95, "S")]
        self.assertEqual(self.level(spec)[0], OK)

    def test_failures_interleaved_with_waits_are_counted(self):
        # 失敗と not_due が交互に並び、成功が 45 分無い（06PC の 11-19 のような日）
        spec = [(m, "F" if m % 2 else "N") for m in range(1, 45)] + [(46, "S")]
        level, _, facts = self.level(spec)
        self.assertEqual(level, WARN)
        self.assertGreaterEqual(facts["failed_since_success"], 20)

    def test_recovery_is_judged_by_the_first_success(self):
        spec = _failing(90, ago_start=3) + [(1, "S")]
        level, msg, facts = self.level(spec)
        self.assertEqual(level, OK)               # 最初の成功で OK に戻る（失敗の数え直し）
        self.assertEqual(facts["failed_since_success"], 0)
        self.assertIn("1 分", msg)
        # 成功の直前までの失敗が、成功の後の失敗として数えられない
        spec = _failing(90, ago_start=10) + [(8, "S")] + [(2, "F")]
        self.assertEqual(self.level(spec)[2]["failed_since_success"], 1)

    def test_restart_does_not_clear_the_failure_history(self):
        # 直さずに再起動しただけでは OK に戻らない（回復は最初の成功で判定する）
        spec = [(75, "S")] + _failing(70, ago_start=1)  # 最後の成功は 75 分前、その後は失敗だけ
        self.assertEqual(self.level(spec, started_min_ago=5)[0], FAIL)

    def test_without_any_success_in_the_window_the_start_time_is_the_reference(self):
        # 窓に成功が 1 件も無いとき（新しい配置の直後、長い停止の後の起動）は、起動から数える
        self.assertEqual(self.level(_failing(8), started_min_ago=10)[0], OK)
        self.assertEqual(self.level(_failing(40), started_min_ago=45)[0], WARN)
        self.assertEqual(self.level(_failing(70), started_min_ago=75)[0], FAIL)
        # 起動前の失敗は、起動後の成功なしの失敗として数えない
        spec = _failing(120, ago_start=20)   # 20〜140 分前に失敗（起動は 10 分前）
        self.assertEqual(self.level(spec, started_min_ago=10)[0], OK)

    def test_unknown_start_time_uses_the_window(self):
        level, msg, facts = self.level(_failing(30), started_min_ago=None)
        self.assertEqual(level, FAIL)   # 窓の 3 時間に成功が無く、失敗が 5 回以上
        self.assertIn("3.0 時間", msg)

    def test_entries_outside_the_window_are_ignored(self):
        spec = [(4 * 60, "S")] + _failing(20)       # 成功は 4 時間前（窓の外）
        level, _, facts = self.level(spec, started_min_ago=None)
        self.assertFalse(facts["has_success"])
        self.assertEqual(level, FAIL)
        # 窓の外の失敗は数えない
        self.assertEqual(self.level([(1, "S")] + [(5 * 60 + m, "F") for m in range(10)])[2]["failed"], 0)

    def test_future_entries_are_ignored(self):
        spec = [(-30, "F")] * 10 + [(5, "S")]       # 30 分先の時刻（時計のずれ）
        self.assertEqual(self.level(spec)[2]["failed"], 0)

    def test_failed_lanes_total_is_added_to_the_message(self):
        level, msg, facts = self.level(_failing(70), started_min_ago=80, failed_lanes=16)
        self.assertIn("失敗が続くレーン 16 件", msg)
        self.assertEqual(facts["failed_lanes_total"], 16)
        # failed_lanes_total だけでは判定しない（回復の後も 1 レーンずつしか減らないため）
        self.assertEqual(self.level([(1, "S")], failed_lanes=500)[0], OK)

    def test_unavailable_inputs(self):
        self.assertEqual(self.level([(1, "S")], active=False)[0], UNKNOWN)
        self.assertEqual(H.collector_turns_level(None, NOW, True, None)[0], UNKNOWN)
        # 記録が無い: 起動直後は保留（OK）、それ以外は UNKNOWN
        level, msg, _ = self.level([], started_min_ago=5)
        self.assertEqual(level, OK)
        self.assertIn("起動直後は判定を保留", msg)
        self.assertEqual(self.level([], started_min_ago=120)[0], UNKNOWN)
        self.assertEqual(self.level([], started_min_ago=None)[0], UNKNOWN)

    def test_thresholds_are_parameters(self):
        spec = _failing(40, step=5)
        self.assertEqual(self.level(spec, started_min_ago=45)[0], WARN)
        self.assertEqual(self.level(spec, started_min_ago=45, warn_s=3600, fail_s=7200)[0], OK)
        self.assertEqual(self.level(spec, started_min_ago=45, min_failed=50)[0], OK)


class LanesLevelTests(unittest.TestCase):
    """collector.lanes は観測と補完の blocked を分けて数える。"""

    def test_counts_are_split_and_retry_blocked_is_not_recommended(self):
        level, msg = H.lanes_level(2, 164, 1, OK)
        self.assertEqual(level, WARN)
        self.assertIn("観測 blocked 2 件、補完 blocked 164 件、連続失敗 1 件", msg)
        self.assertNotIn("blocked 166 件", msg)
        self.assertIn("collector.observation", msg)
        self.assertIn("補完は自動では戻らない。--retry-blocked は 10-30 の試行で効かなかった", msg)
        self.assertIn("効果の見込みを利用者と確かめる", msg)

    def test_observation_only_does_not_advise_retry_blocked_as_the_fix(self):
        level, msg = H.lanes_level(2, 0, 0, OK)
        self.assertEqual(level, WARN)
        self.assertIn("観測 blocked 2 件、補完 blocked 0 件", msg)
        self.assertNotIn("10-30 の試行", msg)
        self.assertIn("--retry-blocked では戻らないことがある", msg)

    def test_backfill_only_keeps_the_warn_but_does_not_recommend_retry_blocked(self):
        level, msg = H.lanes_level(0, 164, 0, OK)
        self.assertEqual(level, WARN)
        self.assertIn("補完 blocked 164 件", msg)
        self.assertIn("効果の見込みを利用者と確かめる", msg)
        self.assertNotIn("原因確認後に --retry-blocked", msg)
        self.assertNotIn("collector.observation", msg)

    def test_expired_admission_is_fail_and_failing_only_is_warn(self):
        level, msg = H.lanes_level(2, 164, 0, FAIL)
        self.assertEqual(level, FAIL)
        self.assertIn("許可の更新が先", msg)
        self.assertEqual(H.lanes_level(0, 0, 3, OK), (WARN, "連続失敗のレーン 3 件"))
        self.assertEqual(H.lanes_level(0, 0, 0, OK)[0], OK)


class ParseObservationBlockedTests(unittest.TestCase):
    def test_reads_reasons_and_the_largest_lag(self):
        got = H.parse_observation_blocked([["store_uncertain", "2", "9.9"], ["source_failure", "1", "3.5"]])
        self.assertEqual(got, ({"store_uncertain": 2, "source_failure": 1}, 9.9))

    def test_no_rows_means_zero_blocked(self):
        self.assertEqual(H.parse_observation_blocked([]), ({}, None))

    def test_unreadable_rows_are_none(self):
        self.assertIsNone(H.parse_observation_blocked(None))
        self.assertIsNone(H.parse_observation_blocked([["store_uncertain", "x", "9.9"]]))
        self.assertIsNone(H.parse_observation_blocked([["store_uncertain"]]))
        self.assertIsNone(H.parse_observation_blocked([["store_uncertain", "-1", "9.9"]]))

    def test_missing_lag_is_none_and_unsafe_reason_is_other(self):
        got = H.parse_observation_blocked([["store_uncertain", "2", ""], ["Bad Reason; rm", "1", "1.0"],
                                           ["postgresql://u:p@h/db", "1", "2.0"]])
        self.assertEqual(got, ({"store_uncertain": 2, "other": 2}, 2.0))


class ObservationBlockedLevelTests(unittest.TestCase):
    def test_store_uncertain_is_warn_and_points_to_reissue(self):
        level, msg = H.observation_blocked_level(2, {"store_uncertain": 2}, 9.9, OK)
        self.assertEqual(level, WARN)
        self.assertIn("観測 blocked 2 件（理由: store_uncertain 2 件）、最大 9.9 日遅れ", msg)
        self.assertIn("--reissue-blocked-observation", msg)
        self.assertIn("recovery-playbook.md §4.7", msg)
        self.assertIn("--retry-blocked でも戻らない", msg)
        self.assertNotIn("原因を確認してから", msg)   # 理由が store_uncertain だけなら、他の理由の案内は出さない
        self.assertNotIn("原因確認後に --retry-blocked", msg)

    def test_fail_threshold_matches_the_lag_check(self):
        for days, level in ((7.1, WARN), (30.0, WARN), (30.1, FAIL), (31.0, FAIL)):
            with self.subTest(days=days):
                got, msg = H.observation_blocked_level(2, {"store_uncertain": 2}, days, OK)
                self.assertEqual(got, level)
        _, msg = H.observation_blocked_level(2, {"store_uncertain": 2}, 31.0, OK)
        self.assertIn("30 日超", msg)
        self.assertIn("--reissue-blocked-observation", msg)

    def test_other_reasons_do_not_get_the_reissue_advice(self):
        level, msg = H.observation_blocked_level(1, {"source_failure": 1}, 2.0, OK)
        self.assertEqual(level, WARN)
        self.assertNotIn("--reissue-blocked-observation", msg)
        self.assertIn("原因を確認してから対処を決める", msg)

    def test_mixed_reasons_get_both_notes(self):
        _, msg = H.observation_blocked_level(3, {"store_uncertain": 2, "source_failure": 1}, 2.0, OK)
        self.assertIn("store_uncertain 2 件、source_failure 1 件", msg)
        self.assertIn("--reissue-blocked-observation", msg)
        self.assertIn("store_uncertain 以外は", msg)

    def test_unreadable_reasons_is_still_warn(self):
        level, msg = H.observation_blocked_level(2, None, None, OK)
        self.assertEqual(level, WARN)
        self.assertIn("理由を読めない", msg)
        self.assertNotIn("--reissue-blocked-observation", msg)

    def test_zero_unknown_and_expired_admission(self):
        self.assertEqual(H.observation_blocked_level(0, {}, None, OK), (OK, "観測レーンの blocked 0 件"))
        self.assertEqual(H.observation_blocked_level(None, None, None, OK)[0], UNKNOWN)
        level, msg = H.observation_blocked_level(2, {"store_uncertain": 2}, 1.0, FAIL)
        self.assertEqual(level, FAIL)
        self.assertIn("許可の更新が先", msg)


class LagLevelBlockedWordingTests(unittest.TestCase):
    def test_blocked_lanes_are_not_described_as_waiting(self):
        # 今回の状況: 遅れ 9.9 日、観測 blocked 2 件、待つレーンは 0 件
        level, msg = H.lag_level(172, 2.4, 9.9, 2, 0, 80.0, stale_cutoff=0, obs_blocked=2)
        self.assertEqual(level, WARN)
        self.assertIn("観測 blocked 2 件", msg)
        self.assertIn("待っても戻らない", msg)
        self.assertNotIn("待つレーン", msg)
        self.assertNotIn("次の周期まで最大 4 時間待つ", msg)

    def test_waiting_wording_is_only_for_lanes_that_will_be_retaken(self):
        level, msg = H.lag_level(172, 2.4, 2.0, 0, 0, 88.0, stale_cutoff=2, obs_blocked=0)
        self.assertEqual(level, WARN)
        self.assertIn("古い cutoff のまま待つレーン 2 件", msg)
        self.assertIn("次の周期まで最大 4 時間待つ", msg)

    def test_blocked_lane_over_thirty_days_is_fail_with_the_blocked_note(self):
        level, msg = H.lag_level(172, 24.4, 31.0, 1, 1, 59.0, obs_blocked=1)
        self.assertEqual(level, FAIL)
        self.assertIn("待っても戻らない", msg)

    def test_without_blocked_the_old_wording_stays(self):
        _, msg = H.lag_level(172, 24.4, 9.9, 2, 0, 80.0)
        self.assertIn("収集の速度と失敗を確認", msg)
        _, msg = H.lag_level(172, 24.4, 31.0, 1, 1, 59.0)
        self.assertIn("追いつき速度の確認が先", msg)


class ParserTests(unittest.TestCase):
    def test_wsl_running_utf16_and_none(self):
        self.assertTrue(wsl_running_has("Ubuntu-24.04\r\n".encode("utf-16-le")))
        self.assertFalse(wsl_running_has("There are no running distributions.\r\n".encode("utf-16-le")))
        self.assertTrue(wsl_running_has(b"Ubuntu-24.04\n"))
        self.assertFalse(wsl_running_has(b""))

    def test_watchdog_tail(self):
        age, state = parse_watchdog_tail("2026-10-21 22:32:30 Running", fakes.NOW)
        self.assertEqual(state, "Running")
        self.assertEqual(int(age), 450)  # 22:40:00 JST - 22:32:30 JST
        self.assertIsNone(parse_watchdog_tail("not a log line", fakes.NOW))

    def test_collector_summary_numbers_only(self):
        text = ("slack-collect-public: round=661 targets=140 blocked_lanes_total=183 "
                "failed_lanes_total=1 all_backfills_complete=false clock_paused=false junk=abc")
        summary = parse_collector_summary(text)
        self.assertEqual(summary["round"], 661)
        self.assertEqual(summary["blocked_lanes_total"], 183)
        self.assertIs(summary["all_backfills_complete"], False)
        self.assertNotIn("junk", summary)
        self.assertIsNone(parse_collector_summary("something else"))

    def test_db_rows_and_kv(self):
        text = "db.adm.rc=0\ndb.adm|140|140|165.1|0\nlinger=yes\n"
        self.assertEqual(parse_db_rows(text), {"adm": [["140", "140", "165.1", "0"]]})
        self.assertEqual(parse_kv_lines(text)["linger"], "yes")

    def test_redact_masks_secret_like_text(self):
        masked = redact("ok postgresql://user:pw@host/db token=abc xoxb-123 CURSOR_SIGNING_KEY=zzz")
        self.assertNotIn("postgresql://", masked)
        self.assertNotIn("abc", masked)
        self.assertNotIn("xoxb", masked)
        self.assertNotIn("zzz", masked)

    def test_ssh_category(self):
        self.assertEqual(ssh_category(Proc(0)), "ok")
        self.assertEqual(ssh_category(Proc(124, timed_out=True)), "timeout")
        self.assertEqual(ssh_category(Proc(255, b"", b"Permission denied (publickey)")), "auth")
        self.assertEqual(ssh_category(Proc(255, b"", b"Connection timed out")), "unreachable")
        self.assertEqual(ssh_category(Proc(1)), "failed")
        self.assertEqual(ssh_category(Proc(127)), "no_ssh")

    def test_exit_code_mapping(self):
        self.assertEqual(exit_code_for([OK, OK]), 0)
        self.assertEqual(exit_code_for([OK, WARN]), 1)
        self.assertEqual(exit_code_for([UNKNOWN]), 1)
        self.assertEqual(exit_code_for([FAIL, WARN]), 2)

    def test_bash_command_round_trip(self):
        script = "echo 'a|b' && printf '%s\\n' \"$HOME\"\n"
        self.assertEqual(fakes.decode_bash(bash_command(script)), script)


class RunTests(unittest.TestCase):
    def test_healthy_system_exits_zero(self):
        env = fakes.FakeEnv()
        env.lanes.update({"obs_blocked": 0, "bf_blocked": 0, "failing": 0})
        code, text = run_health(env)
        self.assertEqual(code, 0, text)
        self.assertIn("総合: 全て OK", text)
        self.assertNotIn("[FAIL", text)
        self.assertNotIn("[WARN", text)

    def test_current_like_state_is_warn_for_blocked_lanes(self):
        env = fakes.FakeEnv()  # blocked 183 件、収集許可は 165 時間残り
        code, text = run_health(env)
        self.assertEqual(code, 1, text)
        self.assertIn("[WARN   ] collector のレーン", text)
        self.assertIn("観測 blocked 93 件、補完 blocked 90 件", text)
        self.assertNotIn("[FAIL", text)

    def test_lag_check_reads_the_snapshot_rows(self):
        env = fakes.FakeEnv()
        env.lanes.update({"obs_blocked": 0, "bf_blocked": 0, "failing": 0})
        env.lag.update({"max_days": 26.4, "over7d": 4, "days_to_90": 63.6})
        code, text = run_health(env, ["--only", "collector.lag"])
        self.assertEqual(code, 1, text)
        self.assertIn("[WARN   ] collector の観測の遅れと 90 日線", text)
        self.assertIn("7 日超 4 件", text)
        self.assertIn("90 日線まで 64 日", text)
        env.lag.update({"over30d": 1, "max_days": 31.0})
        code, text = run_health(env, ["--only", "collector.lag"])
        self.assertEqual(code, 2, text)
        env.sched["stale_cutoff"] = 3
        env.lag.update({"over30d": 0, "over7d": 0, "max_days": 2.0})
        code, text = run_health(env, ["--only", "collector.lag", "--json"])
        doc = json.loads(text)
        self.assertEqual(doc["checks"][0]["facts"]["stale_cutoff"], 3)
        self.assertEqual(doc["checks"][0]["facts"]["continuation"], 5)
        self.assertEqual(doc["checks"][0]["level"], WARN)

    def test_attachment_retirements_warn_while_a_file_is_not_ready_again(self):
        env = fakes.FakeEnv()
        code, text = run_health(env, ["--only", "db.attachment_retirements"])
        self.assertEqual(code, 0, text)
        self.assertIn("file_object_retirements は 0 件", text)
        # Rows stay after the importer publishes the content again.
        env.retirements = 3
        code, text = run_health(env, ["--only", "db.attachment_retirements"])
        self.assertEqual(code, 0, text)
        self.assertIn("該当する添付はすべて保存済みに戻っている", text)
        env.retired_not_ready = 2
        code, text = run_health(env, ["--only", "db.attachment_retirements"])
        self.assertEqual(code, 1, text)
        self.assertIn("file_object_retirements が 3 件。うち添付 2 件は保存済みに戻っておらず", text)
        env.retire_rc = "1"
        code, text = run_health(env, ["--only", "db.attachment_retirements"])
        self.assertIn("[UNKNOWN] 添付の本体の削除待ち", text)

    def test_autoregister_check_reports_a_stopped_timer(self):
        env = fakes.FakeEnv()
        code, text = run_health(env, ["--only", "wsl.autoregister"])
        self.assertEqual(code, 0, text)
        self.assertIn("timer 動作中、直近の実行は no_candidates、5 分前", text)
        env.autoreg["timer"] = "inactive"
        code, text = run_health(env, ["--only", "wsl.autoregister"])
        self.assertEqual(code, 1, text)
        self.assertIn("自動登録 timer が inactive", text)
        self.assertIn("systemctl --user start slacklogger-auto-register.timer", text)
        env.autoreg.update({"timer": "active", "result": "needs_operator", "exit": 4})
        code, text = run_health(env, ["--only", "wsl.autoregister"])
        self.assertEqual(code, 2, text)
        env.autoreg.update({"result": None})
        code, text = run_health(env, ["--only", "wsl.autoregister"])
        self.assertEqual(code, 1, text)
        self.assertIn("直近の実行記録", text)
        env.wsl_running = False
        code, text = run_health(env, ["--only", "wsl.autoregister"])
        self.assertIn("[UNKNOWN] 新チャンネルの自動登録 timer", text)

    def backup_status(self, env, dump_result="ok", phase=None, verify_result="match", match_age_days=2.0):
        """k22_encrypted_dump.py の状態ファイルの合成データ。"""
        def iso(age_s):
            return dt.datetime.fromtimestamp(env.now() - age_s, dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        dump = {"result": dump_result, "last_success_utc": iso(3600)}
        if dump_result == "failed":
            dump["failure"] = {"phase": phase or "remote_failed", "detail": "ssh_rc=255 stderr=[1 x ssh: connect to host <id>]"}
        verify = {"result": verify_result, "failure": None}
        if match_age_days is not None:
            verify["last_match_utc"] = iso(match_age_days * 86400)
        return {"schema": "k22-backup-status/1", "dump": dump, "verify": verify}

    def test_backup_status_ok_adds_nothing(self):
        env = fakes.FakeEnv()
        code, text = run_health(env, ["--only", "backup.age"], backup_status=self.backup_status(env))
        self.assertEqual(code, 0, text)
        self.assertIn("[OK     ] 別置きの暗号化ダンプ", text)

    def test_backup_status_failed_dump_warns_even_when_an_older_dump_is_fresh(self):
        env = fakes.FakeEnv()
        code, text = run_health(env, ["--only", "backup.age"], backup_age_s=20 * 3600,
                                backup_status=self.backup_status(env, dump_result="failed"))
        self.assertEqual(code, 1, text)
        self.assertIn("[WARN   ] 別置きの暗号化ダンプ", text)
        self.assertIn("直近のダンプが失敗（段階: remote_failed）", text)
        self.assertIn("k22_encrypted_dump.py dump", text)
        self.assertNotIn("ssh: connect", text)  # 失敗の詳細（外部の生エラー）は出さない

    def test_backup_status_verify_problems_warn(self):
        env = fakes.FakeEnv()
        for kwargs, expect in (
            (dict(verify_result="mismatch", match_age_days=9.0), "最後の復元の照合が不一致"),
            (dict(verify_result="failed", match_age_days=1.0), "最後の復元の照合が失敗"),
            (dict(match_age_days=8.5), "最後の復元の照合の成功から 8.5 日（8 日超）"),
            (dict(match_age_days=None), "復元の照合の成功の記録が無い"),
        ):
            code, text = run_health(env, ["--only", "backup.age"], backup_status=self.backup_status(env, **kwargs))
            self.assertEqual(code, 1, (kwargs, text))
            self.assertIn(expect, text)
            self.assertIn("k22_encrypted_dump.py verify", text)
        code, text = run_health(env, ["--only", "backup.age"], backup_status=self.backup_status(env, match_age_days=7.5))
        self.assertEqual(code, 0, text)

    def test_backup_status_never_lowers_a_fail(self):
        env = fakes.FakeEnv()
        code, text = run_health(env, ["--only", "backup.age"], backup_age_s=40 * 86400,
                                backup_status=self.backup_status(env, dump_result="failed"))
        self.assertEqual(code, 2, text)
        self.assertIn("[FAIL   ]", text)

    def test_backup_status_without_a_verify_block_is_silent(self):
        env = fakes.FakeEnv()
        status = {"schema": "k22-backup-status/1", "dump": {"result": "ok"}}
        code, text = run_health(env, ["--only", "backup.age"], backup_status=status)
        self.assertEqual(code, 0, text)

    def test_read_backup_status_checks_schema_and_tolerates_bad_files(self):
        with tempfile.TemporaryDirectory() as tmp:
            p = os.path.join(tmp, "s.json")
            self.assertIsNone(H.read_backup_status(p))
            Path(p).write_text("{broken")
            self.assertIsNone(H.read_backup_status(p))
            Path(p).write_text(json.dumps({"schema": "other/1"}))
            self.assertIsNone(H.read_backup_status(p))
            Path(p).write_text(json.dumps({"schema": "k22-backup-status/1", "dump": {}}))
            self.assertEqual(H.read_backup_status(p)["dump"], {})

    def test_backup_check_uses_the_injected_mtime_only(self):
        env = fakes.FakeEnv()
        code, text = run_health(env, ["--only", "backup.age"], backup_age_s=19 * 86400)
        self.assertEqual(code, 1, text)
        self.assertIn("[WARN   ] 別置きの暗号化ダンプ", text)
        self.assertIn("19.0 日", text)
        self.assertIn("k22_encrypted_dump.py dump", text)
        self.assertNotIn("recovery.py", text)
        code, text = run_health(env, ["--only", "backup.age"], backup_age_s=None)
        self.assertEqual(code, 2, text)
        self.assertIn("見つからない", text)
        code, text = run_health(env, ["--only", "backup.age"], backup_age_s=3600)
        self.assertEqual(code, 0, text)
        # バックアップの判定は WSL にも Windows にも接続しない。
        self.assertEqual(env.calls, [])

    def test_wsl_stopped_reports_fail_with_next_command(self):
        env = fakes.FakeEnv()
        env.wsl_running = False
        code, text = run_health(env)
        self.assertEqual(code, 2, text)
        self.assertIn("[FAIL   ] WSL（Ubuntu-24.04）の起動状態", text)
        self.assertIn("--step wsl-start --apply", text)
        self.assertIn("[UNKNOWN] system unit", text)  # WSL 未起動のため未確認

    def test_windows_unreachable_is_unknown_not_crash(self):
        env = fakes.FakeEnv()
        env.win_ssh_ok = False
        code, text = run_health(env)
        self.assertEqual(code, 1, text)
        self.assertIn("[UNKNOWN] Windows 機", text)
        self.assertNotIn("[FAIL   ] wsl.ssh", text)
        self.assertIn("総合:", text)

    def test_failed_snapshot_continues_other_checks(self):
        env = fakes.FakeEnv()
        env.force["bash -c"] = Proc(1, b"", b"")  # WSL の読み取りが失敗
        code, text = run_health(env)
        self.assertEqual(code, 2, text)
        self.assertIn("[FAIL   ] WSL（slacklogger-wsl）への接続", text)
        self.assertIn("[UNKNOWN] 収集許可（admission）の残り時間", text)
        self.assertIn("[OK     ] 公開URL", text)  # WSL と無関係な判定は続行する

    def test_exception_inside_one_check_is_contained(self):
        env = fakes.FakeEnv()

        def boom(ctx):
            raise RuntimeError("secret-looking detail postgresql://u:p@h/db")

        checks = [("db.admission", boom), ("public.url", H.check_public_url)]
        with mock.patch.object(H, "CHECKS", checks):
            code, text = run_health(env)
        self.assertIn("判定中にエラー（RuntimeError）", text)
        self.assertNotIn("postgresql://", text)
        self.assertIn(code, (0, 1, 2))

    def test_secret_like_remote_output_is_never_printed(self):
        env = fakes.FakeEnv()
        env.force["Get-Content"] = Proc(0, b"postgresql://user:hunter2@host/db Running\n")
        _, text = run_health(env)
        self.assertNotIn("hunter2", text)
        self.assertNotIn("postgresql://", text)

    def test_only_filter_runs_selected_checks(self):
        env = fakes.FakeEnv()
        code, text = run_health(env, ["--only", "db.admission"])
        self.assertEqual(code, 0, text)
        check_lines = [line for line in text.splitlines() if line.startswith("[")]
        self.assertEqual(len(check_lines), 1, text)
        self.assertIn("収集許可（admission）", check_lines[0])

    def test_json_output_has_expected_shape(self):
        env = fakes.FakeEnv()
        code, text = run_health(env, ["--json"])
        doc = json.loads(text)
        self.assertEqual(doc["exit_code"], code)
        self.assertEqual(len(doc["checks"]), len(H.CHECKS))
        for check in doc["checks"]:
            self.assertIn(check["level"], (OK, WARN, FAIL, UNKNOWN))
            self.assertIsInstance(check["next"], list)

    def test_read_only_no_mutating_command_is_sent(self):
        env = fakes.FakeEnv()
        env.wsl_running = False
        run_health(env)
        for host, command, stdin in env.calls:
            self.assertFalse(fakes.is_mutating(command), command)
            self.assertIsNone(stdin)


def win_tasks(env: fakes.FakeEnv, argv=None):
    """win.tasks だけを実行し、(終了コード, 判定の辞書) を返す。"""
    code, text = run_health(env, ["--only", "win.tasks", "--json"] + list(argv or []))
    doc = json.loads(text)
    assert len(doc["checks"]) == 1, text
    return code, doc["checks"][0]


class WindowsTaskLayoutTests(unittest.TestCase):
    """06PC 型（Keepalive＋Watchdog）と 07PC 型（Keepalive のみ）の win.tasks の判定。"""

    def keepalive_only_env(self, **over) -> fakes.FakeEnv:
        env = fakes.FakeEnv()
        env.watchdog_task = False
        for key, value in over.items():
            setattr(env, key, value)
        return env

    # --- 06PC 型（今の判定をそのまま保つ） ---

    def test_keepalive_and_watchdog_layout_keeps_the_watchdog_judgement(self):
        env = fakes.FakeEnv()
        code, check = win_tasks(env)
        self.assertEqual((code, check["level"]), (0, OK))
        self.assertEqual(check["title"], "Keepalive / Watchdog タスクと見張りの記録")
        self.assertEqual(check["message"], "Keepalive 登録あり。Watchdog の最終記録 60 秒前（Running）")
        self.assertEqual(check["facts"]["layout"], "keepalive_watchdog")

    def test_keepalive_and_watchdog_layout_does_not_use_the_loop_probe_for_the_level(self):
        env = fakes.FakeEnv()
        env.keepalive_state, env.keepalive_loops, env.keepalive_children = "Ready", 0, 0
        code, check = win_tasks(env)
        self.assertEqual(check["level"], OK)  # 06PC 型は Watchdog の記録で判定する（従来どおり）

    def test_keepalive_and_watchdog_layout_stale_watchdog_log_is_warn(self):
        env = fakes.FakeEnv()
        env.force["Get-Content"] = Proc(0, ("%s Running\n" % env._jst_time(1000)).encode("utf-8"))
        code, check = win_tasks(env)
        self.assertEqual((code, check["level"]), (1, WARN))
        self.assertIn("5分間隔の想定を超過", check["message"])

    def test_keepalive_and_watchdog_layout_unreadable_watchdog_log_is_warn(self):
        env = fakes.FakeEnv()
        env.force["Get-Content"] = Proc(1)
        code, check = win_tasks(env)
        self.assertEqual((code, check["level"]), (1, WARN))
        self.assertIn("Watchdog のログを読めない", check["message"])

    # --- 07PC 型（Watchdog なし） ---

    def test_keepalive_only_layout_running_with_loop_and_child_is_ok(self):
        env = self.keepalive_only_env()
        code, check = win_tasks(env)
        self.assertEqual((code, check["level"]), (0, OK))
        self.assertEqual(check["title"], "Keepalive タスクとループ（Watchdog なし）")
        self.assertIn("Running", check["message"])
        self.assertEqual(check["facts"]["layout"], "keepalive_only")
        self.assertEqual((check["facts"]["loops"], check["facts"]["wsl_children"], check["facts"]["state"]),
                         (1, 1, "Running"))
        self.assertEqual(check["next"], [])
        # Watchdog が無いので、見張りのログは読みに行かない
        self.assertFalse([c for c in env.calls if "Get-Content" in c[1]])

    def test_keepalive_only_layout_old_run_exit_is_ok(self):
        env = self.keepalive_only_env(keepalive_last_exit={"age_s": 2976, "code": "1", "elapsed_s": 588},
                                      keepalive_restarts=1)
        code, check = win_tasks(env)
        self.assertEqual((code, check["level"]), (0, OK))
        self.assertIn("49 分前", check["message"])
        self.assertEqual(check["facts"]["last_exit_code"], "1")

    def test_keepalive_only_layout_recent_run_exit_is_warn(self):
        env = self.keepalive_only_env(keepalive_last_exit={"age_s": 240, "code": "1", "elapsed_s": 588})
        code, check = win_tasks(env)
        self.assertEqual((code, check["level"]), (1, WARN))
        self.assertIn("240 秒前に run exit", check["message"])
        self.assertIn("起き直した", check["message"])

    def test_keepalive_only_layout_stopped_task_is_fail(self):
        env = self.keepalive_only_env(keepalive_state="Ready", keepalive_loops=0, keepalive_children=0)
        code, check = win_tasks(env)
        self.assertEqual((code, check["level"]), (2, FAIL))
        self.assertIn("Ready", check["message"])
        self.assertIn("次の 5 分ごとのトリガーで起き直す", check["message"])
        self.assertTrue(any("schtasks /query" in c for c in check["next"]))  # 読むだけの確認

    def test_keepalive_only_layout_disabled_task_is_fail(self):
        env = self.keepalive_only_env(keepalive_state="Disabled", keepalive_loops=0, keepalive_children=0)
        code, check = win_tasks(env)
        self.assertEqual((code, check["level"]), (2, FAIL))
        self.assertIn("無効", check["message"])

    def test_keepalive_only_layout_running_without_loop_is_fail(self):
        env = self.keepalive_only_env(keepalive_loops=0, keepalive_children=0)
        code, check = win_tasks(env)
        self.assertEqual((code, check["level"]), (2, FAIL))
        self.assertIn("ループが無い", check["message"])
        self.assertIn("5 分ごとのトリガー", check["message"])

    def test_keepalive_only_layout_missing_child_is_warn(self):
        env = self.keepalive_only_env(keepalive_children=0)
        code, check = win_tasks(env)
        self.assertEqual((code, check["level"]), (1, WARN))
        self.assertIn("wsl.exe が無い", check["message"])

    def test_keepalive_only_layout_unreadable_probe_is_unknown(self):
        env = self.keepalive_only_env()
        env.force["-EncodedCommand"] = Proc(1, b"", b"")
        code, check = win_tasks(env)
        self.assertEqual((code, check["level"]), (1, UNKNOWN))
        env.force["-EncodedCommand"] = Proc(0, b"garbage\n")  # 想定外の出力
        code, check = win_tasks(env)
        self.assertEqual((code, check["level"]), (1, UNKNOWN))

    def test_keepalive_task_missing_is_fail_in_both_layouts(self):
        for watchdog in (True, False):
            with self.subTest(watchdog=watchdog):
                env = fakes.FakeEnv()
                env.keepalive_task, env.watchdog_task = False, watchdog
                code, check = win_tasks(env)
                self.assertEqual((code, check["level"]), (2, FAIL))
                self.assertIn("Keepalive タスクが未登録", check["message"])

    def test_windows_unreachable_is_unknown_for_win_tasks(self):
        env = self.keepalive_only_env()
        env.win_ssh_ok = False
        code, check = win_tasks(env)
        self.assertEqual(check["level"], UNKNOWN)

    def test_keepalive_only_output_has_no_process_ids_or_command_lines(self):
        env = self.keepalive_only_env(keepalive_last_exit={"age_s": 3000, "code": "1", "elapsed_s": 588})
        _, text = run_health(env, ["--only", "win.tasks", "--json"])
        lowered = text.lower()
        for word in ("pid", "commandline", "keepalive-loop.ps1", "userprofile", "-d ubuntu"):
            self.assertNotIn(word, lowered)
        _, text = run_health(env, ["--only", "win.tasks"])
        self.assertNotIn("pid", text.lower())

    def test_full_run_on_keepalive_only_layout_has_no_watchdog_warning(self):
        env = self.keepalive_only_env()
        env.lanes.update({"obs_blocked": 0, "bf_blocked": 0, "failing": 0})
        code, text = run_health(env)
        self.assertEqual(code, 0, text)
        self.assertIn("[OK     ] Keepalive タスクとループ（Watchdog なし）", text)
        self.assertNotIn("Watchdog タスクが未登録", text)

    def test_keepalive_only_layout_sends_only_read_only_commands(self):
        env = self.keepalive_only_env(keepalive_state="Ready", keepalive_loops=0, keepalive_children=0)
        env.wsl_running = False
        run_health(env)
        for host, command, stdin in env.calls:
            self.assertFalse(fakes.is_mutating(command), command)
            self.assertNotIn("Start-ScheduledTask", command)
            self.assertIsNone(stdin)


def turns_check(env: fakes.FakeEnv, argv=None):
    """collector.turns だけを実行し、(終了コード, 判定の辞書) を返す。"""
    code, text = run_health(env, ["--only", "collector.turns", "--json"] + list(argv or []))
    doc = json.loads(text)
    assert len(doc["checks"]) == 1, text
    return code, doc["checks"][0]


def all_failing(minutes: int, step: int = 3) -> list[tuple[int, str]]:
    """直近 minutes 分、step 分おきにすべて失敗した turn（FakeEnv.turns の形。何秒前かと区分）。"""
    return [(m * 60, "F") for m in range(0, minutes + 1, step)]


class CollectorTurnsRunTests(unittest.TestCase):
    """診断の実行。2026-11-21 の 07PC のように、unit は active でラウンドも回るが turn が全部失敗する状況。"""

    def test_normal_operation_is_ok(self):
        code, check = turns_check(fakes.FakeEnv())
        self.assertEqual((code, check["level"]), (0, OK))
        self.assertEqual(check["key"], "collector.turns")
        self.assertEqual(check["facts"]["failed_since_success"], 0)
        self.assertEqual(check["next"], [])

    def test_active_unit_with_rounds_but_every_turn_failing_is_fail(self):
        env = fakes.FakeEnv()
        env.turns = all_failing(70)
        env.collector_started_age_s = 80 * 60
        env.lanes.update({"obs_blocked": 0, "bf_blocked": 0, "failing": 16})
        code, text = run_health(env, ["--only", "collector"])
        self.assertEqual(code, 2, text)
        # 従来の判定（unit が active で、直近のラウンドがある）は OK のまま。今回の新しい項目だけが FAIL
        self.assertIn("[OK     ] collector の最新ラウンド", text)
        self.assertIn("[FAIL   ] collector の turn の成否（Slack を読めているか）", text)
        self.assertIn("失敗が続くレーン 16 件", text)
        self.assertIn("systemctl show -p ActiveEnterTimestamp,NRestarts slacklogger-k22-public-collector", text)
        self.assertIn("失敗の区分は journal の turn_failed の行で確認", text)
        self.assertIn("--since=-3h -o cat | grep turn_failed | sort | uniq -c'", text)

    def test_failing_for_half_an_hour_is_warn_and_recovery_is_ok(self):
        env = fakes.FakeEnv()
        env.turns = all_failing(40)
        env.collector_started_age_s = 45 * 60
        code, check = turns_check(env)
        self.assertEqual((code, check["level"]), (1, WARN))
        env.turns = [(60, "S")] + all_failing(100)[1:]   # 1 分前に成功
        code, check = turns_check(env)
        self.assertEqual((code, check["level"]), (0, OK))

    def test_journal_unreadable_is_unknown(self):
        env = fakes.FakeEnv()
        env.turns = None
        code, check = turns_check(env)
        self.assertEqual((code, check["level"]), (1, UNKNOWN))
        self.assertIn("読めない", check["message"])

    def test_no_turn_records_is_unknown_unless_just_started(self):
        env = fakes.FakeEnv()
        env.turns = []
        self.assertEqual(turns_check(env)[1]["level"], UNKNOWN)
        env.collector_started_age_s = 300
        self.assertEqual(turns_check(env)[1]["level"], OK)

    def test_stopped_collector_is_unknown_here_and_fail_in_the_round_check(self):
        env = fakes.FakeEnv()
        env.active[COLLECTOR] = False
        code, text = run_health(env, ["--only", "collector"])
        self.assertIn("[FAIL   ] collector の最新ラウンド", text)
        self.assertIn("[UNKNOWN] collector の turn の成否", text)

    def test_wsl_stopped_is_unknown(self):
        env = fakes.FakeEnv()
        env.wsl_running = False
        code, text = run_health(env, ["--only", "collector.turns"])
        self.assertIn("[UNKNOWN] collector の turn の成否", text)
        self.assertIn("WSL 停止中のため未確認", text)

    def test_uses_the_wsl_clock_not_the_local_clock(self):
        # 20 分の失敗は OK。NixOS の時計が 1 時間進んでいても、WSL の時刻で判定する
        env = fakes.FakeEnv()
        env.turns = all_failing(20)
        env.collector_started_age_s = 25 * 60
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            H.main(["--only", "collector.turns", "--json"], runner=env, http_get=lambda url: "200",
                   now=lambda: env.now() + 3600, backup_mtime=lambda: None)
        self.assertEqual(json.loads(out.getvalue())["checks"][0]["level"], OK)

    def test_next_commands_use_the_given_wsl_host(self):
        env = fakes.FakeEnv(win_host="pc07", wsl_host="slacklogger07-wsl")
        env.turns = all_failing(70)
        env.collector_started_age_s = 80 * 60
        code, check = turns_check(env, ["--win-host", "pc07", "--wsl-host", "slacklogger07-wsl"])
        self.assertEqual(check["level"], FAIL)
        self.assertTrue(check["next"][0].startswith("ssh slacklogger07-wsl 'systemctl show"), check["next"])

    def test_json_facts_have_numbers_only(self):
        env = fakes.FakeEnv()
        env.turns = all_failing(40)
        env.collector_started_age_s = 45 * 60
        _, check = turns_check(env)
        for key, value in check["facts"].items():
            self.assertIsInstance(value, (int, bool, type(None)), key)

    def test_check_is_registered_after_the_round_check(self):
        keys = [key for key, _ in H.CHECKS]
        self.assertEqual(keys[keys.index("collector.round") + 1], "collector.turns")

    def test_snapshot_sends_only_read_only_commands(self):
        env = fakes.FakeEnv()
        run_health(env, ["--only", "collector.turns"])
        for host, command, stdin in env.calls:
            self.assertFalse(fakes.is_mutating(command), command)
            self.assertIsNone(stdin)


def blocked_env(obs=2, bf=164, failing=1, lag_days=9.9, reasons=None) -> fakes.FakeEnv:
    """観測 blocked と補完 blocked を持つ状態（172 レーン）。"""
    env = fakes.FakeEnv()
    env.lanes.update({"obs_blocked": obs, "bf_blocked": bf, "failing": failing, "total": 172})
    env.obs_reasons = reasons if reasons is not None else ({"store_uncertain": (obs, lag_days)} if obs else {})
    env.lag.update({"n": 172, "max_days": lag_days, "over7d": obs if lag_days > 7 else 0,
                    "over30d": obs if lag_days > 30 else 0, "days_to_90": 90 - lag_days})
    env.sched.update({"stale_cutoff": 0})
    return env


def check_of(env: fakes.FakeEnv, key: str, argv=None):
    code, text = run_health(env, ["--only", key, "--json"] + list(argv or []))
    doc = json.loads(text)
    assert len(doc["checks"]) == 1, text
    return code, doc["checks"][0]


class ObservationBlockedRunTests(unittest.TestCase):
    """観測 2 件が store_uncertain で止まり、補完 164 件が blocked の状態（本番で見落とした状況）。"""

    def test_observation_blocked_is_warn_with_reason_counts_and_reissue(self):
        code, check = check_of(blocked_env(), "collector.observation")
        self.assertEqual((code, check["level"]), (1, WARN))
        self.assertIn("観測 blocked 2 件（理由: store_uncertain 2 件）、最大 9.9 日遅れ", check["message"])
        self.assertIn("--reissue-blocked-observation", check["message"])
        self.assertEqual(check["facts"], {"observation_blocked": 2, "reasons": {"store_uncertain": 2},
                                          "max_lag_days": 9.9})
        joined = " ".join(check["next"])
        self.assertIn("recovery-playbook.md §4.7", joined)
        self.assertNotIn("slacklogger_recover.py", joined)    # --retry-blocked の手順は案内しない
        self.assertNotIn("retry-blocked", joined)

    def test_lanes_check_counts_the_two_kinds_separately(self):
        code, check = check_of(blocked_env(), "collector.lanes")
        self.assertEqual(check["level"], WARN)
        self.assertIn("観測 blocked 2 件、補完 blocked 164 件、連続失敗 1 件", check["message"])
        self.assertEqual((check["facts"]["observation_blocked"], check["facts"]["backfill_blocked"]), (2, 164))

    def test_backfill_only_is_warn_with_guidance_and_observation_is_ok(self):
        env = blocked_env(obs=0, bf=164, failing=0, lag_days=2.0)
        _, lanes = check_of(env, "collector.lanes")
        self.assertEqual(lanes["level"], WARN)
        self.assertIn("補完 blocked 164 件", lanes["message"])
        self.assertFalse(any("retry-blocked" in c and "slacklogger_recover.py" in c for c in lanes["next"]))
        self.assertTrue(any("効果の見込みを利用者と確かめてから" in c and "§3.8" in c for c in lanes["next"]), lanes["next"])
        _, obs = check_of(env, "collector.observation")
        self.assertEqual(obs["level"], OK)
        self.assertEqual(obs["next"], [])

    def test_observation_only_does_not_suggest_the_retry_blocked_command(self):
        env = blocked_env(obs=2, bf=0, failing=0)
        _, lanes = check_of(env, "collector.lanes")
        self.assertEqual(lanes["level"], WARN)
        self.assertEqual(lanes["next"], [])

    def test_lag_check_does_not_call_blocked_lanes_waiting(self):
        env = blocked_env()
        env.sched.update({"stale_cutoff": 0, "obs_blocked": 2})
        _, lag = check_of(env, "collector.lag")
        self.assertEqual(lag["level"], WARN)
        self.assertIn("観測 blocked 2 件", lag["message"])
        self.assertNotIn("待つ", lag["message"])
        self.assertEqual(lag["facts"]["observation_blocked"], 2)
        self.assertEqual(lag["facts"]["stale_cutoff"], 0)

    def test_lag_check_keeps_the_waiting_wording_for_waiting_lanes(self):
        env = fakes.FakeEnv()
        env.lanes.update({"obs_blocked": 0, "bf_blocked": 0, "failing": 0})
        env.sched.update({"stale_cutoff": 2})
        _, lag = check_of(env, "collector.lag")
        self.assertEqual(lag["level"], WARN)
        self.assertIn("古い cutoff のまま待つレーン 2 件", lag["message"])
        self.assertIn("次の周期まで最大 4 時間待つ", lag["message"])

    def test_fail_when_a_blocked_lane_is_over_thirty_days_behind(self):
        code, check = check_of(blocked_env(lag_days=31.0), "collector.observation")
        self.assertEqual((code, check["level"]), (2, FAIL))
        self.assertIn("30 日超", check["message"])

    def test_reasons_unreadable_is_warn_not_ok(self):
        env = blocked_env()
        env.obsblk_rc = "1"
        _, check = check_of(env, "collector.observation")
        self.assertEqual(check["level"], WARN)
        self.assertIn("理由を読めない", check["message"])
        self.assertIsNone(check["facts"]["reasons"])

    def test_lanes_unreadable_is_unknown(self):
        env = blocked_env()
        env.force["bash -c"] = Proc(1, b"", b"")
        _, check = check_of(env, "collector.observation")
        self.assertEqual(check["level"], UNKNOWN)

    def test_expired_admission_is_fail_with_the_admission_first_note(self):
        env = blocked_env()
        env.admission.update({"remaining": 0.0, "expired": 93})
        _, check = check_of(env, "collector.observation")
        self.assertEqual(check["level"], FAIL)
        self.assertIn("許可の更新が先", check["message"])

    def test_unsafe_reason_text_from_the_database_is_not_printed(self):
        env = blocked_env(obs=1, reasons={"postgresql://u:hunter2@h/db": (1, 3.0)})
        _, text = run_health(env, ["--only", "collector.observation"])
        self.assertNotIn("hunter2", text)
        self.assertNotIn("postgresql", text)
        self.assertIn("other 1 件", text)

    def test_output_carries_no_ids_only_reason_codes_and_counts(self):
        import re
        _, text = run_health(blocked_env(), ["--only", "collector", "--json"])
        self.assertIsNone(re.search(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", text))  # UUID の形
        self.assertIsNone(re.search(r"\b[CGDT][A-Z0-9]{8,}\b", text))                                        # Slack の ID の形
        self.assertNotIn("xoxb", text)
        self.assertNotIn("channel_id", text)

    def test_snapshot_sql_counts_waiting_lanes_only_among_unblocked_continuations(self):
        sql = H.WSL_SNAPSHOT_SH
        waiting = ("NOT (t->'observation'->>'blocked')::boolean AND (t->'observation'->>'continuation')::boolean "
                   "AND (t->'observation'->>'cutoff') IS NOT NULL")
        self.assertEqual(sql.count(waiting), 1)
        self.assertIn("count(*) FILTER (WHERE (t->'observation'->>'blocked')::boolean) FROM public_collector_schedule", sql)
        self.assertIn("dbq obsblk <<", sql)
        self.assertIn("state_json->'observation'->>'blocked'", sql)
        for word in ("UPDATE ", "INSERT ", "DELETE ", "DROP ", "ALTER "):
            self.assertNotIn(word, sql)

    def test_check_order_and_snapshot_is_read_only(self):
        keys = [key for key, _ in H.CHECKS]
        self.assertEqual(keys[keys.index("collector.lanes") + 1], "collector.observation")
        env = blocked_env()
        run_health(env, ["--only", "collector"])
        for host, command, stdin in env.calls:
            self.assertFalse(fakes.is_mutating(command), command)

    def test_a_new_observation_block_notifies_even_while_the_backfill_warn_continues(self):
        """collector.lanes は補完 blocked で WARN のまま続く。観測の blocked は別の項目なので、新しく出た時点で通知される。"""
        import slacklogger_notify as N

        def diag(env):
            _, text = run_health(env, ["--json"])
            return N.parse_health(text.encode("utf-8"), 1)

        state, events = N.advance({}, diag(blocked_env(obs=0, bf=164, failing=0, lag_days=2.0)), fakes.NOW)
        self.assertIn("collector.lanes", state["items"])
        state, events = N.advance(state, diag(blocked_env(obs=0, bf=164, failing=0, lag_days=2.0)), fakes.NOW + 900)
        self.assertEqual([e["key"] for e in events if e["key"].startswith("collector.")], [])
        state, events = N.advance(state, diag(blocked_env(obs=2, bf=164, failing=0, lag_days=2.0)), fakes.NOW + 1800)
        keyed = {e["key"]: e["kind"] for e in events}
        self.assertEqual(keyed.get("collector.observation"), "new")
        # lanes は観測 blocked の件数が 0 から 2 に変わったので「変化」。補完 blocked の 164 件は同じ。
        self.assertEqual(keyed.get("collector.lanes"), "changed")


COLLECTOR = "slacklogger-k22-public-collector"


class TurnSnapshotScriptTests(unittest.TestCase):
    """WSL で実行する turn の取り出し（grep | tail | awk）を、合成の journal 行で実際に実行する。"""

    SUMMARY = ("slack-collect-public: round=%d targets=3 enabled_targets=3 turns=%d observed=%d backfills=0 "
               "not_due=0 pending=0 blocked=0 cursor_recovery_held=0 failed=%d clock_paused=false "
               "blocked_lanes_total=0 failed_lanes_total=%d pending_lanes_total=0 "
               "cursor_recovery_held_lanes_total=0 all_backfills_complete=false")

    def pipeline(self) -> str:
        import re
        match = re.search(r"grep 'slack-collect-public: round=' \| tail -n \d+ \| awk '\{.*?\n\}'", H.WSL_SNAPSHOT_SH,
                          re.DOTALL)
        self.assertIsNotNone(match, "turn の取り出しの断片が見つからない")
        return match.group(0)

    def run_pipeline(self, journal: str) -> str:
        import shutil
        import subprocess
        if not (shutil.which("awk") and shutil.which("bash")):
            self.skipTest("awk または bash が無い")
        cp = subprocess.run(["bash", "-c", self.pipeline()], input=journal.encode("utf-8"), capture_output=True,
                            timeout=30, check=False)
        self.assertEqual(cp.returncode, 0, cp.stderr)
        return cp.stdout.decode("utf-8")

    def test_extracts_epoch_and_counts_only(self):
        journal = "\n".join([
            "1795273277.123456 host slacklogger[4242]: " + self.SUMMARY % (5, 1, 1, 0, 0),
            "1795273300.500000 host slacklogger[4242]: " + self.SUMMARY % (6, 1, 0, 1, 7),
            "1795273400.000000 host slacklogger[4242]: slack-import: history channel=C0TESTCHAN0 token=xoxb-synthetic",
            "1795273500.000000 host slacklogger[4242]: slack-collect-public: stopped rounds=6 budget_settled=true",
            "1795273600.000000 host slacklogger[4242]: " + self.SUMMARY % (7, 0, 0, 0, 0),
        ]) + "\n"
        out = self.run_pipeline(journal)
        self.assertEqual(out.splitlines(), ["turn|1795273277|1|1|0|0|0|0|0", "turn|1795273300|1|0|0|0|0|0|1",
                                            "turn|1795273600|0|0|0|0|0|0|0"])
        for secret in ("C0TESTCHAN0", "xoxb", "token", "channel", "failed_lanes_total", "host"):
            self.assertNotIn(secret, out)
        parsed = H.parse_turn_lines(out + "turn.end=1\n")
        self.assertEqual(parsed, [(1795273277, "S"), (1795273300, "F")])  # turn が 0 のラウンドは数えない

    def test_empty_journal_gives_no_lines(self):
        self.assertEqual(self.run_pipeline(""), "")

    def test_keeps_only_the_latest_600_lines(self):
        journal = "".join("%d.0 host x[1]: %s\n" % (1795000000 + i, self.SUMMARY % (i, 1, 1, 0, 0)) for i in range(650))
        lines = self.run_pipeline(journal).splitlines()
        self.assertEqual(len(lines), 600)
        self.assertTrue(lines[-1].startswith("turn|%d|" % (1795000000 + 649)))

    def test_script_reads_without_changing_anything(self):
        import re
        self.assertIn("--since '-3 hours'", H.WSL_SNAPSHOT_SH)
        self.assertIn("systemctl show -p ActiveEnterTimestamp --value --timestamp=unix", H.WSL_SNAPSHOT_SH)
        self.assertIn('echo "turn.end=1"', H.WSL_SNAPSHOT_SH)
        self.assertIsNone(re.search(
            r"systemctl\s+(--user\s+)?(start|stop|restart|reload|enable|disable|kill|reset-failed|daemon-reload)\b",
            H.WSL_SNAPSHOT_SH))


class ConnectionTargetTests(unittest.TestCase):
    """--win-host / --wsl-host で接続先を変える。"""

    WIN, WSL = "pc07", "slacklogger07-wsl"

    def test_default_hosts_are_the_current_aliases(self):
        env = fakes.FakeEnv()
        code, text = run_health(env, ["--only", "win.ssh"])
        self.assertIn("Windows 機（slacklogger-win）への接続", text)
        self.assertEqual({c[0] for c in env.calls}, {"slacklogger-win"})

    def test_explicit_hosts_are_the_only_hosts_contacted(self):
        env = fakes.FakeEnv(win_host=self.WIN, wsl_host=self.WSL)
        env.lanes.update({"obs_blocked": 0, "bf_blocked": 0, "failing": 0})
        code, text = run_health(env, ["--win-host", self.WIN, "--wsl-host", self.WSL])
        self.assertEqual(code, 0, text)
        self.assertEqual({c[0] for c in env.calls}, {self.WIN, self.WSL})
        self.assertIn("Windows 機（pc07）への接続", text)
        self.assertIn("WSL（slacklogger07-wsl）への接続", text)

    def test_hosts_not_passed_means_the_new_hosts_are_not_reached(self):
        env = fakes.FakeEnv(win_host=self.WIN, wsl_host=self.WSL)  # 既定の別名には誰もいない
        code, text = run_health(env, [])
        self.assertIn("[UNKNOWN] Windows 機（slacklogger-win）", text)
        self.assertEqual({c[0] for c in env.calls}, {"slacklogger-win"})

    def test_only_wsl_host_can_be_changed(self):
        env = fakes.FakeEnv(wsl_host=self.WSL)
        code, text = run_health(env, ["--only", "wsl.system", "--wsl-host", self.WSL])
        self.assertEqual({c[0] for c in env.calls}, {"slacklogger-win", self.WSL})
        self.assertIn("[OK     ]", text)

    def test_next_commands_carry_the_host_arguments(self):
        env = fakes.FakeEnv(win_host=self.WIN, wsl_host=self.WSL)
        env.wsl_running = False
        _, text = run_health(env, ["--win-host", self.WIN, "--wsl-host", self.WSL])
        self.assertIn("slacklogger_recover.py --win-host pc07 --wsl-host slacklogger07-wsl --step wsl-start --apply",
                      text)
        self.assertNotIn("slacklogger_recover.py --step", text)  # 引数の無い提案が残らない

    def test_next_commands_carry_only_the_changed_host(self):
        env = fakes.FakeEnv(wsl_host=self.WSL)
        env.wsl_running = False
        _, text = run_health(env, ["--wsl-host", self.WSL])
        self.assertIn("slacklogger_recover.py --wsl-host slacklogger07-wsl --step wsl-start", text)
        self.assertNotIn("--win-host", text)

    def test_next_commands_stay_unchanged_for_default_hosts(self):
        env = fakes.FakeEnv()
        env.wsl_running = False
        _, text = run_health(env)
        self.assertIn("python3 -B scripts/ops/slacklogger_recover.py --step wsl-start --apply", text)
        self.assertNotIn("--win-host", text)
        self.assertNotIn("--wsl-host", text)

    def test_ssh_suggestions_use_the_given_wsl_host(self):
        env = fakes.FakeEnv(win_host=self.WIN, wsl_host=self.WSL)
        env.c_free = 1_000_000_000  # 下限未満で、df の確認コマンドが提案される
        _, text = run_health(env, ["--only", "wsl.capacity", "--win-host", self.WIN, "--wsl-host", self.WSL])
        self.assertIn("ssh slacklogger07-wsl 'df -B1 /mnt/c", text)
        self.assertNotIn("ssh slacklogger-wsl", text)

    def test_unsafe_host_names_are_rejected(self):
        for bad in ("-oProxyCommand=touch", "-v", "-F", "--help", "a b", "a;b", "", "$(id)", "host\nname", "host\n",
                    "a" * 129):
            for flag in ("--win-host", "--wsl-host"):
                with self.subTest(flag=flag, bad=bad):
                    env = fakes.FakeEnv()
                    err = io.StringIO()
                    with contextlib.redirect_stderr(err), self.assertRaises(SystemExit) as cm:
                        run_health(env, ["--only", "win.ssh", "%s=%s" % (flag, bad)])  # = の形で host_arg を直接通す
                    self.assertEqual(cm.exception.code, 2)
                    self.assertEqual(env.calls, [])  # 接続を試みる前に拒否する

    def test_ssh_config_style_aliases_are_accepted(self):
        for good in ("pc07", "slacklogger07-wsl", "slacklogger06-win", "user@host.example", "a_b.c-d"):
            with self.subTest(good=good):
                self.assertEqual(host_arg(good), good)

    def test_with_host_args_only_touches_ops_scripts(self):
        opts = H.Options(win_host="pc07", wsl_host="slacklogger07-wsl")
        self.assertEqual(H.with_host_args("ssh pc07 'true'", opts), "ssh pc07 'true'")
        self.assertEqual(
            H.with_host_args("python3 -B scripts/ops/slacklogger_health.py --only wsl.user   # 確認", opts),
            "python3 -B scripts/ops/slacklogger_health.py --win-host pc07 --wsl-host slacklogger07-wsl "
            "--only wsl.user   # 確認")


class NotificationVolumeTests(unittest.TestCase):
    """本番に近い状態（観測 2・補完 164 の blocked、ダンプ 19 日、通常のラウンドの揺れ）を 15 分ごとに 3 日診断して通知する。"""

    def three_days(self, env, **kw):
        import collections
        import slacklogger_notify as N
        state, counts = {}, collections.Counter()
        for i in range(3 * 24 * 4):
            env.collector_epoch = int(env.now()) - 60 - (i % 17) * 120    # 最新ラウンドからの経過は 1〜34 分で揺れる
            _, text = run_health(env, ["--json"], backup_age_s=19 * 86400 + i * 900, **kw)
            run = N.parse_health(text.encode("utf-8"), 1)
            self.assertTrue(run.usable)
            state, events = N.advance(state, run, env.now(), heartbeat_hour=9)
            for ev in events:
                counts[(ev["kind"], ev.get("key"))] += 1
            env.sleep(900)
        return counts

    def test_each_persistent_warn_is_notified_once_and_the_round_check_stays_quiet(self):
        counts = self.three_days(blocked_env())
        self.assertEqual(counts[("heartbeat", None)], 3)
        notified = {k: v for k, v in counts.items() if k[0] != "heartbeat"}
        self.assertTrue(notified, "最初の新規は通知される")
        for (kind, key), n in notified.items():
            self.assertEqual((kind, n), ("new", 1), "%s %s が %d 回" % (kind, key, n))
        keys = {key for _, key in notified}
        self.assertNotIn("collector.round", keys)   # 旧閾値（600 秒）では、この揺れだけで new/recover が繰り返された
        self.assertIn("collector.lanes", keys)
        self.assertIn("backup.age", keys)


class DirectoryFreshnessTests(unittest.TestCase):
    """利用者登録（directory）の鮮度。周期 6 時間・有効 96 時間。正常時の残りは 90〜96 時間。"""

    def test_levels_at_the_boundaries(self):
        cases = [
            (96.0, OK), (94.3, OK), (90.0, OK), (72.1, OK),
            (72.0, WARN), (48.0, WARN), (24.1, WARN),
            (24.0, FAIL), (1.0, FAIL), (0.0, FAIL), (-3.0, FAIL),
        ]
        for remaining, level in cases:
            with self.subTest(remaining=remaining):
                self.assertEqual(H.directory_level(1, 0, remaining, 162, 0, remaining)[0], level)

    def test_account_remaining_alone_decides_when_it_is_the_lowest(self):
        self.assertEqual(H.directory_level(1, 0, 94.3, 162, 0, 60.0)[0], WARN)
        self.assertEqual(H.directory_level(1, 0, 20.0, 162, 0, 94.3)[0], FAIL)

    def test_expired_rows_and_empty_tables_fail(self):
        self.assertEqual(H.directory_level(1, 1, 94.3, 162, 0, 94.3)[0], FAIL)     # 状態の期限切れ
        self.assertEqual(H.directory_level(1, 0, 94.3, 162, 3, 94.3)[0], FAIL)     # 利用者の期限切れ
        level, msg = H.directory_level(1, 0, 94.3, 162, 3, -1.0)
        self.assertEqual(level, FAIL)
        self.assertIn("期限切れ", msg)
        self.assertEqual(H.directory_level(0, 0, None, 162, 0, 94.3)[0], FAIL)     # 有効な状態行が無い
        self.assertEqual(H.directory_level(1, 0, 94.3, 0, 0, None)[0], FAIL)       # ログインできる利用者が 0 件
        self.assertEqual(H.directory_level(1, 0, None, 162, 0, None)[0], FAIL)     # 残りを読めない（時刻が無い）
        self.assertEqual(H.directory_level(None, 0, 94.3, 162, 0, 94.3)[0], UNKNOWN)

    def test_messages_show_counts_and_hours_only(self):
        _, msg = H.directory_level(1, 0, 94.34, 162, 0, 94.34)
        self.assertIn("残り最短 94.3 時間", msg)
        self.assertIn("利用者 162 件", msg)
        _, msg = H.directory_level(1, 0, 60.0, 162, 0, 60.0)
        self.assertIn("更新が遅れている可能性（残り 60.0 時間。正常時は 90 時間以上", msg)

    def test_check_reads_the_snapshot_row_and_gives_the_next_steps(self):
        env = fakes.FakeEnv()
        code, check = check_of(env, "db.directory")
        self.assertEqual((code, check["level"]), (0, OK), check["message"])
        self.assertEqual(check["facts"], {"state_rows": 1, "state_expired": 0, "state_min_remaining_h": 94.3,
                                          "eligible_accounts": 162, "accounts_expired": 0,
                                          "accounts_min_remaining_h": 94.3})
        env.directory.update({"state_min": 60.0, "acc_min": 60.0})
        code, check = check_of(env, "db.directory")
        self.assertEqual((code, check["level"]), (1, WARN))
        self.assertTrue(any("--only wsl.user" in c for c in check["next"]))
        env.directory.update({"state_min": 10.0, "acc_min": 10.0})
        code, check = check_of(env, "db.directory")
        self.assertEqual((code, check["level"]), (2, FAIL))
        env.directory.update({"state_expired": 1, "acc_expired": 162, "state_min": -2.0, "acc_min": -2.0})
        _, check = check_of(env, "db.directory")
        self.assertEqual(check["level"], FAIL)
        self.assertIn("期限切れ", check["message"])

    def test_unreadable_row_is_unknown_with_the_return_code_only(self):
        env = fakes.FakeEnv()
        env.dir_rc = "1"
        _, check = check_of(env, "db.directory")
        self.assertEqual(check["level"], UNKNOWN)
        self.assertIn("rc=1", check["message"])
        env = fakes.FakeEnv()
        env.wsl_running = False
        _, check = check_of(env, "db.directory")
        self.assertEqual(check["level"], UNKNOWN)
        self.assertIn("WSL 停止中", check["message"])

    def test_is_registered_after_membership(self):
        keys = [key for key, _ in H.CHECKS]
        self.assertEqual(keys[keys.index("db.membership") + 1], "db.directory")
        self.assertEqual(keys[keys.index("db.readonly") + 1], "db.admission")

    def test_snapshot_reads_the_directory_through_the_readonly_connection(self):
        sql = H.WSL_SNAPSHOT_SH
        self.assertIn("dbq dir <<", sql)
        self.assertIn("FROM workspace_directory_state", sql)
        self.assertIn("FROM workspace_directory_accounts", sql)


class AttachmentFetchTests(unittest.TestCase):
    """添付の日次取得（NixOS の slack-attachment-db-refresh）の最後の成功。"""

    BASE = 1_795_000_000
    FINISHED = "%d.100000 host systemd[1012]: Finished SlackLogger attachments: fetch files recorded by the collector (daily)."
    STARTING = "%d.000000 host systemd[1012]: Starting SlackLogger attachments: fetch files recorded by the collector (daily)..."
    FAILED = "%d.200000 host systemd[1012]: Failed to start SlackLogger attachments: fetch files recorded by the collector (daily)."
    NOISE = "%d.300000 host sh[786664]: 2026-11-25 05:19:36,011 INFO item=1 result=ok kind=- attempts=1"

    def test_levels_at_the_boundaries(self):
        day = 86400.0
        cases = [
            (None, FAIL), (3600.0, OK), (1.5 * day, OK), (2.0 * day, OK), (2.0 * day + 1, WARN),
            (3.0 * day, WARN), (4.0 * day, WARN), (4.0 * day + 1, FAIL), (30 * day, FAIL),
        ]
        for age, level in cases:
            with self.subTest(age=age):
                self.assertEqual(H.attachments_level(age, 0, "active")[0], level)

    def test_a_stopped_timer_is_at_least_warn_even_when_the_last_run_was_recent(self):
        level, msg = H.attachments_level(3600.0, 0, "inactive")
        self.assertEqual(level, WARN)
        self.assertIn("timer が inactive", msg)
        self.assertEqual(H.attachments_level(3600.0, 0, None)[0], OK)   # timer の状態を読めないだけでは WARN にしない
        self.assertEqual(H.attachments_level(5 * 86400.0, 0, "inactive")[0], FAIL)

    def test_failures_after_the_last_success_are_counted_in_the_message(self):
        level, msg = H.attachments_level(30 * 3600.0, 2, "active")
        self.assertEqual(level, OK)
        self.assertIn("その後の失敗 2 回", msg)
        level, msg = H.attachments_level(3.5 * 86400, 3, "active")
        self.assertEqual(level, WARN)
        self.assertIn("その後の失敗 3 回", msg)

    def test_parse_counts_finished_and_failed_runs_from_systemd_lines_only(self):
        b = self.BASE
        text = "\n".join([
            self.STARTING % (b + 1000), self.NOISE % (b + 1001), self.FINISHED % (b + 1100),
            self.STARTING % (b + 90000), self.FAILED % (b + 90010),
            self.STARTING % (b + 176000), self.FAILED % (b + 176010),
            "-- some other line --",
        ])
        info = H.parse_attachment_journal(text)
        self.assertEqual(info["last_ok"], b + 1100)
        self.assertEqual(info["last_fail"], b + 176010)
        self.assertEqual(info["fail_after_ok"], 2)
        self.assertEqual((info["ok_runs"], info["failed_runs"]), (1, 2))
        later = H.parse_attachment_journal("\n".join([self.FAILED % (b + 10), self.FINISHED % (b + 20),
                                                      self.FAILED % (b + 30)]))
        self.assertEqual((later["last_ok"], later["fail_after_ok"]), (b + 20, 1))
        empty = H.parse_attachment_journal("-- No entries --\n")
        self.assertEqual((empty["last_ok"], empty["fail_after_ok"], empty["ok_runs"]), (None, 0, 0))

    def test_application_lines_are_never_taken_as_a_result(self):
        line = "%d.1 host sh[1]: Finished the whole queue; Failed to start nothing" % (self.BASE + 500)
        info = H.parse_attachment_journal(line)
        self.assertEqual((info["last_ok"], info["failed_runs"]), (None, 0))

    def test_read_runs_uses_read_only_commands_and_sanitises_the_timer_state(self):
        calls = []

        class CP:
            def __init__(self, rc, out):
                self.returncode, self.stdout = rc, out

        def fake_run(cmd, **kwargs):
            calls.append(cmd)
            if cmd[0] == "journalctl":
                return CP(0, (self.FINISHED % (self.BASE + 5000)).encode("utf-8"))
            return CP(0, b"active\n")

        info = H.read_attachment_runs(fake_run)
        self.assertEqual((info["last_ok"], info["timer"]), (self.BASE + 5000, "active"))
        self.assertEqual([c[0] for c in calls], ["journalctl", "systemctl"])
        self.assertEqual(calls[0][:3], ["journalctl", "--user", "-u"])
        self.assertEqual(calls[1][:3], ["systemctl", "--user", "is-active"])
        for cmd in calls:
            self.assertFalse(any(word in cmd for word in ("start", "restart", "stop", "enable", "disable")), cmd)

        def weird_timer(cmd, **kwargs):
            return CP(0, (self.FINISHED % (self.BASE + 1)).encode() if cmd[0] == "journalctl" else b"act ive; rm -rf\n")
        self.assertEqual(H.read_attachment_runs(weird_timer)["timer"], "unknown")

    def test_read_runs_returns_none_when_the_journal_cannot_be_read(self):
        class CP:
            returncode, stdout = 1, b""

        self.assertIsNone(H.read_attachment_runs(lambda cmd, **kw: CP()))

        def boom(cmd, **kw):
            raise OSError("no journalctl")
        self.assertIsNone(H.read_attachment_runs(boom))

        def slow(cmd, **kw):
            import subprocess
            raise subprocess.TimeoutExpired(cmd, 30)
        self.assertIsNone(H.read_attachment_runs(slow))

    def test_check_uses_the_injected_record_and_never_connects(self):
        env = fakes.FakeEnv()
        code, text = run_health(env, ["--only", "attachments.fetch", "--json"])
        check = json.loads(text)["checks"][0]
        self.assertEqual((code, check["level"]), (0, OK), check["message"])
        self.assertEqual(check["facts"]["last_ok_age_h"], 5.0)
        self.assertEqual(env.calls, [])  # WSL にも Windows にも接続しない
        code, text = run_health(env, ["--only", "attachments.fetch", "--json"], attach=attach_info(env, 3 * 86400.0, 2))
        check = json.loads(text)["checks"][0]
        self.assertEqual((code, check["level"]), (1, WARN))
        self.assertIn("3.0 日", check["message"])
        self.assertTrue(any("systemctl --user status" in c for c in check["next"]))
        code, text = run_health(env, ["--only", "attachments.fetch", "--json"], attach=attach_info(env, 5 * 86400.0))
        self.assertEqual((code, json.loads(text)["checks"][0]["level"]), (2, FAIL))
        code, text = run_health(env, ["--only", "attachments.fetch", "--json"], attach=attach_info(env, None))
        self.assertEqual((code, json.loads(text)["checks"][0]["level"]), (2, FAIL))
        code, text = run_health(env, ["--only", "attachments.fetch", "--json"], attach=None)
        check = json.loads(text)["checks"][0]
        self.assertEqual((code, check["level"]), (1, UNKNOWN))
        self.assertIn("読めない", check["message"])


class AttachmentLedgerTests(unittest.TestCase):
    """添付の台帳の保留の理由と、読み戻しの古さ（db.attachment_ledger）。"""

    def check(self, env):
        code, text = run_health(env, ["--only", "db.attachment_ledger", "--json"])
        return code, json.loads(text)["checks"][0]

    def test_held_reasons_are_reported_without_a_warning(self):
        code, check = self.check(fakes.FakeEnv())
        self.assertEqual((code, check["level"]), (0, OK), check["message"])
        self.assertEqual(check["facts"]["held_unresolved"], 7300)
        self.assertEqual(check["facts"]["held_not_ready"], 3)
        self.assertIn("現在の版の保留 7343 件（添付の行なし 40、未解決 7300、公開前 3）", check["message"])
        self.assertIn("最も古い読み戻しは 3 日前", check["message"])

    def test_before_the_migration_and_with_an_empty_ledger_it_is_ok(self):
        env = fakes.FakeEnv()
        env.ledger = None
        code, check = self.check(env)
        self.assertEqual((code, check["level"], check["facts"]), (0, OK, {"present": False}))
        env = fakes.FakeEnv()
        env.ledger.update(dict.fromkeys(
            ("published", "no_file_row", "unresolved", "not_ready", "quarantined", "stored_only"), 0),
            verified_days=None)
        code, check = self.check(env)
        self.assertEqual((code, check["level"], check["message"]), (0, OK, "台帳は空"))

    def test_old_or_missing_read_backs_warn(self):
        env = fakes.FakeEnv()
        env.ledger["verified_days"] = 15.0
        self.assertEqual(self.check(env)[1]["level"], OK)
        env.ledger["verified_days"] = 15.2
        code, check = self.check(env)
        self.assertEqual((code, check["level"]), (1, WARN))
        self.assertIn("読み戻しから 15 日を超える行がある", check["message"])
        self.assertTrue(any("copy-verify" in command for command in check["next"]))
        env.ledger.update({"verified_days": 1.0, "unverified": 2})
        code, check = self.check(env)
        self.assertEqual((code, check["level"]), (1, WARN))
        self.assertIn("読み戻しの記録が無い行が 2 件", check["message"])

    def test_a_new_size_that_is_not_stored_warns(self):
        env = fakes.FakeEnv()
        env.ledger["outdated"] = 2
        code, check = self.check(env)
        self.assertEqual((code, check["level"], check["facts"]["new_size_not_stored"]), (1, WARN, 2))
        self.assertIn("大きさが変わり、新しい版を保存していない添付が 2 件", check["message"])
        self.assertTrue(any("slack-attachment-db-refresh" in command for command in check["next"]))
        self.assertFalse(any("copy-verify" in command for command in check["next"]))

    def test_unreadable_counts_are_unknown(self):
        for attribute in ("ledgerp_rc", "ledger_rc"):
            env = fakes.FakeEnv()
            setattr(env, attribute, "1")
            self.assertEqual(self.check(env)[1]["level"], UNKNOWN, attribute)

    def test_the_snapshot_counts_the_ledger_only_when_the_table_exists(self):
        script = H.WSL_SNAPSHOT_SH
        block = script[script.index("ledger=$("):script.index("\nfi\n", script.index("ledger=$(")) + 4]
        for present, ran in (("0", False), ("1", True)):
            stub = ('dbq() { cat >/dev/null; if [ "$1" = ledgerp ]; then echo db.ledgerp.rc=0; '
                    'echo "db.ledgerp|%s"; else echo "ran-$1"; fi; }\n' % present)
            result = subprocess.run(["bash", "-c", stub + block], capture_output=True, text=True, timeout=30)
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertEqual("ran-ledger\n" in result.stdout, ran, result.stdout)
            self.assertIn("db.ledgerp|%s\n" % present, result.stdout)


class AttachmentSyncTests(unittest.TestCase):
    """添付の送り・写し・週次の照合と、NixOS の空き。"""

    def checks(self, env, **options):
        code, text = run_health(env, ["--only", "attachments.", "--json"], **options)
        return code, {check["key"]: check for check in json.loads(text)["checks"]}

    def test_units_that_are_not_installed_yet_are_ok(self):
        env = fakes.FakeEnv()
        absent = {"ok_age_s": None, "timer": "inactive", "installed": False}
        code, checks = self.checks(env, sync=all_synced(env, send=absent, copy=absent, verify=absent))
        self.assertEqual(code, 0)
        for key in ("attachments.send", "attachments.store_copy", "attachments.store_verify"):
            self.assertEqual(checks[key]["message"], "timer は置いていない（添付の反映前）")
        # A unit that ran and then disappeared is not silent.
        code, checks = self.checks(env, sync=all_synced(env, copy={"installed": False, "timer": "inactive"}))
        self.assertEqual((code, checks["attachments.store_copy"]["level"]), (1, WARN))

    def test_levels_follow_the_age_of_the_last_success(self):
        day = 86400.0
        for info_days, warn, fail in ((1.9, 2.0, 4.0), (8.0, 8.0, 15.0)):
            info = {"last_ok": 1000 * day - info_days * day, "last_fail": None, "ran": True,
                    "installed": True, "timer": "active", "failed_runs": 0}
            self.assertEqual(H.attachment_sync_level(info, 1000 * day, warn, fail)[0], OK)
        env = fakes.FakeEnv()
        code, checks = self.checks(env, sync=all_synced(
            env, send={"ok_age_s": 2.5 * day, "failed": 2}, copy={"ok_age_s": 4.5 * day},
            verify={"ok_age_s": 7.5 * day}))
        self.assertEqual(code, 2)
        self.assertEqual([checks[key]["level"] for key in
                          ("attachments.send", "attachments.store_copy", "attachments.store_verify")], [WARN, FAIL, OK])
        self.assertEqual(checks["attachments.send"]["facts"]["failed_runs_14d"], 2)
        self.assertIn("直近 14 日の失敗 2 回", checks["attachments.send"]["message"])
        self.assertTrue(any("journalctl --user" in c for c in checks["attachments.store_copy"]["next"]))

    def test_failures_without_success_and_a_stopped_timer(self):
        env = fakes.FakeEnv()
        code, checks = self.checks(env, sync=all_synced(
            env, send={"ok_age_s": None, "failed": 1}, copy={"ok_age_s": None},
            verify={"timer": "inactive"}))
        self.assertEqual(code, 2)
        self.assertEqual(checks["attachments.send"]["level"], FAIL)
        self.assertEqual((checks["attachments.store_copy"]["level"], checks["attachments.store_copy"]["message"]),
                         (WARN, "成功の記録が無い"))
        self.assertEqual(checks["attachments.store_verify"]["level"], WARN)
        self.assertIn("timer が inactive", checks["attachments.store_verify"]["message"])
        code, checks = self.checks(env, sync=None, disk_gib=None)
        self.assertEqual({checks[key]["level"] for key in
                          ("attachments.send", "attachments.disk")}, {UNKNOWN})

    def test_a_warning_is_notified_once_while_the_age_grows_and_recovery_is_notified(self):
        import slacklogger_notify as N

        def diag(env, **record):
            _, text = run_health(env, ["--json"], sync=all_synced(env, send=record))
            return N.parse_health(text.encode("utf-8"), 1)

        def mine(events):
            return [(e["key"], e["kind"]) for e in events if e["key"].startswith("attachments.")]

        env = fakes.FakeEnv()
        hour = 3600.0
        state, _ = N.advance({}, diag(env, ok_age_s=5 * hour), fakes.NOW)
        state, events = N.advance(state, diag(env, ok_age_s=49 * hour), fakes.NOW + 900)
        self.assertEqual(mine(events), [("attachments.send", "new")])
        for step, hours in enumerate((55, 70, 90), start=2):
            state, events = N.advance(state, diag(env, ok_age_s=hours * hour), fakes.NOW + 900 * step)
            self.assertEqual(mine(events), [], hours)
        state, events = N.advance(state, diag(env, ok_age_s=0.1 * hour), fakes.NOW + 9000)
        self.assertEqual(mine(events), [("attachments.send", "recover")])

    def test_free_space_warns_before_the_fetch_stops(self):
        env = fakes.FakeEnv()
        for gib, level in ((90.0, OK), (60.0, OK), (59.9, WARN), (50.0, WARN), (49.9, FAIL)):
            self.assertEqual(self.checks(env, disk_gib=gib)[1]["attachments.disk"]["level"], level, gib)

    def test_reading_the_units_uses_read_only_commands(self):
        calls, now = [], 1_795_000_000.0
        finished = "%d.1 host systemd[1]: Finished synthetic."
        failed = "%d.1 host systemd[1]: Failed to start synthetic."
        journal = "\n".join([failed % (now - 20 * 86400), finished % (now - 3600), failed % (now - 60)])

        class CP:
            def __init__(self, rc, out):
                self.returncode, self.stdout = rc, out

        def fake_run(cmd, **kwargs):
            calls.append(cmd)
            if cmd[0] == "journalctl":
                return CP(0, journal.encode())
            if cmd[2] == "is-enabled":
                return CP(4, b"not-found\n") if "copy.timer" in cmd[3] else CP(0, b"enabled\n")
            return CP(0, b"active\n")

        runs = H.read_attachment_sync_runs(fake_run, lambda: now)
        send = runs["slacklogger-attachments-send"]
        # The 30-day journal finds the last success; failures are counted for 14 days.
        self.assertEqual((send["last_ok"], send["failed_runs"], send["installed"]), (int(now) - 3600, 1, True))
        self.assertFalse(runs["slacklogger-attachments-copy"]["installed"])
        self.assertTrue(runs["slacklogger-attachments-copy-verify"]["installed"])
        for cmd in calls:
            self.assertIn(cmd[:2], (["journalctl", "--user"], ["systemctl", "--user"]))
            self.assertFalse({"start", "restart", "stop", "enable", "disable"} & set(cmd), cmd)
        self.assertEqual(calls[0][calls[0].index("--since") + 1], "-30days")
        self.assertIsNone(H.read_attachment_sync_runs(lambda cmd, **kw: CP(1, b""), lambda: now))


class ClockSkewTests(unittest.TestCase):
    """WSL と NixOS の時計の差。snapshot の前後で NixOS の時刻を読み、WSL の最初と最後の date で挟む。"""

    T = 1_800_000_000

    def bounds(self, skew, elapsed=0, t_before=0, t_after=0):
        """WSL が skew 秒進んでいる状態。elapsed は WSL での実行秒、t_before/t_after は ssh の接続・終了の所要。"""
        start = self.T + t_before + skew
        end = start + elapsed
        return H.clock_skew_bounds(start, end, self.T, self.T + t_before + elapsed + t_after)

    def test_no_skew_gives_a_range_around_zero(self):
        self.assertEqual(self.bounds(0), (-1.0, 1.0))
        low, high = self.bounds(0, elapsed=40, t_before=2, t_after=1)
        self.assertLessEqual(low, 0)
        self.assertGreaterEqual(high, 0)
        self.assertLess(high - low, 8)  # 実行秒（40）は幅に入らない

    def test_range_shifts_with_the_skew(self):
        low, high = self.bounds(45, elapsed=40, t_before=1, t_after=1)
        self.assertGreater(low, 40)
        self.assertLess(high, 50)
        low, high = self.bounds(-45, elapsed=40, t_before=1, t_after=1)
        self.assertGreater(low, -50)
        self.assertLess(high, -40)

    def test_levels_at_the_boundaries(self):
        cases = [
            (0, OK), (10, OK), (30, OK), (31, OK),      # 範囲の下限が 30 を超えるまでは WARN にしない（1 秒の余裕）
            (32, WARN), (45, WARN), (120, WARN), (300, WARN), (302, FAIL), (3600, FAIL),
            (-31, OK), (-32, WARN), (-302, FAIL),
        ]
        for skew, level in cases:
            with self.subTest(skew=skew):
                self.assertEqual(H.clock_skew_level(self.bounds(skew))[0], level)

    def test_a_slow_script_does_not_cause_a_false_alarm(self):
        for elapsed in (5, 40, 120):
            with self.subTest(elapsed=elapsed):
                self.assertEqual(H.clock_skew_level(self.bounds(0, elapsed=elapsed, t_before=2, t_after=2))[0], OK)

    def test_a_slow_connection_widens_the_range_without_guessing(self):
        # ssh の接続に 40 秒かかった。WSL が 10 秒遅れていても、範囲は 0 をまたぐので判定しない（誤報にしない）。
        low, high = self.bounds(-10, t_before=40)
        self.assertLessEqual(low, 0)
        self.assertGreaterEqual(high, 0)
        self.assertEqual(H.clock_skew_level((low, high))[0], OK)
        # 接続が遅いと、小さなずれは見逃しうる（範囲が広いため）。大きなずれは見える。
        self.assertEqual(H.clock_skew_level(self.bounds(-35, t_before=40))[0], OK)
        self.assertEqual(H.clock_skew_level(self.bounds(-120, t_before=40))[0], WARN)

    def test_unreadable_values_are_unknown(self):
        self.assertIsNone(H.clock_skew_bounds(None, 5.0, 0.0, 1.0))
        self.assertEqual(H.clock_skew_level(None)[0], UNKNOWN)
        self.assertEqual(H.clock_skew_bounds(100.0, None, 100.0, 101.0), (-2.0, 1.0))  # end が無ければ実行秒は 0 とみなす
        # 実行中に WSL の時計が飛んで end - start が NixOS の前後の幅（10 秒）を超えたら、幅に切り詰める
        self.assertEqual(H.clock_skew_bounds(100.0, 200.0, 0.0, 10.0), (99.0, 101.0))

    def test_messages_name_the_direction_and_the_sure_part(self):
        _, msg = H.clock_skew_level(self.bounds(45))
        self.assertIn("WSL の時計が NixOS より少なくとも", msg)
        self.assertIn("進んでいる", msg)
        _, msg = H.clock_skew_level(self.bounds(-45))
        self.assertIn("遅れている", msg)

    def test_check_through_the_runner(self):
        env = fakes.FakeEnv()
        code, check = check_of(env, "wsl.clock")
        self.assertEqual((code, check["level"]), (0, OK), check["message"])
        for skew, level in ((45, WARN), (-45, WARN), (400, FAIL), (-400, FAIL), (5, OK)):
            with self.subTest(skew=skew):
                env = fakes.FakeEnv()
                env.clock_skew_s = skew
                _, check = check_of(env, "wsl.clock")
                self.assertEqual(check["level"], level, check["message"])
        env = fakes.FakeEnv()
        env.snapshot_elapsed_s = 40
        _, check = check_of(env, "wsl.clock")
        self.assertEqual(check["level"], OK, check["message"])   # 実行に 40 秒かかっても誤報にしない
        env.clock_skew_s = 45
        _, check = check_of(env, "wsl.clock")
        self.assertEqual(check["level"], WARN, check["message"])
        self.assertTrue(any("w32tm /query /status" in c for c in check["next"]))
        self.assertFalse(any(("w32tm /resync" in c or "date -s" in c) for c in check["next"]))   # 時刻は変えない

    def test_unavailable_wsl_is_unknown(self):
        env = fakes.FakeEnv()
        env.wsl_running = False
        _, check = check_of(env, "wsl.clock")
        self.assertEqual(check["level"], UNKNOWN)

    def test_snapshot_script_takes_the_first_and_last_date(self):
        lines = H.WSL_SNAPSHOT_SH.strip().splitlines()
        self.assertEqual(lines[1], 'echo "now_epoch=$(date +%s)"')
        self.assertEqual(lines[-1], 'echo "now_epoch_end=$(date +%s)"')


def snapshot_section(name: str) -> str:
    """WSL_SNAPSHOT_SH の「# ---- <name> ここから ----」から「ここまで」までを取り出す。"""
    sql = H.WSL_SNAPSHOT_SH
    a = sql.index("# ---- %s ここから ----" % name)
    b = sql.index("# ---- %s ここまで ----" % name)
    return sql[a:b]


class ReadonlySnapshotScriptTests(unittest.TestCase):
    """WSL で動くスクリプトの DB の部分を、偽の psql と合成の HOME で実行する。"""

    FAKE_PSQL = """#!/bin/sh
printf '%s\\n' "PGSERVICEFILE=$PGSERVICEFILE $*" >> "$FAKE_LOG"
case "$*" in
  *"current_user = 'slacklogger_readonly'"*) [ -n "$FAKE_ROW" ] && printf '%s\\n' "$FAKE_ROW"; exit "${FAKE_RC:-0}";;
esac
printf '0|0|1.0|0|0|0\\n'
"""
    # ledger は、ledgerp が表があると答えたときだけ流す。
    TAGS = ("adm", "lanes", "msync", "mact", "dir", "lag", "sched", "obsblk", "retire", "ledgerp")

    def run_section(self, service: bool, row: str = "t|f|0|on", rc: str = "0"):
        import shutil
        import subprocess
        if not shutil.which("bash"):
            self.skipTest("bash が無い")
        with tempfile.TemporaryDirectory() as tmp:
            home = Path(tmp)
            bin_dir = home / "bin"
            bin_dir.mkdir()
            (bin_dir / "psql").write_text(self.FAKE_PSQL, encoding="utf-8")
            (bin_dir / "psql").chmod(0o755)
            if service:
                conf = home / ".config" / "slacklogger" / "readonly"
                conf.mkdir(parents=True)
                (conf / "pg_service.conf").write_text("[slacklogger_readonly]\n", encoding="utf-8")
            log = home / "psql.log"
            env = {"HOME": str(home), "PATH": "%s:%s" % (bin_dir, os.environ["PATH"]), "FAKE_LOG": str(log),
                   "FAKE_ROW": row, "FAKE_RC": rc}
            cp = subprocess.run(["bash", "-c", snapshot_section("DB")], env=env, capture_output=True, timeout=60,
                                check=False)
            calls = log.read_text(encoding="utf-8").splitlines() if log.exists() else []
            calls = [c for c in calls if c.startswith("PGSERVICEFILE=")]
            return cp.stdout.decode(), calls, str(home)

    def assert_nothing_read(self, out: str):
        kv = parse_kv_lines(out)
        for tag in self.TAGS:
            self.assertEqual(kv.get("db.%s.rc" % tag), "no_readonly", tag)
        self.assertEqual([k for k in parse_db_rows(out) if k != "ro"], [])

    def test_no_writable_connection_is_referenced_anywhere(self):
        sql = H.WSL_SNAPSHOT_SH
        for word in ("DATABASE_URL", "database_url", "public-collector.env", "settings-multi", "owner.database-url",
                     "slacklogger-team-directory 2>/dev/null"):
            self.assertNotIn(word, sql)
        section = snapshot_section("DB")
        # psql を直接呼ぶのは ro_psql の中の 1 か所だけ。
        self.assertEqual(len(re.findall(r"(?<![\w-])psql ", sql)), 1)
        self.assertIn("timeout 40 psql service=slacklogger_readonly ", section)
        for tag in self.TAGS:
            self.assertRegex(section, r"(?:\n|\$\()dbq %s <<'SQL'\n" % tag)

    def test_missing_service_file_reads_nothing_and_never_runs_psql(self):
        out, calls, _ = self.run_section(service=False)
        self.assertEqual(parse_kv_lines(out).get("db.ro.rc"), "missing")
        self.assert_nothing_read(out)
        self.assertEqual(calls, [])

    def test_connection_failure_reads_nothing_more(self):
        out, calls, _ = self.run_section(service=True, row="", rc="2")
        self.assertEqual(parse_kv_lines(out).get("db.ro.rc"), "2")
        self.assert_nothing_read(out)
        self.assertEqual(len(calls), 1)

    def test_another_role_or_an_elevated_role_reads_nothing_more(self):
        for row in ("f|f|0|on", "t|t|0|on"):
            out, calls, _ = self.run_section(service=True, row=row)
            self.assert_nothing_read(out)
            self.assertEqual(len(calls), 1, row)

    def test_readonly_role_runs_every_query_through_the_service_file(self):
        out, calls, home = self.run_section(service=True)
        kv = parse_kv_lines(out)
        self.assertEqual(parse_db_rows(out)["ro"], [["t", "f", "0", "on"]])
        for tag in self.TAGS:
            self.assertEqual(kv.get("db.%s.rc" % tag), "0", tag)
        self.assertEqual(len(calls), 1 + len(self.TAGS))
        for call in calls:
            self.assertIn("PGSERVICEFILE=%s/.config/slacklogger/readonly/pg_service.conf service=slacklogger_readonly "
                          % home, call)


class ReadonlyConnectionCheckTests(unittest.TestCase):
    DB_KEYS = ("db.admission", "db.membership", "db.directory", "collector.lanes", "collector.observation",
               "collector.lag")

    def test_levels(self):
        self.assertEqual(H.readonly_level("0", ["t", "f", "0", "on"])[0], OK)
        for rc, row, word in (("missing", None, "設定が無い"), ("2", None, "読めない"), ("0", None, "読めない"),
                              ("0", ["f", "f", "0", "on"], "slacklogger_readonly でない"),
                              ("0", ["t", "t", "0", "on"], "管理の属性"),
                              ("0", ["t", "f", "3", "on"], "3 件"),
                              ("0", ["t", "f", "0", "off"], "default_transaction_read_only")):
            level, message = H.readonly_level(rc, row)
            self.assertEqual(level, WARN, (rc, row))
            self.assertIn(word, message)

    def test_missing_setting_makes_db_checks_unknown_and_the_connection_check_warn(self):
        env = fakes.FakeEnv()
        env.ro_rc = "missing"
        code, text = run_health(env, ["--json"])
        checks = {c["key"]: c for c in json.loads(text)["checks"]}
        self.assertEqual(code, 1, text)
        self.assertEqual(checks["db.readonly"]["level"], WARN)
        self.assertIn("書ける接続は使わない", checks["db.readonly"]["message"])
        for key in self.DB_KEYS:
            self.assertEqual(checks[key]["level"], UNKNOWN, key)
        self.assertIn("db.readonly を参照", checks["db.admission"]["message"])
        self.assertEqual(checks["collector.round"]["level"], OK)

    def test_wrong_role_reads_nothing(self):
        env = fakes.FakeEnv()
        env.ro_row = "f|f|0|on"
        _, check = check_of(env, "db.admission")
        self.assertEqual(check["level"], UNKNOWN)

    def test_a_write_privilege_is_warn_while_the_values_are_still_read(self):
        env = fakes.FakeEnv()
        env.ro_row = "t|f|1|on"
        _, check = check_of(env, "db.readonly")
        self.assertEqual(check["level"], WARN)
        self.assertEqual(check["facts"]["writable"], 1)
        _, check = check_of(env, "db.admission")
        self.assertEqual(check["level"], OK)

    def test_a_broken_readonly_connection_is_notified(self):
        import slacklogger_notify as N

        def diag(env):
            _, text = run_health(env, ["--json"])
            return N.parse_health(text.encode("utf-8"), 1)

        state, _ = N.advance({}, diag(fakes.FakeEnv()), fakes.NOW)
        env = fakes.FakeEnv()
        env.ro_rc = "2"
        _, events = N.advance(state, diag(env), fakes.NOW + 900)
        self.assertEqual({e["key"]: e["kind"] for e in events}.get("db.readonly"), "new")


class UpdatesLevelTests(unittest.TestCase):
    NOW = fakes.NOW

    def level(self, entries, reboot=False, packages=None, timer="active"):
        return H.updates_level(entries, reboot, packages, timer, self.NOW)

    def entry(self, age_s, count=1, failed=False):
        return (int(self.NOW) - age_s, count, failed)

    def test_normal_run_is_ok_and_counts_the_last_day_and_seven_days(self):
        entries = [self.entry(20 * 86400, 7), self.entry(2 * 86400, 3), self.entry(16 * 3600 + 2, 1),
                   self.entry(16 * 3600, 1)]
        level, message, facts = self.level(entries)
        self.assertEqual(level, OK, message)
        self.assertEqual((facts["last_day_packages"], facts["recent_packages"]), (2, 5))
        self.assertIn("その日のパッケージ 2 件（直近 7 日で 5 件）", message)
        self.assertIn("reboot-required）は無い", message)

    def test_reboot_required_is_warn(self):
        level, message, facts = self.level([self.entry(3600)], reboot=True, packages=2)
        self.assertEqual(level, WARN)
        self.assertIn("reboot-required", message)
        self.assertIn("2 件", message)
        self.assertTrue(facts["reboot_required"])

    def test_errors_and_a_stopped_timer_are_warn(self):
        self.assertEqual(self.level([self.entry(3600, 1, True)])[0], WARN)
        self.assertEqual(self.level([self.entry(8 * 86400, 1, True)])[0], OK)
        self.assertEqual(self.level([self.entry(3600)], timer="inactive")[0], WARN)

    def test_no_record_unreadable_history_and_unreadable_state(self):
        self.assertEqual(self.level([])[0], OK)
        self.assertEqual(self.level(None)[0], UNKNOWN)
        self.assertEqual(self.level(None, reboot=True)[0], WARN)
        self.assertEqual(H.updates_level(None, None, None, None, self.NOW)[0], UNKNOWN)

    def test_parse_needs_the_end_marker(self):
        self.assertIsNone(H.parse_update_lines("upd|10|1|0\n"))
        self.assertEqual(H.parse_update_lines("upd|20|2|1\nupd|10|1|0\nupd|x|1|0\nupd.history=ok\n"),
                         [(10, 1, False), (20, 2, True)])

    def test_check_reads_the_snapshot(self):
        env = fakes.FakeEnv()
        _, check = check_of(env, "wsl.updates")
        self.assertEqual(check["level"], OK, check)
        env.reboot_required, env.reboot_packages = True, 1
        code, check = check_of(env, "wsl.updates")
        self.assertEqual((code, check["level"]), (1, WARN))
        self.assertTrue(any("wsl --terminate Ubuntu-24.04" in c for c in check["next"]))


class UpdatesSnapshotScriptTests(unittest.TestCase):
    """WSL で動く自動更新の部分を、合成の apt の履歴で実行する。"""

    def stanza(self, when: dt.datetime, command: str, body: str) -> str:
        stamp = when.strftime("%Y-%m-%d  %H:%M:%S")
        return "\nStart-Date: %s\nCommandline: %s\n%s\nEnd-Date: %s\n" % (stamp, command, body, stamp)

    def run_section(self, files: dict, reboot_pkgs=None):
        import gzip
        import shutil
        import subprocess
        if not shutil.which("bash"):
            self.skipTest("bash が無い")
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for name, text in files.items():
                if name.endswith(".gz"):
                    (root / name).write_bytes(gzip.compress(text.encode()))
                else:
                    (root / name).write_text(text, encoding="utf-8")
            rr = root / "reboot-required"
            if reboot_pkgs is not None:
                rr.write_text("*** System restart required ***\n", encoding="utf-8")
                (root / "reboot-required.pkgs").write_text(reboot_pkgs, encoding="utf-8")
            env = dict(os.environ, SL_APT_LOG_DIR=str(root), SL_REBOOT_REQUIRED=str(rr))
            cp = subprocess.run(["bash", "-c", snapshot_section("自動更新")], env=env, capture_output=True, timeout=60,
                                check=False)
            return cp.stdout.decode()

    def test_counts_only_unattended_runs_from_both_files(self):
        now = dt.datetime.now().replace(microsecond=0)
        unattended = "/usr/bin/unattended-upgrade"
        old = self.stanza(now - dt.timedelta(days=60), unattended, "Upgrade: a:amd64 (1.0, 1.1)")
        rotated = old + self.stanza(now - dt.timedelta(days=3), unattended,
                                    "Upgrade: b:amd64 (1:0.9-1build1, 1:0.9-1ubuntu0.1), c:amd64 (2, 3)")
        current = (self.stanza(now - dt.timedelta(days=2), "apt-get install -y zzz", "Install: zzz:amd64 (1)")
                   + self.stanza(now - dt.timedelta(hours=5), unattended,
                                 "Install: d:amd64 (1.0, automatic)\nRemove: e:amd64 (0.9)")
                   + self.stanza(now - dt.timedelta(hours=4), unattended,
                                 "Upgrade: f:amd64 (1, 2)\nError: Sub-process /usr/bin/dpkg returned an error code (1)"))
        out = self.run_section({"history.log.1.gz": rotated, "history.log": current})
        entries = H.parse_update_lines(out)
        self.assertEqual([(n, failed) for _, n, failed in entries], [(2, False), (2, False), (1, True)])
        self.assertEqual(parse_kv_lines(out)["upd.reboot"], "no")
        for name in ("a:amd64", "zzz", "unattended"):
            self.assertNotIn(name, out)

    def test_reboot_required_counts_unique_packages(self):
        out = self.run_section({"history.log": ""}, reboot_pkgs="dbus\nlibc6\ndbus\n")
        kv = parse_kv_lines(out)
        self.assertEqual((kv["upd.reboot"], kv["upd.reboot_pkgs"], kv["upd.history"]), ("yes", "2", "ok"))

    def test_missing_history_is_unreadable_not_empty(self):
        self.assertIsNone(H.parse_update_lines(self.run_section({})))


class OsUsersTests(unittest.TestCase):
    """利用者の分離の前は OK。切り替えの後は、利用者・interop・Windows のドライブを見る。"""

    SWITCHED = {"switched": "yes", "mismatch": "", "interop": "disabled", "mnt_c": "700"}

    def check(self, osu, scope="user"):
        env = fakes.FakeEnv()
        env.os_users = dict(osu)
        env.unit_scope = scope
        return check_of(env, "wsl.os_users")[1]

    def test_before_the_switch_is_ok(self):
        check = self.check({"switched": "no"})
        self.assertEqual(check["level"], OK)
        self.assertIn("切り替え前", check["message"])

    def test_system_units_without_the_marker_fail(self):
        self.assertEqual(self.check({"switched": "no"}, "system")["level"], FAIL)

    def test_switched_and_separated_is_ok(self):
        self.assertEqual(self.check(self.SWITCHED, "system")["level"], OK)

    def test_each_problem_fails(self):
        for change, word in (({"mismatch": "k22-postgres trial-web-team"}, "専用の利用者"),
                             ({"interop": "enabled"}, "interop"), ({"mnt_c": "777"}, "/mnt/c"),
                             ({"mnt_c": "750"}, "/mnt/c")):
            check = self.check(dict(self.SWITCHED, **change), "system")
            self.assertEqual(check["level"], FAIL, change)
            self.assertIn(word, check["message"])
        self.assertEqual(self.check(self.SWITCHED, "user")["level"], FAIL)

    def test_missing_lines_are_unknown(self):
        self.assertEqual(self.check({})["level"], UNKNOWN)

    def test_snapshot_reads_system_units_when_their_files_exist(self):
        self.assertIn('if [ -f "/etc/systemd/system/$u.service" ]; then scope=system', H.WSL_SNAPSHOT_SH)
        for user in ("slacklogger_web", "slacklogger_pg", "slacklogger_tunnel"):
            self.assertIn(":%s" % user, H.WSL_SNAPSHOT_SH)


class CustomEmojiCheckTests(unittest.TestCase):
    TITLE = "オリジナルの絵文字の毎日の取得"

    def run_check(self, **changes):
        env = fakes.FakeEnv()
        env.emoji.update(changes)
        code, text = run_health(env, ["--only", "wsl.custom_emoji"])
        return env, code, text

    def test_a_running_timer_with_a_fresh_list_is_ok(self):
        env, code, text = self.run_check()
        self.assertEqual(code, 0, text)
        self.assertIn("一覧の更新は 18 時間前", text)
        self.assertEqual(self.run_check(index_age_s=30 * 3600)[1], 0)
        # 起動し直しの後の unit は、結果が success のまま実行の記録が無い。
        self.assertEqual(self.run_check(result="")[1], 0)

    def test_stopped_failed_and_stale_runs_are_warnings(self):
        for changes, message in (
            ({"timer": "inactive"}, "timer が inactive"),
            ({"enabled": "disabled"}, "enabled でない（disabled"),
            ({"result": "exit-code"}, "取得が失敗（exit-code）"),
            ({"index_age_s": None}, "一覧が無い"),
            ({"index_age_s": 31 * 3600}, "更新から 31 時間"),
        ):
            _, code, text = self.run_check(**changes)
            self.assertEqual(code, 1, text)
            self.assertIn("[WARN", text)
            self.assertIn(message, text)
            self.assertIn("journalctl --user -u slacklogger-custom-emoji.service", text)

    def test_unreadable_state_is_unknown_and_the_probe_prints_no_path(self):
        _, code, text = self.run_check(timer="")
        self.assertIn("[UNKNOWN] " + self.TITLE, text)
        env = fakes.FakeEnv()
        env.wsl_running = False
        self.assertIn("[UNKNOWN] " + self.TITLE, run_health(env, ["--only", "wsl.custom_emoji"])[1])
        self.assertIn('echo "emoji.index_mtime=$(stat -c %Y ', H.WSL_SNAPSHOT_SH)


class DiagnosticsCountTests(unittest.TestCase):
    def test_new_checks_are_registered_once(self):
        keys = [key for key, _ in H.CHECKS]
        self.assertEqual(len(keys), 35)
        self.assertEqual(len(set(keys)), len(keys))
        for key in ("db.readonly", "db.directory", "wsl.clock", "wsl.updates", "attachments.fetch",
                    "wsl.os_users", "wsl.attachment_store", "wsl.custom_emoji",
                    "db.attachment_retirements", "db.attachment_ledger", "attachments.send",
                    "attachments.store_copy", "attachments.store_verify", "attachments.disk"):
            self.assertIn(key, keys)

    def test_healthy_run_reports_every_check_once_and_the_new_ones_are_ok(self):
        env = fakes.FakeEnv()
        env.lanes.update({"obs_blocked": 0, "bf_blocked": 0, "failing": 0})
        code, text = run_health(env, ["--json"])
        doc = json.loads(text)
        self.assertEqual(len(doc["checks"]), 35)
        levels = {c["key"]: c["level"] for c in doc["checks"]}
        for key in ("db.readonly", "db.directory", "wsl.clock", "wsl.updates", "attachments.fetch",
                    "collector.round", "db.attachment_ledger",
                    "attachments.send", "attachments.store_copy", "attachments.store_verify", "attachments.disk"):
            self.assertEqual(levels[key], OK, key)
        self.assertEqual(code, 0, text)


if __name__ == "__main__":
    unittest.main()
