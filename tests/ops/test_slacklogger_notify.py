"""slacklogger_notify.py の単体テスト（外部接続なし。診断・送信は偽物に差し替える）。

確認すること: 段階・状態の遷移、抑制（6時間）と段階通知、診断不能、1回の実行で1件の送信、
送信失敗時の再試行、本文に禁止情報が入らないこと、ロック、宛先の決め方。

実行: python3 -B -m unittest discover -s tests/ops -p 'test_*.py' -v
"""
from __future__ import annotations

import contextlib
import fcntl
import io
import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

HERE = os.path.dirname(os.path.abspath(__file__))
SCRIPTS = os.path.normpath(os.path.join(HERE, "..", "..", "scripts", "ops"))
sys.path.insert(0, SCRIPTS)

import slacklogger_notify as N  # noqa: E402
from slacklogger_ops_common import FAIL, OK, UNKNOWN, WARN  # noqa: E402

NOW = 1_800_000_000.0
HOUR = 3600.0


def chk(key, level, message="テスト", facts=None, title=None):
    return {"key": key, "title": title or key, "level": level, "message": message,
            "facts": facts or {}, "next": []}


def adm(rows=5, flags=5, remaining=80.0, expired=0):
    return {"rows": rows, "flags_true": flags, "remaining_h": remaining, "expired": expired}


def base_checks(*extra):
    """通常の OK 項目（win.ssh は OK）に、テスト用の項目を足す。"""
    return [chk("win.ssh", OK, "接続 OK")] + list(extra)


def run_of(*checks):
    doc = {"generated_at": "t", "exit_code": 0, "checks": base_checks(*checks)}
    return N.parse_health(json.dumps(doc).encode("utf-8"), 0)


def step_all(state, run, now, repeat_s=N.REPEAT_S, heartbeat_hour=None):
    """既定では定時の通知を切る（時刻をまたぐ試験に 9 時台が混ざらないように）。定時の試験は heartbeat_hour=9 を渡す。"""
    return N.advance(state, run, now, repeat_s, heartbeat_hour=heartbeat_hour)


def jst(year, month, day, hour, minute=0):
    import datetime as dt
    return dt.datetime(year, month, day, hour, minute, tzinfo=N.JST).timestamp()


class _NoNetwork(unittest.TestCase):
    """どのテストでも subprocess.run を呼んだら失敗させる（外部接続の防止）。"""

    def setUp(self):
        patcher = mock.patch.object(
            subprocess, "run", side_effect=AssertionError("テストで外部プロセスを起動した"))
        patcher.start()
        self.addCleanup(patcher.stop)


class StageTests(_NoNetwork):
    def test_admission_stage_boundaries(self):
        self.assertEqual(N.admission_stage(adm(remaining=80)), "ok")
        self.assertEqual(N.admission_stage(adm(remaining=72)), "72h")
        self.assertEqual(N.admission_stage(adm(remaining=72.5)), "ok")
        self.assertEqual(N.admission_stage(adm(remaining=24)), "24h")
        self.assertEqual(N.admission_stage(adm(remaining=6.5)), "24h")
        self.assertEqual(N.admission_stage(adm(remaining=6)), "6h")
        self.assertEqual(N.admission_stage(adm(remaining=0)), "expired")
        self.assertEqual(N.admission_stage(adm(remaining=50, expired=2)), "expired")

    def test_admission_stage_unknown_when_unreadable(self):
        self.assertIsNone(N.admission_stage(adm(rows=0)))
        self.assertIsNone(N.admission_stage(adm(remaining=None)))
        self.assertIsNone(N.admission_stage({}))

    def test_stage_notifies_only_on_increase_and_clears_on_renewal(self):
        state, ev = step_all({}, run_of(chk("db.admission", OK, facts=adm(remaining=80))), NOW)
        self.assertEqual(ev, [])
        state, ev = step_all(state, run_of(chk("db.admission", WARN, facts=adm(remaining=70))), NOW + HOUR)
        self.assertEqual([e["kind"] for e in ev], ["stage_up"])
        self.assertEqual(ev[0]["label"], "72h")
        state, ev = step_all(state, run_of(chk("db.admission", WARN, facts=adm(remaining=69))), NOW + 2 * HOUR)
        self.assertEqual(ev, [], "同じ段階では通知しない")
        state, ev = step_all(state, run_of(chk("db.admission", WARN, facts=adm(remaining=20))), NOW + 3 * HOUR)
        self.assertEqual([(e["kind"], e["label"]) for e in ev], [("stage_up", "24h")])
        state, ev = step_all(state, run_of(chk("db.admission", FAIL, facts=adm(remaining=5))), NOW + 4 * HOUR)
        self.assertEqual([(e["kind"], e["label"]) for e in ev], [("stage_up", "6h")])
        state, ev = step_all(state, run_of(chk("db.admission", FAIL, facts=adm(remaining=4))), NOW + 30 * HOUR)
        self.assertEqual(ev, [], "段階の通知は繰り返さない（段階が進んだときだけ）")
        state, ev = step_all(state, run_of(chk("db.admission", OK, facts=adm(remaining=80))), NOW + 40 * HOUR)
        self.assertEqual([e["kind"] for e in ev], ["stage_clear"])

    def test_admission_rows_problem_is_a_separate_item(self):
        state, ev = step_all({}, run_of(chk("db.admission", FAIL, facts=adm(rows=5, flags=4, remaining=80))), NOW)
        self.assertEqual([(e["kind"], e["key"]) for e in ev], [("new", "db.admission.rows")])
        self.assertIn("偽の行が 1 件", ev[0]["text"])

    def test_unreadable_admission_holds_state(self):
        state, _ = step_all({}, run_of(chk("db.admission", WARN, facts=adm(remaining=20))), NOW)
        state, ev = step_all(state, run_of(chk("db.admission", UNKNOWN, facts={})), NOW + HOUR)
        self.assertEqual(ev, [])
        self.assertEqual(state["items"]["db.admission.stage"]["rank"], N.STAGE_RANK["24h"])


class ItemTests(_NoNetwork):
    def test_a_continuing_warn_is_not_repeated_by_time(self):
        state, ev = step_all({}, run_of(chk("collector.lanes", WARN)), NOW)
        self.assertEqual([e["kind"] for e in ev], ["new"])
        for hours in (1, 5, 7, 8, 30, 24 * 7):
            state, ev = step_all(state, run_of(chk("collector.lanes", WARN)), NOW + hours * HOUR)
            self.assertEqual(ev, [], "WARN は時間では再通知しない（%d 時間後）" % hours)

    def test_a_continuing_fail_is_repeated_every_six_hours(self):
        state, ev = step_all({}, run_of(chk("wsl.user", FAIL)), NOW)
        self.assertEqual([e["kind"] for e in ev], ["new"])
        state, ev = step_all(state, run_of(chk("wsl.user", FAIL)), NOW + 5 * HOUR)
        self.assertEqual(ev, [])
        state, ev = step_all(state, run_of(chk("wsl.user", FAIL)), NOW + 7 * HOUR)
        self.assertEqual([e["kind"] for e in ev], ["repeat"])
        state, ev = step_all(state, run_of(chk("wsl.user", FAIL)), NOW + 8 * HOUR)
        self.assertEqual(ev, [])
        state, ev = step_all(state, run_of(chk("wsl.user", FAIL)), NOW + 13.5 * HOUR)
        self.assertEqual([e["kind"] for e in ev], ["repeat"])

    def test_worse_then_improve_then_recover(self):
        state, ev = step_all({}, run_of(chk("wsl.user", WARN)), NOW)
        state, ev = step_all(state, run_of(chk("wsl.user", FAIL)), NOW + HOUR)
        self.assertEqual([e["kind"] for e in ev], ["worse"])
        state, ev = step_all(state, run_of(chk("wsl.user", WARN)), NOW + 2 * HOUR)
        self.assertEqual(ev, [], "FAIL から WARN への改善は通知しない")
        state, ev = step_all(state, run_of(chk("wsl.user", OK)), NOW + 3 * HOUR)
        self.assertEqual([e["kind"] for e in ev], ["recover"])
        state, ev = step_all(state, run_of(chk("wsl.user", OK)), NOW + 4 * HOUR)
        self.assertEqual(ev, [])

    def test_unknown_does_not_clear_a_bad_state(self):
        state, _ = step_all({}, run_of(chk("collector.lanes", WARN)), NOW)
        state, ev = step_all(state, run_of(chk("collector.lanes", UNKNOWN)), NOW + HOUR)
        self.assertEqual(ev, [], "不明は回復とみなさない")
        state, ev = step_all(state, run_of(chk("collector.lanes", WARN)), NOW + 2 * HOUR)
        self.assertEqual(ev, [], "不明を挟んでも同じ警告は新規扱いにしない")
        state, ev = step_all(state, run_of(chk("collector.lanes", OK)), NOW + 3 * HOUR)
        self.assertEqual([e["kind"] for e in ev], ["recover"])

    def test_ok_then_unknown_then_warn_is_a_new_event(self):
        state, ev = step_all({}, run_of(chk("public.url", OK)), NOW)
        state, ev = step_all(state, run_of(chk("public.url", UNKNOWN)), NOW + HOUR)
        self.assertEqual(ev, [])
        state, ev = step_all(state, run_of(chk("public.url", WARN)), NOW + 2 * HOUR)
        self.assertEqual([e["kind"] for e in ev], ["new"])

    def test_ok_to_ok_no_event(self):
        state, ev = step_all({}, run_of(chk("resource.log", OK)), NOW)
        state, ev = step_all(state, run_of(chk("resource.log", OK)), NOW + HOUR)
        self.assertEqual(ev, [])

    def test_one_message_per_run_for_several_events(self):
        run = run_of(chk("collector.lanes", WARN), chk("wsl.user", FAIL))
        state, ev = step_all({}, run, NOW)
        self.assertEqual(len(ev), 2)
        body = N.render_body(ev, NOW)
        self.assertEqual(body.count("\n- "), 2)


LANES = {"observation_blocked": 2, "backfill_blocked": 164, "failing": 1, "backfill_complete": 0, "lanes_total": 172}


def lanes_chk(obs=2, bf=164, failing=1, total=172, extra=""):
    facts = dict(LANES, observation_blocked=obs, backfill_blocked=bf, failing=failing, lanes_total=total)
    msg = "観測 blocked %d 件、補完 blocked %d 件、連続失敗 %d 件。補完は自動では戻らない%s" % (obs, bf, failing, extra)
    return chk("collector.lanes", WARN, msg, facts)


class ChangedNotificationTests(_NoNetwork):
    """WARN が続く間は、件数・区分が変わったときだけ通知する（常に blocked が残る項目が 6 時間ごとに出ない）。"""

    def test_the_same_counts_stay_silent_for_a_week_even_when_other_numbers_move(self):
        state, ev = step_all({}, run_of(lanes_chk()), NOW)
        self.assertEqual([e["kind"] for e in ev], ["new"])
        for step in range(1, 24 * 4 * 7):   # 15 分ごと 7 日分
            run = run_of(lanes_chk(failing=1 + step % 3, total=172 + step % 5))   # 連続失敗と総数は動く
            state, ev = step_all(state, run, NOW + step * 900)
            self.assertEqual(ev, [], "step %d" % step)

    def test_a_change_in_the_blocked_counts_notifies_once(self):
        state, _ = step_all({}, run_of(lanes_chk()), NOW)
        state, ev = step_all(state, run_of(lanes_chk(bf=165)), NOW + HOUR)
        self.assertEqual([(e["kind"], e["key"]) for e in ev], [("changed", "collector.lanes")])
        self.assertIn("補完 blocked 165 件", ev[0]["text"])
        state, ev = step_all(state, run_of(lanes_chk(bf=165)), NOW + 2 * HOUR)
        self.assertEqual(ev, [])
        state, ev = step_all(state, run_of(lanes_chk(obs=0, bf=165)), NOW + 3 * HOUR)    # 減ったときも変化
        self.assertEqual([e["kind"] for e in ev], ["changed"])
        state, ev = step_all(state, run_of(chk("collector.lanes", OK, "blocked 0 件", LANES)), NOW + 4 * HOUR)
        self.assertEqual([e["kind"] for e in ev], ["recover"])

    def test_a_change_of_wording_class_notifies_but_numbers_in_it_do_not(self):
        state, _ = step_all({}, run_of(chk("backup.age", WARN, "最新の暗号化ダンプから 19.0 日（7 日超。新しいダンプを取る）")), NOW)
        state, ev = step_all(state, run_of(chk("backup.age", WARN, "最新の暗号化ダンプから 19.5 日（7 日超。新しいダンプを取る）")),
                             NOW + 12 * HOUR)
        self.assertEqual(ev, [], "経過日数が進んだだけでは通知しない")
        state, ev = step_all(state, run_of(chk("backup.age", WARN, "暗号化ダンプが見つからない（~/x）")), NOW + 13 * HOUR)
        self.assertEqual([e["kind"] for e in ev], ["changed"])

    def test_reasons_of_the_observation_block_are_part_of_the_signature(self):
        def obs(reasons, lag):
            return chk("collector.observation", WARN, "観測 blocked 2 件、最大 %.1f 日遅れ" % lag,
                       {"observation_blocked": 2, "reasons": reasons, "max_lag_days": lag})
        state, _ = step_all({}, run_of(obs({"store_uncertain": 2}, 9.9)), NOW)
        state, ev = step_all(state, run_of(obs({"store_uncertain": 2}, 10.4)), NOW + 12 * HOUR)
        self.assertEqual(ev, [], "遅れの日数が進んだだけでは通知しない")
        state, ev = step_all(state, run_of(obs({"store_uncertain": 1, "other": 1}, 10.4)), NOW + 13 * HOUR)
        self.assertEqual([e["kind"] for e in ev], ["changed"])

    def test_lag_signature_uses_the_over_threshold_counts_only(self):
        def lag(over7, over30, median):
            return chk("collector.lag", WARN, "中央値 %.1f 時間、7 日超 %d 件" % (median, over7),
                       {"over_7d": over7, "over_30d": over30, "median_h": median, "continuation": over7 * 3})
        state, _ = step_all({}, run_of(lag(4, 0, 30.1)), NOW)
        state, ev = step_all(state, run_of(lag(4, 0, 31.7)), NOW + 6 * HOUR)
        self.assertEqual(ev, [])
        state, ev = step_all(state, run_of(lag(5, 0, 31.7)), NOW + 7 * HOUR)
        self.assertEqual([e["kind"] for e in ev], ["changed"])

    def test_a_state_file_without_signatures_adopts_silently(self):
        state, _ = step_all({}, run_of(lanes_chk()), NOW)
        for item in state["items"].values():
            item.pop("sig", None)
        state, ev = step_all(state, run_of(lanes_chk(bf=165)), NOW + HOUR)
        self.assertEqual(ev, [], "署名の無い古い状態からは、通知せずに今回の値を採る")
        self.assertIn("sig", state["items"]["collector.lanes"])
        state, ev = step_all(state, run_of(lanes_chk(bf=166)), NOW + 2 * HOUR)
        self.assertEqual([e["kind"] for e in ev], ["changed"])

    def test_escalation_to_fail_is_worse_and_then_fail_repeats(self):
        state, _ = step_all({}, run_of(lanes_chk()), NOW)
        fail = chk("collector.lanes", FAIL, "観測 blocked 2 件、補完 blocked 164 件（収集許可の期限切れ）", LANES)
        state, ev = step_all(state, run_of(fail), NOW + HOUR)
        self.assertEqual([e["kind"] for e in ev], ["worse"])
        state, ev = step_all(state, run_of(fail), NOW + 3 * HOUR)
        self.assertEqual(ev, [])
        state, ev = step_all(state, run_of(fail), NOW + 8 * HOUR)
        self.assertEqual([e["kind"] for e in ev], ["repeat"])

    def test_changed_label_and_line(self):
        state, _ = step_all({}, run_of(lanes_chk()), NOW)
        _, ev = step_all(state, run_of(lanes_chk(bf=165)), NOW + HOUR)
        line = N.event_line(ev[0])
        self.assertTrue(line.startswith("[変化 WARN] collector.lanes: "), line)

    def test_signature_has_no_time_varying_digits(self):
        a = N.make_signature("collector.round", {"round": 661}, "最新ラウンドから 2800 秒（45 分超）")
        b = N.make_signature("collector.round", {"round": 662}, "最新ラウンドから 3100 秒（45 分超）")
        self.assertEqual(a, b)
        self.assertNotEqual(N.make_signature("collector.lanes", LANES, "x"),
                            N.make_signature("collector.lanes", dict(LANES, backfill_blocked=3), "x"))


class HeartbeatTests(_NoNetwork):
    """毎日 朝 9 時台の最初の実行で、全体の区分と件数だけの「定時」を 1 回送る。"""

    OK_RUN = staticmethod(lambda: run_of(chk("resource.log", OK)))

    def beat(self, state, run, now, hour=9):
        return N.advance(state, run, now, heartbeat_hour=hour)

    def test_first_run_in_the_nine_oclock_hour_sends_once_per_day(self):
        state, ev = self.beat({}, self.OK_RUN(), jst(2026, 11, 26, 8, 59))
        self.assertEqual(ev, [])
        state, ev = self.beat(state, self.OK_RUN(), jst(2026, 11, 26, 9, 0))
        self.assertEqual([e["kind"] for e in ev], ["heartbeat"])
        self.assertEqual(state["heartbeat"], {"date": "2026-11-26"})
        for minute in (15, 30, 45):
            state, ev = self.beat(state, self.OK_RUN(), jst(2026, 11, 26, 9, minute))
            self.assertEqual(ev, [], "同じ日は 1 回だけ")
        state, ev = self.beat(state, self.OK_RUN(), jst(2026, 11, 26, 10, 0))
        self.assertEqual(ev, [])
        state, ev = self.beat(state, self.OK_RUN(), jst(2026, 11, 27, 9, 15))
        self.assertEqual([e["kind"] for e in ev], ["heartbeat"], "翌日は 9 時台の最初の実行で送る")
        self.assertEqual(state["heartbeat"], {"date": "2026-11-27"})

    def test_no_catch_up_after_the_nine_oclock_hour(self):
        state, ev = self.beat({}, self.OK_RUN(), jst(2026, 11, 26, 10, 0))
        self.assertEqual(ev, [])
        self.assertNotIn("heartbeat", state)
        state, ev = self.beat(state, self.OK_RUN(), jst(2026, 11, 26, 23, 45))
        self.assertEqual(ev, [])

    def test_disabled_hours(self):
        for hour in (None, -1):
            state, ev = self.beat({}, self.OK_RUN(), jst(2026, 11, 26, 9, 0), hour=hour)
            self.assertEqual(ev, [])
            self.assertNotIn("heartbeat", state)
        state, ev = self.beat({}, self.OK_RUN(), jst(2026, 11, 26, 21, 5), hour=21)   # 時を変えられる
        self.assertEqual([e["kind"] for e in ev], ["heartbeat"])

    def test_text_gives_the_overall_level_and_counts_only(self):
        def text(run):
            _, ev = self.beat({}, run, jst(2026, 11, 26, 9, 0))
            return [e["text"] for e in ev if e["kind"] == "heartbeat"][0]

        run = run_of(chk("a.x", WARN, "秘密めいた本文 C0123ABCDEF"), chk("a.y", WARN), chk("a.z", UNKNOWN),
                     chk("b.x", OK))
        self.assertEqual(text(run), "全体: WARN あり（FAIL 0 件、WARN 2 件、不明 1 件、全 5 項目）")
        self.assertIn("全体: FAIL あり（FAIL 1 件、WARN 1 件", text(run_of(chk("a.x", FAIL), chk("a.y", WARN))))
        self.assertEqual(text(self.OK_RUN()), "全体: 全て OK（FAIL 0 件、WARN 0 件、不明 0 件、全 2 項目）")
        self.assertIn("全体: 不明あり", text(run_of(chk("a.z", UNKNOWN))))

    def test_the_body_has_no_item_names_or_messages(self):
        run = run_of(chk("collector.lanes", WARN, "観測 blocked 2 件 C0123ABCDEF"))
        state, ev = self.beat({}, run, jst(2026, 11, 26, 9, 0))
        heartbeat = [e for e in ev if e["kind"] == "heartbeat"]
        self.assertEqual(len(heartbeat), 1)
        line = N.event_line(heartbeat[0])
        self.assertTrue(line.startswith("[定時] 全体: WARN あり"), line)
        self.assertNotIn("collector.lanes", line)
        self.assertNotIn("C0123", line)

    def test_an_unusable_diagnosis_still_sends_with_the_reason(self):
        run = N.parse_health(json.dumps({"checks": [chk("win.ssh", UNKNOWN, "接続できず")]}).encode(), 1)
        self.assertFalse(run.usable)
        state, ev = self.beat({}, run, jst(2026, 11, 26, 9, 0))
        kinds = [e["kind"] for e in ev]
        self.assertEqual(kinds, ["heartbeat"])
        self.assertEqual(ev[0]["text"], "診断を実行できなかった（Windows 機（slacklogger-win）に接続できない）")
        self.assertEqual(state["heartbeat"], {"date": "2026-11-26"})

    def test_heartbeat_comes_after_the_alerts_in_the_same_message(self):
        run = run_of(chk("wsl.user", FAIL, "unit が止まっている"), chk("resource.log", OK))
        state, ev = self.beat({}, run, jst(2026, 11, 26, 9, 5))
        self.assertEqual([e["kind"] for e in ev], ["new", "heartbeat"])
        body = N.render_body(ev, jst(2026, 11, 26, 9, 5))
        self.assertEqual(body.count("\n- "), 2)
        self.assertLess(body.index("新規 FAIL"), body.index("[定時]"))

    def test_heartbeat_state_survives_other_runs(self):
        state, _ = self.beat({}, self.OK_RUN(), jst(2026, 11, 26, 9, 0))
        state, _ = self.beat(state, run_of(chk("wsl.user", WARN)), jst(2026, 11, 26, 13, 0))
        self.assertEqual(state["heartbeat"], {"date": "2026-11-26"})

    def test_a_missed_day_is_visible_as_a_gap_in_the_state_date(self):
        state, _ = self.beat({}, self.OK_RUN(), jst(2026, 11, 26, 9, 0))
        state, ev = self.beat(state, self.OK_RUN(), jst(2026, 11, 28, 9, 0))   # 27 日は動かなかった
        self.assertEqual([e["kind"] for e in ev], ["heartbeat"])
        self.assertEqual(state["heartbeat"], {"date": "2026-11-28"})


class UnavailableTests(_NoNetwork):
    def _unusable(self):
        doc = {"checks": [chk("win.ssh", UNKNOWN, "接続できず")]}
        return N.parse_health(json.dumps(doc).encode("utf-8"), 1)

    def test_unavailable_needs_two_runs_then_repeats_and_recovers(self):
        run = self._unusable()
        self.assertFalse(run.usable)
        self.assertEqual(run.reason, "win_unreachable")
        state, ev = step_all({}, run, NOW)
        self.assertEqual(ev, [], "1回目は通知しない")
        state, ev = step_all(state, run, NOW + HOUR)
        self.assertEqual([e["kind"] for e in ev], ["unavail"])
        self.assertIn("連続 2 回", ev[0]["text"])
        state, ev = step_all(state, run, NOW + 2 * HOUR)
        self.assertEqual(ev, [])
        state, ev = step_all(state, run, NOW + 8 * HOUR)
        self.assertEqual([e["kind"] for e in ev], ["unavail_repeat"])
        state, ev = step_all(state, run_of(chk("collector.lanes", OK)), NOW + 9 * HOUR)
        self.assertEqual([e["kind"] for e in ev], ["avail_back"])

    def test_unusable_run_does_not_change_items(self):
        state, _ = step_all({}, run_of(chk("collector.lanes", WARN)), NOW)
        before = dict(state["items"])
        state, ev = step_all(state, self._unusable(), NOW + HOUR)
        self.assertEqual(state["items"], before)
        self.assertEqual(ev, [])

    def test_parse_reasons(self):
        self.assertEqual(N.parse_health(b"not json", 0).reason, "parse")
        self.assertEqual(N.parse_health(b'{"checks": []}', 0).reason, "shape")
        self.assertEqual(N.parse_health(b'{"checks": [{"key":"x","level":"OK"}]}', 3).reason, "exit")
        all_unknown = {"checks": [chk("wsl.ssh", UNKNOWN), chk("db.admission", UNKNOWN)]}
        self.assertEqual(N.parse_health(json.dumps(all_unknown).encode(), 1).reason, "all_unknown")
        win_down = {"checks": [chk("win.ssh", UNKNOWN), chk("wsl.ssh", UNKNOWN)]}
        self.assertEqual(N.parse_health(json.dumps(win_down).encode(), 1).reason, "win_unreachable")
        ok = {"checks": [chk("win.ssh", OK), chk("public.url", OK)]}
        run = N.parse_health(json.dumps(ok).encode(), 0)
        self.assertTrue(run.usable)

    def test_live_timeout_and_spawn_error_are_unusable(self):
        with mock.patch.object(subprocess, "run", side_effect=subprocess.TimeoutExpired("x", 1)):
            self.assertEqual(N.run_health_live("python3", "/nonexistent.py", 1).reason, "timeout")
        with mock.patch.object(subprocess, "run", side_effect=OSError("no")):
            self.assertEqual(N.run_health_live("python3", "/nonexistent.py", 1).reason, "spawn")


class BodyTests(_NoNetwork):
    FORBIDDEN = [
        "postgresql://", "hunter2", "xoxb-", "roomid123", "alice", "C0123ABCDEF",
        "123e4567", "aB3dE5gH7", "://", "token=", "password", "example.invalid",
    ]

    def test_body_contains_no_forbidden_content(self):
        messages = (
            "接続先 postgresql://user:hunter2@db.example.invalid/x の確認",
            "トークン xoxb-1234567890-abcdef が見えた",
            "password=hunter2 と key: aB3dE5gH7jK9mN1pQ2rS4tU6vW8xY0zA1bC3dE5f",
            "参照 https://example.invalid/path?token=abc123",
            "部屋 !roomid123:matrix.example.invalid と @alice:matrix.example.invalid",
            "ID C0123ABCDEF、UUID 123e4567-e89b-12d3-a456-426614174000",
        )
        run = run_of(*[chk("collector.lanes", WARN, m) for m in messages[:1]],
                     chk("wsl.user", FAIL, " ".join(messages[1:])))
        state, ev = step_all({}, run, NOW)
        body = N.render_body(ev, NOW)
        for bad in self.FORBIDDEN:
            self.assertNotIn(bad, body, "本文に禁止情報が入っている: %r" % bad)
        self.assertIn("新規 WARN", body)
        self.assertIn("判定時刻", body)

    def test_sanitize_truncates(self):
        self.assertLessEqual(len(N.sanitize("あ" * 300, 50)), 50)


class MainFlowTests(_NoNetwork):
    def setUp(self):
        super().setUp()
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = os.path.join(tmp.name, "state")
        self.sent = []

    def _sender(self, ok=True, category="ok"):
        def send(text):
            self.sent.append(text)
            return N.SendResult(ok, category if not ok else "ok")
        return send

    def _main(self, run, sender, now=NOW, extra=()):
        argv = ["--state-dir", self.dir] + list(extra)
        with contextlib.redirect_stdout(io.StringIO()):
            return N.main(argv, clock=lambda: now, health_runner=lambda: run, sender=sender)

    def test_no_events_no_send_and_state_saved(self):
        rc = self._main(run_of(chk("resource.log", OK)), self._sender())
        self.assertEqual(rc, 0)
        self.assertEqual(self.sent, [])
        self.assertTrue(os.path.exists(os.path.join(self.dir, N.STATE_FILE)))

    def test_one_send_per_run_and_state_permissions(self):
        rc = self._main(run_of(chk("collector.lanes", WARN), chk("wsl.user", FAIL)), self._sender())
        self.assertEqual(rc, 0)
        self.assertEqual(len(self.sent), 1)
        self.assertEqual(stat.S_IMODE(os.stat(self.dir).st_mode), 0o700)
        self.assertEqual(stat.S_IMODE(os.stat(os.path.join(self.dir, N.STATE_FILE)).st_mode), 0o600)
        # 同じ状態の次回は送らない（重複通知がないこと）
        rc = self._main(run_of(chk("collector.lanes", WARN), chk("wsl.user", FAIL)), self._sender(), now=NOW + HOUR)
        self.assertEqual(rc, 0)
        self.assertEqual(len(self.sent), 1)

    def test_send_failure_does_not_save_and_is_retried(self):
        run = run_of(chk("collector.lanes", WARN))
        rc = self._main(run, self._sender(ok=False, category="rc=1"))
        self.assertEqual(rc, 1)
        self.assertFalse(os.path.exists(os.path.join(self.dir, N.STATE_FILE)))
        rc = self._main(run, self._sender(), now=NOW + HOUR)
        self.assertEqual(rc, 0)
        self.assertEqual(len(self.sent), 2, "送信失敗のあとは次回に同じ通知を再試行する")

    def test_dry_run_sends_nothing_and_writes_nothing(self):
        rc = self._main(run_of(chk("collector.lanes", WARN)), self._sender(), extra=["--dry-run"])
        self.assertEqual(rc, 0)
        self.assertEqual(self.sent, [])
        self.assertFalse(os.path.exists(self.dir))

    def test_busy_lock_skips_the_run(self):
        os.makedirs(self.dir, mode=0o700)
        fd = os.open(os.path.join(self.dir, N.LOCK_FILE), os.O_RDWR | os.O_CREAT, 0o600)
        self.addCleanup(os.close, fd)
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        rc = self._main(run_of(chk("collector.lanes", WARN)), self._sender())
        self.assertEqual(rc, 0)
        self.assertEqual(self.sent, [])

    def test_test_send_uses_fixed_text_and_keeps_state(self):
        with contextlib.redirect_stdout(io.StringIO()):
            rc = N.main(["--state-dir", self.dir, "--test-send"], clock=lambda: NOW, sender=self._sender())
        self.assertEqual(rc, 0)
        self.assertEqual(self.sent, [N.TEST_TEXT])
        self.assertFalse(os.path.exists(os.path.join(self.dir, N.STATE_FILE)))

    def test_heartbeat_is_one_message_once_a_day_and_is_retried_when_the_send_fails(self):
        run = run_of(chk("resource.log", OK))
        at = jst(2026, 11, 26, 9, 0)
        rc = self._main(run, self._sender(ok=False, category="rc=1"), now=at)
        self.assertEqual(rc, 1)
        self.assertFalse(os.path.exists(os.path.join(self.dir, N.STATE_FILE)), "送れなかった日は保存しない")
        rc = self._main(run, self._sender(), now=at + 900)          # 次の実行（同じ 9 時台）で再試行
        self.assertEqual(rc, 0)
        self.assertEqual(len(self.sent), 2)
        self.assertIn("[定時] 全体: 全て OK", self.sent[-1])
        rc = self._main(run, self._sender(), now=at + 1800)
        self.assertEqual(rc, 0)
        self.assertEqual(len(self.sent), 2, "同じ日は 1 回だけ")
        with open(os.path.join(self.dir, N.STATE_FILE), encoding="utf-8") as f:
            self.assertEqual(json.load(f)["heartbeat"], {"date": "2026-11-26"})
        rc = self._main(run, self._sender(), now=at + 86400 + 300)   # 翌日の 9 時台
        self.assertEqual(len(self.sent), 3)

    def test_heartbeat_hour_option_and_dry_run(self):
        run = run_of(chk("resource.log", OK))
        at = jst(2026, 11, 26, 9, 0)
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            rc = N.main(["--state-dir", self.dir, "--dry-run"], clock=lambda: at, health_runner=lambda: run,
                        sender=self._sender())
        self.assertEqual(rc, 0)
        self.assertIn("[定時] 全体: 全て OK", out.getvalue())
        self.assertIn("heartbeat:-", out.getvalue())
        self.assertEqual(self.sent, [])
        self.assertFalse(os.path.exists(self.dir), "--dry-run は保存しない")
        rc = self._main(run, self._sender(), now=at, extra=["--heartbeat-hour", "-1"])
        self.assertEqual((rc, self.sent), (0, []), "-1 で定時を送らない")

    def test_the_default_clock_of_the_other_tests_is_outside_the_heartbeat_hour(self):
        import datetime as dt
        self.assertNotEqual(dt.datetime.fromtimestamp(NOW, N.JST).hour, N.HEARTBEAT_HOUR)

    def test_input_file_dry_run(self):
        path = os.path.join(os.path.dirname(self.dir), "health.json")
        with open(path, "w", encoding="utf-8") as f:
            json.dump({"exit_code": 1, "checks": base_checks(chk("collector.lanes", WARN))}, f)
        with contextlib.redirect_stdout(io.StringIO()):
            rc = N.main(["--state-dir", self.dir, "--input", path, "--dry-run"], clock=lambda: NOW,
                        sender=self._sender())
        self.assertEqual(rc, 0)
        self.assertEqual(self.sent, [])


class TargetAndSenderTests(_NoNetwork):
    def setUp(self):
        super().setUp()
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = os.path.join(tmp.name, "channel_directory.json")

    def _write(self, entries):
        with open(self.path, "w", encoding="utf-8") as f:
            json.dump({"updated_at": "t", "platforms": {"matrix": entries}}, f)

    def test_single_entry_is_the_target(self):
        self._write([{"id": "!test-room:example.invalid", "name": "n", "type": "dm", "thread_id": None}])
        self.assertEqual(N.resolve_matrix_target(self.path), "matrix:!test-room:example.invalid")

    def test_one_dm_among_several_is_chosen(self):
        self._write([{"id": "!a:example.invalid", "type": "room"},
                     {"id": "!b:example.invalid", "type": "dm"}])
        self.assertEqual(N.resolve_matrix_target(self.path), "matrix:!b:example.invalid")

    def test_ambiguous_or_missing_gives_none(self):
        self._write([{"id": "!a:example.invalid", "type": "room"}, {"id": "!b:example.invalid", "type": "room"}])
        self.assertIsNone(N.resolve_matrix_target(self.path))
        self.assertIsNone(N.resolve_matrix_target(self.path + ".missing"))

    def test_hermes_sender_success_passes_body_on_stdin(self):
        done = subprocess.CompletedProcess(args=[], returncode=0, stdout=b'{"success": true}', stderr=b"")
        with mock.patch.object(subprocess, "run", return_value=done) as run:
            result = N.HermesSender("/bin/hermes", "matrix:!x:example.invalid")("本文")
        self.assertTrue(result.ok)
        args, kwargs = run.call_args
        self.assertEqual(args[0][:4], ["/bin/hermes", "send", "--to", "matrix:!x:example.invalid"])
        self.assertEqual(kwargs["input"], "本文".encode("utf-8"))

    def test_hermes_sender_failure_categories(self):
        cases = [
            (subprocess.CompletedProcess([], 1, b"", b""), "rc=1"),
            (subprocess.CompletedProcess([], 0, b"oops", b""), "parse"),
            (subprocess.CompletedProcess([], 0, b'{"success": false}', b""), "rejected"),
        ]
        for done, category in cases:
            with mock.patch.object(subprocess, "run", return_value=done):
                self.assertEqual(N.HermesSender("/bin/hermes", "matrix:!x:e")("本文").category, category)
        with mock.patch.object(subprocess, "run", side_effect=subprocess.TimeoutExpired("x", 1)):
            self.assertEqual(N.HermesSender("/bin/hermes", "matrix:!x:e")("本文").category, "timeout")


if __name__ == "__main__":
    unittest.main()
