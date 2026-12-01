"""k22_encrypted_dump.py の単体テスト。外部コマンド（ssh・age・pg_restore など）は偽物に差し替える。

偽物は一時ディレクトリの bin/ に置き、PATH で見つけさせる。合成データだけを使い、本番にも実在の DB にも接続しない。
試験の対象は、スクリプトの組み立て（呼び出しの引数、パイプ、ファイルの権限と名前、状態ファイル、保持、終了コード）。
実際の ssh・age・PostgreSQL での動作は、実機で 1 回実行して確かめる（docs/recovery.md）。
"""
from __future__ import annotations

import datetime as dt
import hashlib
import io
import json
import os
import stat
import sys
import tempfile
import time
import unittest
from contextlib import redirect_stdout
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))

import k22_encrypted_dump as K  # noqa: E402

REMOTE = ROOT / "scripts" / "ops" / "k22_encrypted_dump_remote.py"

FAKE_TOOL = r'''#!%(python)s
import json, os, sys, time
name = os.path.basename(sys.argv[0])
argv = sys.argv[1:]
env = os.environ
log = env.get("FAKE_LOG")

def record(**extra):
    if log:
        with open(log, "a") as fh:
            fh.write(json.dumps(dict(tool=name, argv=argv, **extra)) + "\n")

tables = json.loads(env.get("FAKE_TABLES", "{}"))
restored = json.loads(env.get("FAKE_RESTORED", env.get("FAKE_TABLES", "{}")))
mode = env.get("FAKE_MODE", "ok")

if name == "ssh":
    program = sys.stdin.read()
    record(program_has_snapshot="pg_export_snapshot" in program, program_len=len(program))
    err = sys.stderr
    if mode == "ssh_fail":
        err.write("ssh: connect to host 10.1.2.3 port 22: Connection refused\n")
        sys.exit(255)
    err.write("TIME|session_start|100.000\n")
    err.write("SNAPTIME|2026-11-25T01:02:03Z\nVERSION|17.10 - Test\nDBBYTES|123456\n")
    err.write("IDLE_TX_TIMEOUT|0\nSTMT_TIMEOUT|0\n")
    err.write("TXN_READ_ONLY|%%s\n" %% ("off" if mode == "writable" else "on"))
    if mode != "counts_missing":
        for k, v in sorted(tables.items()):
            err.write("CNT|%%s|%%d\n" %% (k, v))
    err.write("COUNT_TABLES|%%d\n" %% (0 if mode == "counts_missing" else len(tables)))
    err.write("TIME|counts_done|101.000\n")
    if mode == "dump_fail":
        err.write('pg_dump: error: connection to server on socket "/run/x/.s.PGSQL.55434" failed\n')
        err.write("DUMP_RC|1\nPSQL_RC|0\n")
        sys.exit(1)
    sys.stdout.buffer.write(b"PGDMP" + b"x" * int(env.get("FAKE_DUMP_BYTES", "4096")))
    sys.stdout.buffer.flush()
    err.write("TIME|dump_done|121.500\nDUMP_RC|0\nPSQL_RC|0\n")
    sys.exit(0)

if name == "age":
    if "-d" in argv:
        key = argv[argv.index("-i") + 1]
        record()
        if open(key).read().strip() == "wrong":
            sys.exit(1)
        data = open(argv[-1], "rb").read()
        assert data.startswith(b"FAKEAGE\n")
        try:
            sys.stdout.buffer.write(data[8:])
            sys.stdout.buffer.flush()
        except BrokenPipeError:
            os._exit(141)
        sys.exit(0)
    out = argv[argv.index("-o") + 1]
    record(recipient_file=argv[argv.index("-R") + 1])
    payload = sys.stdin.buffer.read()
    if mode == "age_fail":
        sys.stderr.write("age: error: failed to write output\n")
        sys.exit(1)
    with open(out, "wb") as fh:
        fh.write(b"FAKEAGE\n" + payload)
    sys.exit(0)

if name == "initdb":
    d = argv[argv.index("-D") + 1]
    record()
    if mode == "initdb_fail":
        sys.exit(1)
    os.makedirs(d, exist_ok=True)
    open(os.path.join(d, "postgresql.conf"), "w").write("# fake\n")
    sys.exit(0)

if name == "pg_ctl":
    d = argv[argv.index("-D") + 1]
    action = argv[-1]
    record(action=action, mode_flag=(argv[argv.index("-m") + 1] if "-m" in argv else None))
    pid = os.path.join(d, "postmaster.pid")
    if action == "start":
        open(pid, "w").write("1\n")
    elif action == "stop" and os.path.exists(pid):
        os.unlink(pid)
    sys.exit(0)

if name == "createdb":
    record()
    sys.exit(0)

if name == "pg_restore":
    data = sys.stdin.buffer.read()
    assert not data.startswith(b"FAKEAGE"), "decrypt した後の平文でなければならない"
    if not data.startswith(b"PGDMP"):
        sys.stderr.write("pg_restore: error: did not find magic string in file header\n")
        sys.exit(1)
    if "-l" in argv:
        record(stdin_bytes=len(data))
        sys.stdout.write("; Archive created at fake\n")
        sys.stdout.write("1; 3079 100 EXTENSION - pg_tde postgres\n")
        sys.stdout.write("2; 0 0 COMMENT - EXTENSION pg_tde \n")
        sys.stdout.write("3; 0 0 ACL public FUNCTION pg_tde_x() postgres\n")
        sys.stdout.write("4; 1259 200 TABLE public a postgres\n")
        sys.exit(0)
    toc = open(argv[argv.index("-L") + 1]).read()
    record(stdin_bytes=len(data), toc=toc, flags=[a for a in argv if a.startswith("--")])
    if mode == "restore_error":
        sys.stderr.write('pg_restore: error: could not execute query: ERROR:  relation "public.a" does not exist\n')
        sys.exit(1)
    sys.exit(0)

if name == "psql":
    sql = sys.stdin.read()
    record(sql_kind=("tables" if "pg_class" in sql else "counts"))
    if "pg_class" in sql:
        for k in sorted(restored):
            print("TBL|" + k)
    else:
        for k in sorted(restored):
            print("CNT|%%s|%%d" %% (k, restored[k]))
    sys.exit(0)

sys.exit(99)
''' % {"python": sys.executable}

FAKE_REMOTE_PSQL = r'''#!%(python)s
import json, os, sys
log = os.environ["FAKE_LOG"]
def rec(**kw):
    with open(log, "a") as fh:
        fh.write(json.dumps(kw) + "\n")
buf = []
for line in sys.stdin:
    line = line.rstrip("\n")
    if line == "\\q":
        break
    if line.startswith("\\echo "):
        sql = " ".join(buf); buf = []
        rec(tool="psql", sql=sql[:60])
        if "pg_export_snapshot" in sql:
            print("SNAP|00000003-0000001B-1")
        if "SNAPTIME" in sql:
            print("SNAPTIME|2026-11-25T01:02:03Z"); print("VERSION|17.10"); print("DBBYTES|1")
            print("IDLE_TX_TIMEOUT|0"); print("STMT_TIMEOUT|0"); print("TXN_READ_ONLY|on")
        if "pg_class" in sql:
            print("TBL|public|a"); print("TBL|public|b")
        if "CNT|" in sql:
            print("CNT|public.a|3"); print("CNT|public.b|5")
        print(line[len("\\echo "):], flush=True)
    else:
        buf.append(line)
rec(tool="psql", event="eof")
''' % {"python": sys.executable}

FAKE_REMOTE_PG_DUMP = r'''#!%(python)s
import json, os, sys
log = os.environ["FAKE_LOG"]
snap = [a for a in sys.argv if a.startswith("--snapshot=")]
with open(log, "a") as fh:
    fh.write(json.dumps(dict(tool="pg_dump", event="start", snapshot=snap, argv_flags=[a for a in sys.argv[1:] if a.startswith("--") and "dbname" not in a])) + "\n")
sys.stdout.buffer.write(b"PGDMP-REMOTE")
sys.stdout.buffer.flush()
with open(log, "a") as fh:
    fh.write(json.dumps(dict(tool="pg_dump", event="end")) + "\n")
''' % {"python": sys.executable}

TABLES = {"public.a": 3, "public.b": 5, "app.c": 0}


def write_exec(path: Path, text: str) -> None:
    path.write_text(text, encoding="utf-8")
    path.chmod(0o755)


class Base(unittest.TestCase):
    def setUp(self):
        # ダンプの置き場の日付は端末の時刻帯で決まる。試験は UTC に固定する
        old_tz = os.environ.get("TZ")
        os.environ["TZ"] = "UTC"
        time.tzset()
        self.addCleanup(self._restore_tz, old_tz)
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)
        self.addCleanup(self._tmp.cleanup)
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        for name in ("ssh", "age", "initdb", "pg_ctl", "createdb", "pg_restore", "psql"):
            write_exec(self.bin / name, FAKE_TOOL)
        self.out = self.tmp / "home"
        self.out.mkdir()
        self.state = self.tmp / "state"
        self.shm = self.tmp / "shm"
        self.shm.mkdir()
        self.log = self.tmp / "calls.jsonl"
        self.recipient = self.tmp / "recipient.pub"
        self.recipient.write_text("age1" + "q" * 58 + "\n")
        self.identity = self.tmp / "identity.key"
        self.identity.write_text("AGE-SECRET-KEY-FAKE\n")
        self.now = 1795305112.0  # 2026-11-21T23:51:52Z

    @staticmethod
    def _restore_tz(old_tz):
        if old_tz is None:
            os.environ.pop("TZ", None)
        else:
            os.environ["TZ"] = old_tz
        time.tzset()

    def env(self, **extra):
        env = {"PATH": str(self.bin), "FAKE_LOG": str(self.log), "FAKE_TABLES": json.dumps(TABLES)}
        env.update(extra)
        return env

    def common(self):
        return ["--out-root", str(self.out), "--status-file", str(self.state / "status.json"),
                "--lock-file", str(self.state / "lock")]

    def run_main(self, argv, environ=None, now=None):
        buf = io.StringIO()
        with redirect_stdout(buf):
            code = K.main(argv, environ=environ if environ is not None else self.env(),
                          now=lambda: now if now is not None else self.now)
        return code, buf.getvalue()

    def dump(self, now=None, **env):
        return self.run_main(["dump", *self.common(), "--recipient", str(self.recipient)], self.env(**env), now)

    def verify(self, **env):
        return self.run_main(["verify", *self.common(), "--identity", str(self.identity), "--scratch-root",
                              str(self.shm), "--min-shm-mib", "0"], self.env(**env))

    def status(self):
        return json.loads((self.state / "status.json").read_text())

    def calls(self, tool=None):
        if not self.log.exists():
            return []
        rows = [json.loads(ln) for ln in self.log.read_text().splitlines()]
        return [r for r in rows if tool is None or r["tool"] == tool]

    def dump_files(self):
        return sorted(p for d in self.out.glob("slacklogger-backup-*") for p in d.iterdir())


class DumpTests(Base):
    def test_success_writes_names_modes_and_status(self):
        code, text = self.dump()
        self.assertEqual(code, 0, text)
        day = time.strftime("%Y%m%d", time.localtime(self.now))
        d = self.out / ("slacklogger-backup-" + day)
        self.assertEqual(stat.S_IMODE(d.stat().st_mode), 0o700)
        names = sorted(p.name for p in d.iterdir())
        base = "k22-20261121T235152Z"
        self.assertEqual(names, [base + ".counts.txt", base + ".pgdump.age", base + ".pgdump.age.sha256"])
        for p in d.iterdir():
            self.assertEqual(stat.S_IMODE(p.stat().st_mode), 0o600, p.name)
        dump = d / (base + ".pgdump.age")
        digest = hashlib.sha256(dump.read_bytes()).hexdigest()
        self.assertEqual((d / (base + ".pgdump.age.sha256")).read_text(), "%s  %s.pgdump.age\n" % (digest, base))
        counts = (d / (base + ".counts.txt")).read_text().splitlines()
        self.assertIn("# snapshot_utc=2026-11-25T01:02:03Z server=17.10 - Test", counts)
        self.assertIn("# dump=%s.pgdump.age sha256=%s" % (base, digest), counts)
        self.assertEqual([c for c in counts if not c.startswith("#")], ["app.c\t0", "public.a\t3", "public.b\t5"])
        # 暗号化されている（ダンプの先頭の平文は残らない）。.partial も残らない
        self.assertTrue(dump.read_bytes().startswith(b"FAKEAGE\n"))
        self.assertFalse(any(n.endswith(".partial") for n in names))
        st = self.status()["dump"]
        self.assertEqual((st["result"], st["tables"], st["rows"], st["file"]), ("ok", 3, 8, base + ".pgdump.age"))
        self.assertEqual(st["last_success_utc"], "2026-11-21T23:51:52Z")
        self.assertEqual(st["sha256_prefix"], digest[:12])
        self.assertIsNone(st["failure"])
        self.assertEqual(stat.S_IMODE((self.state / "status.json").stat().st_mode), 0o600)
        self.assertIn("result=ok file=%s.pgdump.age" % base, text)

    def test_ssh_gets_remote_program_on_stdin_and_age_gets_recipient_file(self):
        self.assertEqual(self.dump()[0], 0)
        ssh = self.calls("ssh")[0]
        self.assertEqual(ssh["argv"][-2:], ["slacklogger-wsl", "python3 -I -"])
        self.assertIn("BatchMode=yes", ssh["argv"])
        self.assertTrue(ssh["program_has_snapshot"])
        age = self.calls("age")[0]
        self.assertEqual(age["recipient_file"], str(self.recipient))
        self.assertNotIn("-r", age["argv"])

    def test_remote_failure_leaves_no_dump_and_hides_raw_errors(self):
        code, text = self.dump(FAKE_MODE="dump_fail")
        self.assertEqual(code, 1)
        self.assertEqual(self.dump_files(), [])
        st = self.status()["dump"]
        self.assertEqual((st["result"], st["failure"]["phase"]), ("failed", "remote_failed"))
        blob = json.dumps(self.status()) + text
        self.assertNotIn(".s.PGSQL", blob)
        self.assertNotIn("55434", blob)
        self.assertIn("<id>", blob)
        self.assertNotIn("last_success_utc", st)

    def test_failure_keeps_the_previous_success_in_status(self):
        self.assertEqual(self.dump()[0], 0)
        code, _ = self.dump(now=self.now + 86400, FAKE_MODE="dump_fail")
        self.assertEqual(code, 1)
        st = self.status()["dump"]
        self.assertEqual(st["result"], "failed")
        self.assertEqual(st["last_success_utc"], "2026-11-21T23:51:52Z")
        self.assertEqual(st["last_attempt_utc"], "2026-11-22T23:51:52Z")
        self.assertEqual(len([p for p in self.dump_files() if p.name.endswith(".pgdump.age")]), 1)

    def test_ssh_failure_is_reported_without_the_address(self):
        code, text = self.dump(FAKE_MODE="ssh_fail")
        self.assertEqual(code, 1)
        self.assertEqual(self.status()["dump"]["failure"]["phase"], "remote_failed")
        self.assertNotIn("10.1.2.3", json.dumps(self.status()) + text)
        self.assertEqual(self.dump_files(), [])

    def test_age_failure_removes_partial(self):
        code, _ = self.dump(FAKE_MODE="age_fail")
        self.assertEqual(code, 1)
        self.assertEqual(self.dump_files(), [])

    def test_snapshot_must_be_read_only(self):
        code, _ = self.dump(FAKE_MODE="writable")
        self.assertEqual(code, 1)
        self.assertEqual(self.status()["dump"]["failure"]["phase"], "snapshot_not_read_only")
        self.assertEqual(self.dump_files(), [])

    def test_missing_counts_fail(self):
        code, _ = self.dump(FAKE_MODE="counts_missing")
        self.assertEqual(code, 1)
        self.assertEqual(self.status()["dump"]["failure"]["phase"], "counts_incomplete")

    def test_tiny_dump_is_rejected(self):
        code, _ = self.dump(FAKE_DUMP_BYTES="1")
        self.assertEqual(code, 1)
        self.assertEqual(self.status()["dump"]["failure"]["phase"], "dump_too_small")
        self.assertEqual(self.dump_files(), [])

    def test_prerequisites_exit_2_and_change_nothing(self):
        (self.bin / "age").unlink()
        code, text = self.dump()
        self.assertEqual(code, 2)
        self.assertIn("age_missing", text)
        self.assertFalse((self.state / "status.json").exists())
        self.assertEqual(self.calls(), [])
        write_exec(self.bin / "age", FAKE_TOOL)
        self.recipient.write_text("not-a-recipient\n")
        code, text = self.dump()
        self.assertEqual(code, 2)
        self.assertIn("recipient_invalid", text)
        self.assertNotIn("not-a-recipient", text)
        self.assertEqual(self.calls(), [])

    def test_free_space_is_checked_before_connecting(self):
        code, text = self.run_main(["dump", *self.common(), "--recipient", str(self.recipient),
                                    "--min-free-mib", str(1 << 40)])
        self.assertEqual(code, 2)
        self.assertIn("disk_space", text)
        self.assertEqual(self.calls(), [])

    def test_second_instance_is_refused(self):
        lock = K.Lock(self.state / "lock")
        self.assertTrue(lock.acquire())
        try:
            code, text = self.dump()
        finally:
            lock.release()
        self.assertEqual(code, 4)
        self.assertIn("busy", text)
        self.assertEqual(self.calls(), [])

    def test_prune_runs_after_success_and_status_has_it(self):
        for i in range(10):
            self.assertEqual(self.dump(now=self.now + i * 86400)[0], 0)
        # 10 日分のうち、日次は直近 7 日、残り 3 日は週ごとの最新 2 本（11-22 の週と 11-23 の週）
        dumps = sorted(p.parent.name[-8:] for p in self.dump_files() if p.name.endswith(".pgdump.age"))
        self.assertEqual(len(dumps), 9)
        self.assertEqual(dumps[:2], ["20261122", "20261123"])
        self.assertEqual(self.status()["prune"]["kept"], 9)


class RetentionTests(unittest.TestCase):
    def test_select_keep_daily_and_weekly(self):
        # 2026-10-01 から 2026-11-25 まで毎日 1 本（2026-11-25 は水曜）
        start = dt.date(2026, 10, 1)
        sets = []
        for i in range(56):
            day = start + dt.timedelta(days=i)
            sets.append((day, "%sT040000Z" % day.strftime("%Y%m%d")))
        keep = K.select_keep(sets, 7, 4)
        days = sorted(dt.datetime.strptime(ts[:8], "%Y%m%d").date() for ts in keep)
        self.assertEqual(len(days), 11)
        self.assertEqual(days[-7:], [dt.date(2026, 11, d) for d in range(19, 26)])
        # 週次: 日次（11-19 以降）より前のうち、直近 4 つの ISO 週の最新 1 本（11-18 水、11-15 日、11-08 日、11-01 日）
        self.assertEqual(days[:4], [dt.date(2026, 11, 1), dt.date(2026, 11, 8), dt.date(2026, 11, 15), dt.date(2026, 11, 18)])

    def test_two_dumps_in_one_day_keep_the_newest(self):
        d = dt.date(2026, 11, 25)
        keep = K.select_keep([(d, "20261125T040000Z"), (d, "20261125T090000Z")], 7, 4)
        self.assertEqual(keep, {"20261125T090000Z"})

    def test_few_dumps_are_all_kept(self):
        d = dt.date(2026, 11, 25)
        self.assertEqual(K.select_keep([(d, "20261125T040000Z")], 7, 4), {"20261125T040000Z"})
        self.assertEqual(K.select_keep([], 7, 4), set())


class PruneTests(Base):
    def make_set(self, day: str, ts: str, mtime: float | None = None, parts=(".pgdump.age", ".pgdump.age.sha256", ".counts.txt")):
        d = self.out / ("slacklogger-backup-" + day)
        d.mkdir(mode=0o700, exist_ok=True)
        for suffix in parts:
            p = d / ("k22-%s%s" % (ts, suffix))
            p.write_bytes(b"x")
            if mtime is not None:
                os.utime(p, (mtime, mtime))
        return d

    def prune(self, *extra):
        return self.run_main(["prune", *self.common(), *extra])

    def test_old_dumps_and_unmanaged_directories(self):
        # 管理対象外: 別の形のダンプ・鍵のあるディレクトリには触れない
        old = self.out / "slacklogger-backup-20261022"
        old.mkdir()
        (old / "k22-20261022T101400Z.pgdump.age").write_bytes(b"old")
        (old / "identity.txt").write_text("secret")
        other = self.out / "slacklogger-backup-20261031"
        other.mkdir()
        (other / "k22-pre-stop-20261031T195312.dump.age").write_bytes(b"x")
        start = dt.date(2026, 11, 1)
        for i in range(25):
            day = start + dt.timedelta(days=i)
            self.make_set(day.strftime("%Y%m%d"), "%sT040000Z" % day.strftime("%Y%m%d"))
        code, text = self.prune("--dry-run")
        self.assertEqual(code, 0, text)
        self.assertEqual(len(list(self.out.glob("slacklogger-backup-2026112*/*.pgdump.age"))), 6)
        self.assertIn("would_remove=", text)
        self.assertIn("unmanaged_dirs=2", text)
        code, text = self.prune()
        self.assertEqual(code, 0, text)
        kept = sorted(p.parent.name[-8:] for p in self.out.glob("slacklogger-backup-*/k22-*.pgdump.age") if p.parent.name > "slacklogger-backup-20261100")
        self.assertEqual(len(kept), 11)
        self.assertEqual(kept[-1], "20261125")
        # 10-22 と 10-31 はそのまま
        self.assertEqual(sorted(p.name for p in old.iterdir()), ["identity.txt", "k22-20261022T101400Z.pgdump.age"])
        self.assertEqual([p.name for p in other.iterdir()], ["k22-pre-stop-20261031T195312.dump.age"])
        # 消した組のディレクトリは空になって消える（空のディレクトリは残らない）
        self.assertTrue(all(any(d.iterdir()) for d in self.out.glob("slacklogger-backup-*")))
        self.assertFalse((self.out / "slacklogger-backup-20261102").exists())

    def test_sets_are_removed_as_a_whole(self):
        for i in range(9):
            day = (dt.date(2026, 11, 17) + dt.timedelta(days=i)).strftime("%Y%m%d")
            self.make_set(day, day + "T040000Z")
        self.assertEqual(self.prune()[0], 0)
        # 日次 7 日（11-19〜11-25）は残り、11-17・11-18 は同じ週（月・火）なので週次の最新 1 本（11-18）だけ残る
        self.assertTrue((self.out / "slacklogger-backup-20261125" / "k22-20261125T040000Z.pgdump.age").exists())
        self.assertFalse((self.out / "slacklogger-backup-20261117").exists())
        self.assertTrue((self.out / "slacklogger-backup-20261118" / "k22-20261118T040000Z.counts.txt").exists())
        self.assertTrue((self.out / "slacklogger-backup-20261118" / "k22-20261118T040000Z.pgdump.age.sha256").exists())

    def test_stale_partials_are_removed_but_fresh_ones_stay(self):
        self.make_set("20261125", "20261125T040000Z")
        self.make_set("20261124", "20261124T040000Z", mtime=self.now - 3 * 86400, parts=(".pgdump.age.partial", ".counts.txt"))
        self.make_set("20261123", "20261123T040000Z", mtime=self.now, parts=(".pgdump.age.partial",))
        code, _ = self.run_main(["prune", *self.common()], now=self.now + 1)
        self.assertEqual(code, 0)
        self.assertFalse((self.out / "slacklogger-backup-20261124").exists())
        self.assertTrue((self.out / "slacklogger-backup-20261123" / "k22-20261123T040000Z.pgdump.age.partial").exists())
        self.assertTrue((self.out / "slacklogger-backup-20261125" / "k22-20261125T040000Z.pgdump.age").exists())

    def test_symlinked_directory_is_not_followed(self):
        target = self.tmp / "elsewhere"
        target.mkdir()
        (target / "k22-20200101T000000Z.pgdump.age").write_bytes(b"x")
        os.symlink(target, self.out / "slacklogger-backup-20200101")
        self.make_set("20261125", "20261125T040000Z")
        self.assertEqual(self.prune()[0], 0)
        self.assertTrue((target / "k22-20200101T000000Z.pgdump.age").exists())


class VerifyTests(Base):
    def dumped(self):
        self.assertEqual(self.dump()[0], 0)

    def test_match_reports_counts_and_cleans_up(self):
        self.dumped()
        code, text = self.verify()
        self.assertEqual(code, 0, text)
        self.assertIn("result=match", text)
        self.assertIn("tables=3/3 rows=8/8 mismatched=0 restore_errors=0", text)
        st = self.status()["verify"]
        self.assertEqual((st["result"], st["tables_restored"], st["rows_restored"], st["mismatched_tables"]), ("match", 3, 8, 0))
        self.assertEqual(st["excluded_toc_entries"], 3)
        self.assertEqual(st["last_match_utc"], "2026-11-21T23:51:52Z")
        self.assertEqual(list(self.shm.iterdir()), [])
        restore = [c for c in self.calls("pg_restore") if "toc" in c][0]
        # pg_tde の 3 エントリは外し、表は残す。平文のダンプは pipe で渡る（ファイルに置かない）
        lines = restore["toc"].splitlines()
        self.assertEqual(sum(1 for ln in lines if ln.startswith(";") and "pg_tde" in ln), 3)
        self.assertIn("4; 1259 200 TABLE public a postgres", lines)
        for flag in ("--no-owner", "--no-privileges", "--no-table-access-method"):
            self.assertIn(flag, restore["flags"])
        self.assertEqual(restore["stdin_bytes"], 4096 + 5)
        self.assertEqual([p for p in self.out.rglob("*") if p.name.endswith(".dump") or p.name.endswith(".sql")], [])

    def test_count_mismatch_exits_3_and_names_the_table(self):
        self.dumped()
        code, text = self.verify(FAKE_RESTORED=json.dumps({"public.a": 3, "public.b": 4, "app.c": 0}))
        self.assertEqual(code, 3, text)
        self.assertIn("result=mismatch", text)
        self.assertIn("mismatched_table=public.b", text)
        st = self.status()["verify"]
        self.assertEqual((st["result"], st["mismatched_tables"]), ("mismatch", 1))
        self.assertNotIn("last_match_utc", st)
        self.assertEqual(list(self.shm.iterdir()), [])

    def test_missing_table_is_a_mismatch(self):
        self.dumped()
        code, text = self.verify(FAKE_RESTORED=json.dumps({"public.a": 3, "app.c": 0}))
        self.assertEqual(code, 3, text)
        self.assertEqual(self.status()["verify"]["missing_tables"], 1)

    def test_restore_errors_are_a_mismatch_with_sanitized_summary(self):
        self.dumped()
        code, text = self.verify(FAKE_MODE="restore_error")
        self.assertEqual(code, 3, text)
        self.assertIn("restore_error=1 x pg_restore: error: could not execute query: ERROR:  relation \"<id>\" does not exist", text)
        self.assertEqual(self.status()["verify"]["restore_errors"], 1)

    def test_tampered_dump_fails_before_restore(self):
        self.dumped()
        dump = next(self.out.glob("slacklogger-backup-*/*.pgdump.age"))
        dump.write_bytes(dump.read_bytes() + b"x")
        code, text = self.verify()
        self.assertEqual(code, 1, text)
        self.assertEqual(self.status()["verify"]["failure"]["phase"], "sha256_mismatch")
        self.assertEqual(self.calls("initdb"), [])
        self.assertEqual(list(self.shm.iterdir()), [])

    def test_initdb_failure_cleans_the_scratch_directory(self):
        self.dumped()
        code, _ = self.verify(FAKE_MODE="initdb_fail")
        self.assertEqual(code, 1)
        self.assertEqual(self.status()["verify"]["failure"]["phase"], "initdb_failed")
        self.assertEqual(list(self.shm.iterdir()), [])

    def test_missing_tool_or_key_exits_2(self):
        self.dumped()
        (self.bin / "pg_restore").unlink()
        code, text = self.verify()
        self.assertEqual(code, 2)
        self.assertIn("pg_restore", text)
        write_exec(self.bin / "pg_restore", FAKE_TOOL)
        self.identity.unlink()
        self.assertEqual(self.verify()[0], 2)

    def test_scratch_space_is_checked(self):
        self.dumped()
        code, text = self.run_main(["verify", *self.common(), "--identity", str(self.identity), "--scratch-root",
                                    str(self.shm), "--min-shm-mib", str(1 << 40)])
        self.assertEqual(code, 2)
        self.assertIn("scratch_space", text)

    def test_stale_scratch_from_a_crashed_run_is_removed(self):
        self.dumped()
        stale = self.shm / (K.SCRATCH_PREFIX + "abc123")
        (stale / "data").mkdir(parents=True)
        (stale / "data" / "postmaster.pid").write_text("1\n")
        other = self.shm / "unrelated"
        other.mkdir()
        code, text = self.verify()
        self.assertEqual(code, 0, text)
        self.assertEqual(self.status()["verify"]["stale_scratch_removed"], 1)
        self.assertFalse(stale.exists())
        self.assertTrue(other.exists())
        self.assertIn("immediate", [c["mode_flag"] for c in self.calls("pg_ctl")])

    def test_verifies_the_newest_dump_by_default(self):
        self.dumped()
        self.assertEqual(self.dump(now=self.now + 86400)[0], 0)
        code, _ = self.verify()
        self.assertEqual(code, 0)
        self.assertEqual(self.status()["verify"]["file"], "k22-20261122T235152Z.pgdump.age")

    def test_wrong_key_fails_toc(self):
        self.dumped()
        self.identity.write_text("wrong\n")
        code, _ = self.verify()
        self.assertEqual(code, 1)
        self.assertEqual(self.status()["verify"]["failure"]["phase"], "toc_failed")
        self.assertEqual(list(self.shm.iterdir()), [])


class RemoteProgramTests(unittest.TestCase):
    """07PC 側のプログラムを、偽の psql・pg_dump で動かして、手順（スナップショットを開いたまま dump する）を確かめる。"""

    def test_dump_runs_inside_the_open_snapshot_session(self):
        import subprocess
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            pgbin = tmp / "pgbin"
            pgbin.mkdir()
            write_exec(pgbin / "psql", FAKE_REMOTE_PSQL)
            write_exec(pgbin / "pg_dump", FAKE_REMOTE_PG_DUMP)
            log = tmp / "log.jsonl"
            env = dict(os.environ, K22_DUMP_PG_BIN=str(pgbin), FAKE_LOG=str(log))
            r = subprocess.run([sys.executable, "-I", str(REMOTE)], capture_output=True, env=env, timeout=60)
            self.assertEqual(r.returncode, 0, r.stderr.decode())
            self.assertEqual(r.stdout, b"PGDMP-REMOTE")  # 標準出力は dump だけ
            err = r.stderr.decode().splitlines()
            self.assertIn("CNT|public.a|3", err)
            self.assertIn("CNT|public.b|5", err)
            self.assertIn("COUNT_TABLES|2", err)
            self.assertIn("TXN_READ_ONLY|on", err)
            self.assertIn("DUMP_RC|0", err)
            self.assertIn("PSQL_RC|0", err)
            rows = [json.loads(ln) for ln in log.read_text().splitlines()]
            seq = [(r.get("tool"), r.get("event") or r.get("sql", "")[:24]) for r in rows]
            names = [s[1] for s in seq]
            self.assertEqual(names[0], "BEGIN ISOLATION LEVEL RE")
            i_snap = next(i for i, r in enumerate(rows) if "pg_export_snapshot" in r.get("sql", ""))
            i_start = next(i for i, r in enumerate(rows) if r.get("event") == "start")
            i_end = next(i for i, r in enumerate(rows) if r.get("event") == "end")
            i_rollback = next(i for i, r in enumerate(rows) if r.get("sql", "").startswith("ROLLBACK"))
            self.assertLess(i_snap, i_start)
            self.assertLess(i_end, i_rollback)  # セッションは dump が終わるまで開いたまま
            start = rows[i_start]
            self.assertEqual(start["snapshot"], ["--snapshot=00000003-0000001B-1"])
            self.assertIn("--format=custom", start["argv_flags"])
            self.assertTrue(rows[0]["sql"].endswith("READ ONLY;") or "READ ONLY" in rows[0]["sql"])


if __name__ == "__main__":
    unittest.main()
