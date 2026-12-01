"""Receipt freshness re-read contracts for the WSL capacity guard.

Synthetic receipts and a fake clock only. No WSL, SSH, service or real monitor file is touched.
"""
import json
import pathlib
import tempfile
import shutil
import unittest
from unittest import mock

ROOT = pathlib.Path(__file__).resolve().parents[2]
RUNTIME = ROOT / ".local-notes" / "multichannel-wsl-runtime.py"
PREPARE = ROOT / ".local-notes" / "prepare-multichannel-run.cjs"
NOW_MS = 1_800_000_000_000  # whole seconds, so observed_unix maps to exact millisecond ages
ALLOWED_KEYS = {"stage", "phase", "state", "code", "read", "retries", "age_before_ms",
                "age_after_ms", "age_ms", "violations"}
FIXED_CODES = {"receipt_stale", "receipt_stale_recovered", "runtime_stopped", "observation_timeout",
               "allowed", "rejected"}


def load_runtime():
    import importlib.util
    spec = importlib.util.spec_from_file_location("multichannel_runtime_recovery_test", RUNTIME)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def receipt(age_ms, stop_reason=None, now_ms=NOW_MS):
    # The age is measured against the clock at the moment of the read (now_ms).
    return {"c_free_bytes": 900 * 1024 ** 2, "aggregate_bytes": 1024 ** 2, "production_pg_bytes": 2048,
            "test_pg_bytes": 4096, "bao_bytes": 8192, "stop_reason": stop_reason,
            "observed_unix": (now_ms - age_ms) // 1000}


class FakeTime:
    def __init__(self):
        self.now = NOW_MS / 1000.0
        self.mono = 1000.0
        self.sleeps = []

    def time(self):
        return self.now

    def monotonic(self):
        return self.mono

    def sleep(self, seconds):
        self.sleeps.append(seconds)
        self.now += seconds
        self.mono += seconds


class ReceiptRecoveryContracts(unittest.TestCase):
    def setUp(self):
        if not RUNTIME.exists():
            self.skipTest("local runtime helper is not present in this checkout")
        self.runtime = load_runtime()
        self.clock = FakeTime()
        self.reads = []
        self.script = []
        patches = [
            mock.patch.object(self.runtime, "time", self.clock),
            mock.patch.object(self.runtime, "stable_read", side_effect=self.read_next),
        ]
        for p in patches:
            p.start()
            self.addCleanup(p.stop)

    def read_next(self, *args, **kwargs):
        # Scripted ages; the last scripted value repeats.
        age = self.script.pop(0) if len(self.script) > 1 else self.script[0]
        self.reads.append(age)
        return json.dumps(receipt(age, now_ms=int(self.clock.now * 1000))).encode("ascii")

    def reader(self, deadline=None):
        return self.runtime.ReceiptReader(10000, self.clock.mono + 15 if deadline is None else deadline)

    # (a) stale, then re-read fresh: allowed, with the recovery facts recorded.
    def test_stale_then_fresh_is_recovered_with_retry_count_and_ages(self):
        self.script = [12000, 3000]
        reader = self.reader()
        observed, measurements = reader.read("pre")
        self.assertEqual(observed, int(self.clock.now * 1000) - 3000)
        self.assertEqual(self.clock.sleeps, [2.0])
        self.assertEqual(reader.recovered, [dict(read="pre", retries=1, age_before_ms=12000, age_after_ms=3000)])
        self.assertEqual(reader.retries, 1)
        self.assertEqual(measurements["host_free_bytes"], 900 * 1024 ** 2)

    # (b) stale every time: fails after the bounded number of re-reads, with the last age.
    def test_still_stale_after_limit_fails_with_last_age_and_count(self):
        self.script = [12000]
        reader = self.reader()
        with self.assertRaises(self.runtime.ReceiptStale) as raised:
            reader.read("pre")
        self.assertEqual(str(raised.exception), "receipt_stale")
        self.assertEqual(raised.exception.age_ms, 12000)
        self.assertEqual(raised.exception.detail, dict(read="pre", age_ms=12000))
        self.assertEqual(self.clock.sleeps, [2.0, 2.0, 2.0])
        self.assertEqual(len(self.reads), self.runtime.RECEIPT_RETRY_LIMIT + 1)
        self.assertEqual(reader.recovered, [])

    # (c) a non-null stop_reason is never re-read.
    def test_stopped_runtime_is_rejected_immediately_without_reread(self):
        def stopped(*args, **kwargs):
            self.reads.append("stopped")
            return json.dumps(receipt(1000, stop_reason="x")).encode("ascii")
        with mock.patch.object(self.runtime, "stable_read", side_effect=stopped):
            with self.assertRaises(self.runtime.Rejected) as raised:
                self.reader().read("pre")
        self.assertNotIsInstance(raised.exception, self.runtime.ReceiptStale)
        self.assertEqual(str(raised.exception), "runtime_stopped")
        self.assertEqual(self.reads, ["stopped"])
        self.assertEqual(self.clock.sleeps, [])

    # (d) the 10000 ms threshold is unchanged; a small negative age is not accepted but is re-read.
    def test_threshold_stays_at_ten_seconds_and_negative_age_is_not_accepted(self):
        self.assertEqual(self.runtime.receipt_metrics(receipt(10000), NOW_MS, 10000)[0], NOW_MS - 10000)
        with self.assertRaises(self.runtime.ReceiptStale) as over:
            self.runtime.receipt_metrics(receipt(11000), NOW_MS, 10000)
        self.assertEqual(over.exception.age_ms, 11000)
        with self.assertRaises(self.runtime.ReceiptStale) as negative:
            self.runtime.receipt_metrics(receipt(-1000), NOW_MS, 10000)
        self.assertEqual(negative.exception.age_ms, -1000)
        self.script = [-1000, 1000]
        reader = self.reader()
        observed, _ = reader.read("post")
        self.assertEqual(observed, int(self.clock.now * 1000) - 1000)
        self.assertEqual(reader.recovered, [dict(read="post", retries=1, age_before_ms=-1000, age_after_ms=1000)])

    def test_contract_source_keeps_the_manifest_threshold_and_no_new_limit(self):
        prepare = PREPARE.read_text(encoding="utf-8")
        self.assertIn("max_age_ms: 10000", prepare)
        source = RUNTIME.read_text(encoding="utf-8")
        self.assertIn("ReceiptReader(m['budget']['max_age_ms']", source)
        self.assertNotIn("max_age_ms=", source)

    # (e) total re-read wait is capped across the pre-walk and post-walk reads of one observation.
    def test_total_wait_is_capped_across_both_reads_of_one_observation(self):
        self.script = [12000, 3000]
        reader = self.reader()
        reader.read("pre")
        self.script = [12000]
        with self.assertRaises(self.runtime.ReceiptStale) as raised:
            reader.read("post")
        self.assertEqual(raised.exception.detail, dict(read="post", age_ms=12000))
        self.assertEqual(self.clock.sleeps, [2.0, 2.0, 2.0])
        self.assertLessEqual(sum(self.clock.sleeps), self.runtime.RECEIPT_RETRY_TOTAL_S)
        self.assertEqual(reader.retries, 3)
        self.assertLessEqual(self.runtime.RECEIPT_RETRY_TOTAL_S, 6.0)

    def test_no_wait_when_the_observation_deadline_leaves_no_room(self):
        self.script = [12000]
        with self.assertRaises(self.runtime.ReceiptStale):
            self.reader(deadline=self.clock.mono + 1).read("pre")
        self.assertEqual(self.clock.sleeps, [])
        self.assertEqual(len(self.reads), 1)


class RecoveryEvidenceContracts(unittest.TestCase):
    def setUp(self):
        if not RUNTIME.exists():
            self.skipTest("local runtime helper is not present in this checkout")
        self.runtime = load_runtime()
        self.root = pathlib.Path(tempfile.mkdtemp(prefix="rr"))
        self.addCleanup(lambda: shutil.rmtree(self.root, ignore_errors=True))
        (self.root / "evidence").mkdir()
        self.guard = object.__new__(self.runtime.Guard)
        self.guard.envelope = {"manifest": {}, "policies": {}}
        self.guard.root = self.root
        self.guard.witness = None
        self.guard.admitted = set()

    def lines(self):
        path = self.root / "evidence/capacity.safe.jsonl"
        return [json.loads(line) for line in path.read_text(encoding="ascii").splitlines()]

    def test_rejection_after_recovered_pre_read_records_fixed_safe_lines(self):
        detail = dict(read="post", age_ms=12000, retries=3,
                      recovered=[dict(read="pre", retries=1, age_before_ms=11000, age_after_ms=2000)])
        error = self.runtime.ReceiptStale(12000)
        error.detail = detail
        with mock.patch.object(self.runtime, "observed_bounded", side_effect=error):
            with self.assertRaises(self.runtime.Rejected) as raised:
                self.guard.check("start", "start")
        self.assertEqual(str(raised.exception), "receipt_stale")
        recovered, rejected = self.lines()
        self.assertEqual(recovered, dict(stage="start", phase="start", state="allowed",
                                         code="receipt_stale_recovered", read="pre", retries=1,
                                         age_before_ms=11000, age_after_ms=2000))
        self.assertEqual(rejected, dict(stage="start", phase="start", state="rejected",
                                        code="receipt_stale", read="post", age_ms=12000, retries=3))
        for line in (recovered, rejected):
            self.assertLessEqual(set(line), ALLOWED_KEYS)
            self.assertIn(line["code"], FIXED_CODES)
            for key, value in line.items():
                if isinstance(value, str):
                    self.assertIn(value, FIXED_CODES | {"start", "final", "during", "pre", "post"}, key)
                else:
                    self.assertIs(type(value), int, key)
        text = (self.root / "evidence/capacity.safe.jsonl").read_text(encoding="ascii")
        self.assertNotIn(str(self.root), text)
        self.assertNotIn("/", text)

    def test_recovered_lines_are_written_before_the_bridge_runs(self):
        # An empty policy map stops the check right after the observation, before any bridge call.
        observation = dict(observed_at_ms=NOW_MS - 3000, policy_match=1, measurements={})
        recovered = [dict(read="post", retries=2, age_before_ms=12000, age_after_ms=3000)]
        with mock.patch.object(self.runtime, "observed_bounded", return_value=(observation, recovered)):
            with self.assertRaises(KeyError):
                self.guard.check("final", "final")
        (line,) = self.lines()
        self.assertEqual(line, dict(stage="final", phase="final", state="allowed",
                                    code="receipt_stale_recovered", read="post", retries=2,
                                    age_before_ms=12000, age_after_ms=3000))

    def test_non_stale_rejection_writes_only_its_fixed_code(self):
        with mock.patch.object(self.runtime, "observed_bounded",
                               side_effect=self.runtime.Rejected("observation_timeout")):
            with self.assertRaises(self.runtime.Rejected):
                self.guard.check("during", "during")
        (line,) = self.lines()
        self.assertEqual(line, dict(stage="during", phase="during", state="rejected",
                                    code="observation_timeout"))


if __name__ == "__main__":
    unittest.main()
