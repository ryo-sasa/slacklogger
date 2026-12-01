"""slacklogger_recover.py の単体テスト（外部接続なし。偽の環境と一時ディレクトリだけを使う）。

実行: python3 -B -m unittest discover -s tests/ops -p 'test_*.py' -v
"""
from __future__ import annotations

import contextlib
import datetime as dt
import io
import json
import os
import shutil
import sys
import tempfile
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import fakes  # noqa: E402  （scripts/ops を sys.path に入れる）
import slacklogger_recover as R  # noqa: E402
from slacklogger_ops_common import (  # noqa: E402
    COLLECTOR_UNIT,
    HOST_WIN,
    HOST_WSL,
    SYSTEM_UNITS,
    USER_UNITS,
    Proc,
    effective_exec_start,
    validate_approval,
)

QUOTE = "その更新で進めて（テスト用の回答）"
ADMISSION_DIR = "/home/slackdev/admission-renew-test/out"


class RecoverTestBase(unittest.TestCase):
    def setUp(self):
        self.state_dir = tempfile.mkdtemp(prefix="slo-recover-test-")
        self.addCleanup(shutil.rmtree, self.state_dir, True)
        self.env = fakes.FakeEnv()

    def run_main(self, argv, env=None):
        env = env or self.env
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = R.main(argv, runner=env, sleep=env.sleep, clock=env.clock,
                          http_get=lambda url: "200", state_dir=self.state_dir)
        return code, out.getvalue()

    def mutating_calls(self):
        return [c for c in self.env.calls if fakes.is_mutating(c[1])]

    def log_records(self):
        path = os.path.join(self.state_dir, "recover.log")
        if not os.path.exists(path):
            return []
        with open(path, encoding="utf-8") as f:
            return [json.loads(line) for line in f if line.strip()]


class ApprovalTests(unittest.TestCase):
    def test_empty_and_placeholder_quotes_are_rejected(self):
        for quote in (None, "", "   ", "承認済み", "はい", "ok", "承認", "短い"):
            with self.subTest(quote=quote):
                ok, _ = validate_approval(quote)
                self.assertFalse(ok)

    def test_real_quote_is_accepted_in_form(self):
        ok, _ = validate_approval(QUOTE)
        self.assertTrue(ok)


class ParserTests(unittest.TestCase):
    def test_effective_exec_start_respects_reset(self):
        text = (
            "# /etc/systemd/system/x.service\n"
            "ExecStart=/a/old --plan p\n"
            "ExecStartPre=/bin/true\n"
            "# /etc/systemd/system/x.service.d/20.conf\n"
            "ExecStart=\n"
            "ExecStart=/a/new --plan p --windows w\n"
        )
        self.assertEqual(effective_exec_start(text), "/a/new --plan p --windows w")
        self.assertIsNone(effective_exec_start("ExecStart=\n"))

    def test_receipt_script_substitutes_dir_without_format_error(self):
        script = R._receipt_script("/home/slackdev/x")
        self.assertIn('cd "/home/slackdev/x"', script)
        self.assertIn("print('receipt=%s'", script)
        self.assertNotIn("__DIR__", script)

    def test_recent_dry_log_check(self):
        env = fakes.FakeEnv()
        with tempfile.TemporaryDirectory() as state:
            env_state = R.Env(runner=env, http_get=lambda u: "200", sleep=env.sleep, clock=env.now,
                              state_dir=state, admission_dir=ADMISSION_DIR)
            self.assertFalse(R.has_recent_dry_ok(env_state))  # ログが無い
            with open(os.path.join(state, "recover.log"), "w", encoding="utf-8") as f:
                f.write(json.dumps({"ts": _iso(env.now() - 3600), "step": "admission-dry", "event": "ok",
                                    "admission_dir": "/other"}) + "\n")  # 別のディレクトリ
                f.write(json.dumps({"ts": _iso(env.now() - 90000), "step": "admission-dry", "event": "ok",
                                    "admission_dir": ADMISSION_DIR}) + "\n")  # 24時間より古い
            self.assertFalse(R.has_recent_dry_ok(env_state))
            with open(os.path.join(state, "recover.log"), "a", encoding="utf-8") as f:
                f.write(json.dumps({"ts": _iso(env.now() - 3600), "step": "admission-dry", "event": "ok",
                                    "admission_dir": ADMISSION_DIR}) + "\n")  # 直近で成功
            self.assertTrue(R.has_recent_dry_ok(env_state))


def _iso(epoch: float) -> str:
    return dt.datetime.fromtimestamp(epoch, fakes.JST).isoformat(timespec="seconds")


class DryRunTests(RecoverTestBase):
    def test_guide_prints_tier3_without_any_call(self):
        code, text = self.run_main(["--guide"])
        self.assertEqual(code, 0)
        self.assertIn("Tier3", text)
        self.assertEqual(self.env.calls, [])

    def test_unknown_step_is_rejected(self):
        code, text = self.run_main(["--step", "drop-database"])
        self.assertEqual(code, 3)
        self.assertEqual(self.env.calls, [])

    def test_tier_flag_must_match_steps(self):
        code, text = self.run_main(["--tier", "2"])  # 手順の指定が無いと Tier1 になるため拒否
        self.assertEqual(code, 3, text)
        code, text = self.run_main(["--tier", "1", "--step", "system-start"])
        self.assertEqual(code, 3, text)
        self.assertEqual(self.env.calls, [])

    def test_tier2_without_approval_is_rejected_before_any_call(self):
        self.env.active[SYSTEM_UNITS[0]] = False
        code, text = self.run_main(["--step", "system-start", "--apply"])
        self.assertEqual(code, 3, text)
        self.assertIn("空", text)
        self.assertEqual(self.env.calls, [])

    def test_tier2_with_placeholder_quote_is_rejected(self):
        code, _ = self.run_main(["--step", "retry-blocked", "--i-have-user-approval", "承認済み"])
        self.assertEqual(code, 3)
        self.assertEqual(self.env.calls, [])

    def test_default_dry_run_is_read_only_and_writes_no_log(self):
        self.env.wsl_running = False
        code, text = self.run_main([])
        self.assertEqual(code, 0, text)
        self.assertIn("dry-run", text)
        self.assertEqual(self.mutating_calls(), [])
        self.assertFalse(os.path.exists(os.path.join(self.state_dir, "recover.log")))

    def test_tier2_dry_run_with_quote_does_not_mutate(self):
        for unit in SYSTEM_UNITS:
            self.env.active[unit] = False
        code, text = self.run_main(["--step", "system-start", "--i-have-user-approval", QUOTE])
        self.assertEqual(code, 0, text)
        self.assertIn("停止中", text)
        self.assertEqual(self.mutating_calls(), [])

    def test_admission_dry_without_dir_is_not_ready_and_apply_exits_4(self):
        self.env.admission["remaining"] = 5.0
        code, text = self.run_main(["--step", "admission-dry", "--i-have-user-approval", QUOTE])
        self.assertEqual(code, 0)
        self.assertIn("--admission-dir が無い", text)
        code, text = self.run_main(["--step", "admission-dry", "--i-have-user-approval", QUOTE, "--apply"])
        self.assertEqual(code, 4, text)
        self.assertEqual(self.mutating_calls(), [])

    def test_admission_dir_with_shell_metacharacters_is_refused(self):
        self.env.admission["remaining"] = 5.0
        code, text = self.run_main(["--step", "admission-dry", "--i-have-user-approval", QUOTE,
                                    "--admission-dir", "/x; rm -rf /", "--apply"])
        self.assertEqual(code, 4, text)
        self.assertIn("形式が不正", text)
        self.assertEqual(self.mutating_calls(), [])

    def test_admission_apply_without_recent_dry_is_refused(self):
        self.env.admission["remaining"] = 5.0
        code, text = self.run_main(["--step", "admission-apply", "--i-have-user-approval", QUOTE,
                                    "--admission-dir", ADMISSION_DIR, "--apply"])
        self.assertEqual(code, 4, text)
        self.assertIn("成功記録が無い", text)
        self.assertEqual(self.mutating_calls(), [])

    def test_retry_blocked_refused_when_admission_expired(self):
        self.env.admission.update({"remaining": 0.0, "expired": 93})
        code, text = self.run_main(["--step", "retry-blocked", "--i-have-user-approval", QUOTE, "--apply"])
        self.assertEqual(code, 4, text)
        self.assertIn("期限切れ", text)
        self.assertEqual(self.mutating_calls(), [])

    def test_system_start_refused_when_capacity_is_below_floor(self):
        for unit in SYSTEM_UNITS:
            self.env.active[unit] = False
        self.env.c_free = 1_000_000_000
        code, text = self.run_main(["--step", "system-start", "--i-have-user-approval", QUOTE, "--apply"])
        self.assertEqual(code, 4, text)
        self.assertEqual(self.mutating_calls(), [])


class Tier1ApplyTests(RecoverTestBase):
    def test_wsl_start_apply_starts_keepalive_and_logs(self):
        self.env.wsl_running = False
        code, text = self.run_main(["--step", "wsl-start", "--apply"])
        self.assertEqual(code, 0, text)
        starts = [c for c in self.env.calls if c[1].startswith("schtasks /run")]
        self.assertEqual(len(starts), 1)
        events = [r["event"] for r in self.log_records()]
        self.assertEqual(events, ["start", "ok"])

    def test_user_units_start_in_order(self):
        for unit in USER_UNITS:
            self.env.active[unit] = False
        code, text = self.run_main(["--step", "user-units", "--apply"])
        self.assertEqual(code, 0, text)
        started = [c[1].split("systemctl --user start ")[1] for c in self.env.calls
                   if "systemctl --user start " in c[1]]
        self.assertEqual(started, [
            "slacklogger-team-directory",
            "slacklogger-team-membership",
            "slacklogger-trial-avatars",
            "slacklogger-trial-web-team",
            "slacklogger-trial-tunnel",
        ])

    def test_system_units_after_the_switch_are_started_by_root_through_windows(self):
        self.env.unit_scope = "system"
        for unit in USER_UNITS[3:]:
            self.env.active[unit] = False
        code, text = self.run_main(["--step", "user-units", "--apply"])
        self.assertEqual(code, 0, text)
        prefix = "wsl -d Ubuntu-24.04 -u root -- systemctl start "
        started = [c[1][len(prefix):] for c in self.env.calls if c[0] == HOST_WIN and c[1].startswith(prefix)]
        self.assertEqual(started, ["slacklogger-trial-web-team", "slacklogger-trial-tunnel"])
        self.assertEqual([c for c in self.env.calls if "systemctl --user" in c[1]], [])
        self.assertTrue(all(self.env.active[u] for u in USER_UNITS))

    def test_user_units_stop_at_first_failure(self):
        for unit in USER_UNITS:
            self.env.active[unit] = False
        self.env.force["systemctl --user start slacklogger-trial-avatars"] = Proc(1)
        code, text = self.run_main(["--step", "user-units", "--apply"])
        self.assertEqual(code, 2, text)
        self.assertIn("avatars の起動に失敗", text)
        started = [c[1] for c in self.env.calls if "systemctl --user start slacklogger-trial-tunnel" in c[1]]
        self.assertEqual(started, [])

    def test_user_units_refused_when_postgres_is_down(self):
        for unit in USER_UNITS:
            self.env.active[unit] = False
        self.env.active[SYSTEM_UNITS[1]] = False
        code, text = self.run_main(["--step", "user-units", "--apply"])
        self.assertEqual(code, 4, text)
        self.assertIn("postgres", text)
        self.assertEqual(self.mutating_calls(), [])

    def test_user_units_refused_when_definition_is_missing(self):
        self.env.active["slacklogger-trial-web-team"] = False
        self.env.unit_file["slacklogger-trial-web-team"] = False
        code, text = self.run_main(["--step", "user-units", "--apply"])
        self.assertEqual(code, 4, text)
        self.assertIn("定義ファイル", text)
        self.assertEqual(self.mutating_calls(), [])

    def test_default_steps_when_all_healthy_do_nothing(self):
        code, text = self.run_main(["--apply"])
        self.assertEqual(code, 0, text)
        self.assertEqual(self.mutating_calls(), [])
        self.assertEqual(self.log_records(), [])


class ConnectionTargetTests(RecoverTestBase):
    """--win-host / --wsl-host を渡すと、その接続先だけに接続する（既定の接続先には触れない）。"""

    WIN, WSL = "pc07", "slacklogger07-wsl"
    ARGS = ["--win-host", WIN, "--wsl-host", WSL]

    def setUp(self):
        super().setUp()
        self.env = fakes.FakeEnv(win_host=self.WIN, wsl_host=self.WSL)

    def hosts(self):
        return {c[0] for c in self.env.calls}

    def test_plan_shows_the_targets_and_uses_only_them(self):
        self.env.wsl_running = False
        code, text = self.run_main(self.ARGS)
        self.assertEqual(code, 0, text)
        self.assertIn("接続先: Windows=pc07、WSL=slacklogger07-wsl", text)
        self.assertEqual(self.hosts(), {self.WIN})  # WSL 停止中は WSL へ接続しない
        self.assertEqual(self.mutating_calls(), [])

    def test_default_plan_shows_the_default_targets(self):
        env = fakes.FakeEnv()
        code, text = self.run_main([], env=env)
        self.assertIn("接続先: Windows=slacklogger-win、WSL=slacklogger-wsl", text)
        self.assertEqual({c[0] for c in env.calls}, {HOST_WIN, HOST_WSL})

    def test_user_units_apply_goes_only_to_the_given_wsl_host(self):
        for unit in USER_UNITS[3:]:
            self.env.active[unit] = False
        code, text = self.run_main(self.ARGS + ["--step", "user-units", "--apply"])
        self.assertEqual(code, 0, text)
        self.assertEqual(self.hosts(), {self.WIN, self.WSL})
        self.assertTrue(all(self.env.active[u] for u in USER_UNITS))
        self.assertEqual({r["wsl_host"] for r in self.log_records()}, {self.WSL})

    def test_wsl_start_apply_runs_the_keepalive_on_the_given_windows_host(self):
        self.env.wsl_running = False
        code, text = self.run_main(self.ARGS + ["--step", "wsl-start", "--apply"])
        self.assertEqual(code, 0, text)
        runs = [c for c in self.env.calls if c[1].startswith("schtasks /run")]
        self.assertEqual([c[0] for c in runs], [self.WIN])
        self.assertEqual(self.hosts() - {self.WIN, self.WSL}, set())

    def test_system_start_apply_uses_the_given_windows_host_for_root_commands(self):
        for unit in SYSTEM_UNITS:
            self.env.active[unit] = False
        code, text = self.run_main(self.ARGS + ["--step", "system-start", "--i-have-user-approval", QUOTE, "--apply"])
        self.assertEqual(code, 0, text)
        starts = [c for c in self.env.calls if "systemctl start " in c[1] and c[0] == self.WIN]
        self.assertEqual(len(starts), len(SYSTEM_UNITS))
        self.assertEqual(self.hosts() - {self.WIN, self.WSL}, set())

    def test_default_hosts_are_not_contacted_when_other_hosts_are_given(self):
        env = fakes.FakeEnv()  # 既定の別名（本番）に居る偽の環境
        code, text = self.run_main(self.ARGS + ["--step", "user-units"], env=env)
        self.assertEqual(code, 0, text)
        self.assertEqual({c[0] for c in env.calls}, {self.WIN})  # 届かないので WIN で止まる。HOST_WIN には行かない
        self.assertNotIn(HOST_WSL, {c[0] for c in env.calls})

    def test_unsafe_host_names_are_rejected_before_any_call(self):
        for bad in ("-oProxyCommand=touch", "-v", "a b", "x;y"):
            for flag in ("--win-host", "--wsl-host"):
                with self.subTest(flag=flag, bad=bad):
                    err = io.StringIO()
                    with contextlib.redirect_stderr(err), self.assertRaises(SystemExit) as cm:
                        self.run_main(["%s=%s" % (flag, bad), "--step", "user-units", "--apply"])
                    self.assertEqual(cm.exception.code, 2)
                    self.assertEqual(self.env.calls, [])


class RetryBlockedPlanTests(RecoverTestBase):
    """retry-blocked の計画は、戻る見込みのある blocked があるときだけ「必要」と出す。

    観測の store_uncertain は --retry-blocked では戻らない。補完の blocked は 10-30 の試行で効かなかった。
    """

    def setup_lanes(self, obs, bf, reasons=None, failing=0):
        self.env.lanes.update({"obs_blocked": obs, "bf_blocked": bf, "failing": failing, "total": 172})
        self.env.obs_reasons = reasons if reasons is not None else (
            {"store_uncertain": (obs, 9.9)} if obs else {})

    def plan(self, apply=False):
        argv = ["--tier", "2", "--step", "retry-blocked", "--i-have-user-approval", QUOTE]
        code, text = self.run_main(argv + (["--apply"] if apply else []))
        line = next(ln for ln in text.splitlines() if ln.startswith("[Tier2] retry-blocked"))
        return code, text, line

    def drop_in_runs(self):
        return [c for c in self.env.calls if c[1].startswith("wsl -d Ubuntu-24.04 -u root -- install")]

    def test_observation_store_uncertain_only_is_not_needed_and_never_runs(self):
        self.setup_lanes(2, 0)
        code, text, line = self.plan(apply=True)
        self.assertEqual(code, 0, text)
        self.assertIn("必要: いいえ", line)
        self.assertIn("観測の blocked 2 件はすべて store_uncertain", line)
        self.assertIn("--retry-blocked では戻らない", line)
        self.assertIn("docs/ops/recovery-playbook.md §4.7", line)
        self.assertEqual(self.mutating_calls(), [])
        self.assertEqual(self.log_records(), [])

    def test_observation_store_uncertain_with_backfill_is_not_needed_and_points_to_the_checks(self):
        # 本番の状況: 観測 2 件が store_uncertain、補完 164 件
        self.setup_lanes(2, 164, failing=1)
        code, text, line = self.plan()
        self.assertEqual(code, 0, text)
        self.assertIn("必要: いいえ", line)
        self.assertNotIn("必要: はい", line)
        self.assertIn("補完の blocked 164 件", line)
        self.assertIn("効果の見込みを利用者と確かめる", line)
        self.assertIn("§3.8", line)
        self.assertIn("§4.6", line)
        self.assertIn("観測の store_uncertain 2 件は --retry-blocked では戻らない", line)
        self.assertIn("§4.7", line)
        self.assertEqual(self.mutating_calls(), [])

    def test_backfill_only_is_not_needed_but_runs_when_the_step_is_given(self):
        self.setup_lanes(0, 164)
        code, text, line = self.plan()
        self.assertIn("必要: いいえ", line)
        self.assertIn("実行可能: はい", line)
        self.assertNotIn("§4.7", line)    # 観測の blocked が無いので、取り直しの案内は出さない
        self.assertEqual(self.mutating_calls(), [])
        # --step で指定して承認を渡せば、従来どおり実行する（期限切れ後の復旧: admission-renewal-runbook §6）
        self.env = fakes.FakeEnv()
        self.setup_lanes(0, 164)
        code, text, line = self.plan(apply=True)
        self.assertEqual(code, 0, text)
        self.assertIn("完了: retry-blocked", text)
        self.assertEqual(len(self.drop_in_runs()), 1)
        self.assertFalse(self.env.dropin_exists)
        self.assertEqual([r["event"] for r in self.log_records()], ["start", "ok"])

    def test_observation_with_another_reason_is_needed_and_runs(self):
        self.setup_lanes(1, 164, reasons={"source_failure": (1, 3.0)})
        code, text, line = self.plan(apply=True)
        self.assertEqual(code, 0, text)
        self.assertIn("必要: はい", line)
        self.assertIn("blocked 165 件（観測 1、補完 164。", line)
        self.assertEqual(len(self.drop_in_runs()), 1)

    def test_mixed_observation_reasons_are_needed_and_mention_store_uncertain(self):
        self.setup_lanes(3, 0, reasons={"store_uncertain": (2, 9.9), "source_failure": (1, 3.0)})
        _, text, line = self.plan()
        self.assertIn("必要: はい", line)
        self.assertIn("観測の store_uncertain 2 件は --retry-blocked では戻らない", line)

    def test_unreadable_reasons_keep_the_existing_needed_and_say_so(self):
        self.setup_lanes(2, 0)
        self.env.obsblk_rc = "1"
        _, text, line = self.plan()
        self.assertIn("必要: はい", line)
        self.assertIn("観測の理由を読めない", line)

    def test_zero_blocked_is_unchanged(self):
        self.setup_lanes(0, 0)
        _, text, line = self.plan()
        self.assertIn("必要: いいえ", line)
        self.assertIn("blocked のレーンは 0 件（不要）", line)

    def test_expired_admission_still_blocks_the_run_unless_only_store_uncertain(self):
        self.env.admission.update({"remaining": 0.0, "expired": 93})
        self.setup_lanes(2, 164)
        code, text, line = self.plan(apply=True)
        self.assertEqual(code, 4, text)       # 先に収集許可を更新する（従来どおり）
        self.assertIn("期限切れ", text)
        self.assertEqual(self.mutating_calls(), [])
        self.env = fakes.FakeEnv()
        self.env.admission.update({"remaining": 0.0, "expired": 93})
        self.setup_lanes(2, 0)
        code, text, line = self.plan(apply=True)
        self.assertEqual(code, 0, text)       # store_uncertain だけなら、許可の更新でも直らない
        self.assertIn("必要: いいえ", line)
        self.assertEqual(self.mutating_calls(), [])

    def test_stopped_collector_is_not_ready_and_nothing_runs(self):
        self.env.active[COLLECTOR_UNIT] = False
        self.setup_lanes(0, 164)
        code, text, line = self.plan(apply=True)
        self.assertEqual(code, 0, text)
        self.assertIn("実行可能: いいえ", line)
        self.assertIn("collector が active でない", line)
        self.assertEqual(self.mutating_calls(), [])
        self.env = fakes.FakeEnv()
        self.env.active[COLLECTOR_UNIT] = False
        self.setup_lanes(1, 0, reasons={"source_failure": (1, 3.0)})
        code, text, line = self.plan(apply=True)
        self.assertEqual(code, 4, text)       # 必要な手順が実行できないときは従来どおり 4
        self.assertEqual(self.mutating_calls(), [])

    def test_dry_run_never_changes_anything(self):
        for obs, bf, reasons in ((2, 0, None), (2, 164, None), (0, 164, None), (1, 1, {"source_failure": (1, 3.0)})):
            with self.subTest(obs=obs, bf=bf):
                self.env = fakes.FakeEnv()
                self.setup_lanes(obs, bf, reasons)
                code, text, _ = self.plan()
                self.assertEqual(code, 0, text)
                self.assertEqual(self.mutating_calls(), [])
                self.assertEqual(self.log_records(), [])

    def test_plan_text_has_no_ids_or_secret_like_text(self):
        import re
        self.setup_lanes(2, 164)
        _, text, _ = self.plan()
        self.assertIsNone(re.search(r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}", text))
        self.assertIsNone(re.search(r"\b[CGDT][A-Z0-9]{8,}\b", text))
        self.assertNotIn("postgresql://", text)

    def test_recover_has_no_reissue_step(self):
        self.assertNotIn("reissue", " ".join(R.ALL_STEPS))
        code, text = self.run_main(["--step", "reissue-blocked-observation"])
        self.assertEqual(code, 3, text)


class Tier2ApplyTests(RecoverTestBase):
    def test_system_start_apply_order(self):
        for unit in SYSTEM_UNITS:
            self.env.active[unit] = False
        code, text = self.run_main(["--step", "system-start", "--i-have-user-approval", QUOTE, "--apply"])
        self.assertEqual(code, 0, text)
        started = [c[1].split("systemctl start ")[1] for c in self.env.calls
                   if "systemctl start " in c[1] and c[0] == HOST_WIN]
        self.assertEqual(started, list(SYSTEM_UNITS))
        self.assertIn("approval", self.log_records()[0])

    def test_retry_blocked_full_flow_restores_definition(self):
        code, text = self.run_main(["--step", "retry-blocked", "--i-have-user-approval", QUOTE, "--apply"])
        self.assertEqual(code, 0, text)
        self.assertIn("blocked_lanes_total: 再試行前 183", text)
        installs = [c for c in self.env.calls if c[1].startswith("wsl -d Ubuntu-24.04 -u root -- install")]
        self.assertEqual(len(installs), 1)
        content = installs[0][2].decode("utf-8")
        self.assertIn("ExecStart=\nExecStart=", content)
        self.assertTrue(content.rstrip().endswith("--retry-blocked"))
        restarts = [c for c in self.env.calls if "systemctl restart %s" % COLLECTOR_UNIT in c[1]]
        self.assertEqual(len(restarts), 2)  # 再試行のための再起動と、元の定義に戻す再起動
        removals = [c for c in self.env.calls if "rm -f" in c[1]]
        self.assertTrue(removals)
        self.assertFalse(self.env.dropin_exists)
        self.assertEqual(self.env.restart_count, 2)
        self.assertEqual([r["event"] for r in self.log_records()], ["start", "ok"])

    def test_admission_dry_apply_runs_dry_file_only(self):
        self.env.admission.update({"remaining": 0.0, "expired": 93})
        code, text = self.run_main(["--step", "admission-dry", "--i-have-user-approval", QUOTE,
                                    "--admission-dir", ADMISSION_DIR, "--apply"])
        self.assertEqual(code, 0, text)
        psql = [c[1] for c in self.env.calls if "psql" in c[1]]
        self.assertEqual(len(psql), 1)
        self.assertIn("renewal-dry.sql", psql[0])
        self.assertNotIn("renewal-apply.sql", psql[0])

    def test_admission_apply_after_recent_dry_updates_and_verifies(self):
        env = self.env
        env.admission.update({"remaining": 0.0, "expired": 93})
        with open(os.path.join(self.state_dir, "recover.log"), "w", encoding="utf-8") as f:
            f.write(json.dumps({"ts": _iso(env.now() - 600), "step": "admission-dry", "event": "ok",
                                "admission_dir": ADMISSION_DIR}) + "\n")
        code, text = self.run_main(["--step", "admission-apply", "--i-have-user-approval", QUOTE,
                                    "--admission-dir", ADMISSION_DIR, "--apply"])
        self.assertEqual(code, 0, text)
        self.assertIn("適用後の収集許可を確認", text)  # 偽環境の COMMIT 後は 168 時間・期限切れ 0 件

    def test_admission_apply_is_not_run_when_receipt_is_bad(self):
        env = self.env
        env.receipt_ok = False
        env.admission.update({"remaining": 0.0, "expired": 93})
        with open(os.path.join(self.state_dir, "recover.log"), "w", encoding="utf-8") as f:
            f.write(json.dumps({"ts": _iso(env.now() - 60), "step": "admission-dry", "event": "ok",
                                "admission_dir": ADMISSION_DIR}) + "\n")
        code, text = self.run_main(["--step", "admission-apply", "--i-have-user-approval", QUOTE,
                                    "--admission-dir", ADMISSION_DIR, "--apply"])
        self.assertEqual(code, 2, text)
        self.assertIn("receipt の検査が不合格", text)
        self.assertEqual([c for c in env.calls if "psql" in c[1]], [])


if __name__ == "__main__":
    unittest.main()
