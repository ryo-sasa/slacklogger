"""pc06_cleanup_delete.py の試験。合成のファイルだけを使う。

ssh は偽物にして、遠隔側のプログラムをこの機械で実行する。06PC のパスは PC06_DELETE_PREFIX で一時ディレクトリの
下に置き換える。作成時刻は実物を使えないので、PC06_DELETE_BIRTHS のファイルで与える。
"""
from __future__ import annotations

import datetime
import fnmatch
import io
import json
import os
import runpy
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))

import pc06_cleanup_delete as D  # noqa: E402

REMOTE = runpy.run_path(str(ROOT / "scripts" / "ops" / "pc06_cleanup_delete_remote.py"), run_name="loaded")
HOME = "/home/slackdev"
SRV = "/srv/slacklogger"
TODAY = datetime.datetime(2026, 11, 27, 14, 0, tzinfo=datetime.timezone(datetime.timedelta(hours=9))).timestamp()
# 合成のファイルの更新時刻。試験を実行する日に関係なく、止める日より前にする。
OLD = datetime.datetime(2026, 11, 1, tzinfo=datetime.timezone(datetime.timedelta(hours=9))).timestamp()
SOURCES = [p for p in REMOTE["KEEP_UNTIL_RELEASED"] if "/projects/" in p]
AGE_DIR = os.path.expanduser("~/.local/share/slacklogger-ops/age/bin")
SEARCH_PATH = os.environ.get("PATH", "") + os.pathsep + AGE_DIR
AGE = shutil.which("age", path=SEARCH_PATH)
AGE_KEYGEN = shutil.which("age-keygen", path=SEARCH_PATH)

FAKE_SSH = r'''#!%(python)s
import os, subprocess, sys
command = sys.argv[-1]
host = sys.argv[-2]
if command.endswith("python3 -I -"):
    root = command.startswith("wsl ")
    if root != (host == "slacklogger06-win"):
        sys.exit(9)
    if os.environ.get("FAKE_SSH_CORRUPT"):
        # 途中で 1 バイト変わった。
        done = subprocess.run([%(python)r, "-I", "-"], capture_output=True)
        data = bytearray(done.stdout)
        if len(data) > 2000:
            data[1500] ^= 1
        sys.stdout.buffer.write(bytes(data))
        sys.stderr.buffer.write(done.stderr)
        sys.exit(done.returncode)
    os.execv(%(python)r, [%(python)r, "-I", "-"])
sys.exit(8)
'''

# 指定したパスだけ失敗する rm。FAKE_RM_ON のパスを消すときは、先に FAKE_RM_HOOK を実行する。
FAKE_RM = r'''#!%(python)s
import os, sys
if sys.argv[-1].endswith(os.environ.get("FAKE_RM_FAIL", "\0")):
    sys.exit(1)
if sys.argv[-1].endswith(os.environ.get("FAKE_RM_ON", "\0")):
    exec(os.environ["FAKE_RM_HOOK"])
os.execv(%(rm)r, [%(rm)r] + sys.argv[1:])
'''

FAKE_TAR = r'''#!%(python)s
import os, subprocess, sys
if os.environ.get("FAKE_TAR_FAIL"):
    sys.stdout.buffer.write(b"partial")
    sys.exit(2)
if os.environ.get("FAKE_TAR_TOUCH"):
    # 写し終わった後、確かめる前にデータが変わる。
    code = subprocess.run([%(tar)r] + sys.argv[1:]).returncode
    open(os.environ["FAKE_TAR_TOUCH"], "a").write("changed\\n")
    sys.exit(code)
if os.environ.get("FAKE_TAR_SWAP"):
    # tar が読む間だけ中身が違い、前後の名前・大きさ・更新時刻は同じ。
    path = os.environ["FAKE_TAR_SWAP"]
    before, data = os.stat(path), open(path, "rb").read()
    open(path, "wb").write(data + b"x")
    code = subprocess.run([%(tar)r] + sys.argv[1:]).returncode
    open(path, "wb").write(data)
    os.utime(path, ns=(before.st_atime_ns, before.st_mtime_ns))
    sys.exit(code)
os.execv(%(tar)r, [%(tar)r] + sys.argv[1:])
'''

FAKE_LSCLUSTERS = r'''#!%(python)s
import sys
sys.stdout.write(open(%(state)r).read())
'''

FAKE_DROPCLUSTER = r'''#!%(python)s
import os, sys
open(%(log)r, "a").write(" ".join(sys.argv[1:]) + "\n")
if os.environ.get("FAKE_DROP_FAIL"):
    sys.exit(1)
rows = [l for l in open(%(state)r).read().splitlines() if l.split()[:2] != sys.argv[1:3]]
if os.environ.get("FAKE_DROP_TOUCH_ICE"):
    rows = [l.replace("online", "down  ") for l in rows]
open(%(state)r, "w").write("".join(l + "\n" for l in rows))
'''

DEV_ROW = "16 slacklogger_dev 55432 down   postgres  /srv/slacklogger/dev/pgdata  /var/log/postgresql/a.log"
ICE_ROW = "17 ice_manager     55439 online <unknown> /srv/ice-manager/postgresql/17/ice_manager /var/log/postgresql/b.log"


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="pc06-delete-test-")).resolve()
        self.addCleanup(self._cleanup)
        self.target = self.tmp / "target"
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.state = self.tmp / "clusters.txt"
        self.state.write_text(DEV_ROW + "\n" + ICE_ROW + "\n")
        self.drop_log = self.tmp / "drop.log"
        values = {"python": sys.executable, "rm": shutil.which("rm"), "tar": shutil.which("tar"),
                  "state": str(self.state), "log": str(self.drop_log)}
        for name, body in (("ssh", FAKE_SSH), ("rm", FAKE_RM), ("tar", FAKE_TAR),
                           ("pg_lsclusters", FAKE_LSCLUSTERS), ("pg_dropcluster", FAKE_DROPCLUSTER)):
            (self.bin / name).write_text(body % values)
            (self.bin / name).chmod(0o755)
        self.births = self.tmp / "births.json"
        self.births.write_text("{}")
        patcher = mock.patch.dict(os.environ, {
            "PATH": str(self.bin) + os.pathsep + SEARCH_PATH,
            "PC06_DELETE_PREFIX": str(self.target),
            "PC06_DELETE_HOSTNAME": "SEISAKUHP-06",
            "PC06_DELETE_USER": "slackdev",
            "PC06_DELETE_BIRTHS": str(self.births),
        })
        patcher.start()
        self.addCleanup(patcher.stop)
        for path in (HOME, SRV + "/k22", SRV + "/lab", SRV + "/ledger-test"):
            self.real(path).mkdir(parents=True, exist_ok=True)
        for path in REMOTE["KEEP_UNTIL_RELEASED"]:
            self.put(path + "/kept.txt")
        self.put(HOME + "/.rustup/toolchain")
        self.put(HOME + "/ice_master_data/table.csv")
        self.listing = self.tmp / "delete.txt"

    def _cleanup(self):
        for current, directories, _ in os.walk(self.tmp):
            for name in directories:
                path = os.path.join(current, name)
                if not os.path.islink(path):
                    os.chmod(path, 0o700)
        shutil.rmtree(self.tmp, ignore_errors=True)

    def real(self, logical: str) -> Path:
        return Path(str(self.target) + logical)

    def put(self, logical: str, data: str = "x\n", mtime: float = OLD) -> Path:
        path = self.real(logical)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(data)
        os.utime(path, (mtime, mtime))
        return path

    def link(self, to: str, logical: str, mtime: float = OLD):
        os.symlink(to, str(self.real(logical)))
        os.utime(self.real(logical), (mtime, mtime), follow_symlinks=False)

    def born(self, logical: str, when: float = TODAY):
        values = json.loads(self.births.read_text())
        values[logical] = when
        self.births.write_text(json.dumps(values))

    def write_list(self, *paths):
        self.listing.write_text("".join(p + "\n" for p in paths))
        self.listing.chmod(0o600)

    def run_tool(self, *argv):
        buffer = io.StringIO()
        with redirect_stdout(buffer):
            code = D.main(list(argv))
        return code, buffer.getvalue()

    def check(self, *extra):
        return self.run_tool("check", "--list", str(self.listing), *extra)

    def delete(self, fingerprint, *extra):
        return self.run_tool("delete", "--list", str(self.listing), "--expect", fingerprint, *extra)

    def fingerprint_of(self, *paths):
        self.write_list(*paths)
        return self.fingerprint()

    def fingerprint(self, *extra):
        code, output = self.check(*extra)
        self.assertEqual(code, 0, output)
        return output.rsplit("fingerprint=", 1)[1].strip()

    def forced(self, *extra):
        """check を通らない一覧を、指紋を合わせて delete に渡す。遠隔側の拒否を確かめる。"""
        args = D.build_parser().parse_args(["delete", "--list", str(self.listing), "--expect", "x", *extra])
        return self.delete(D.list_fingerprint(args, D.read_list(self.listing)[1]), *extra)

    def assert_rejected(self, bad: str, reason: str, *extra):
        """よいパスと一緒に渡しても、理由を出して何も消さない。"""
        good = HOME + "/expand10-good"
        self.put(good + "/a.json")
        self.write_list(good, bad)
        code, output = self.check(*extra)
        self.assertEqual(code, D.EXIT_REJECTED, output)
        self.assertIn("reject line=2 reason=%s " % reason, output, bad)
        self.assertNotIn("fingerprint=", output)
        code, output = self.forced(*extra)
        self.assertEqual(code, D.EXIT_REJECTED, output)
        self.assertIn("deleted=0", output)
        self.assertTrue(self.real(good + "/a.json").exists(), "何も消してはいけない: " + bad)
        self.assertEqual(self.listing.read_text(), good + "\n" + bad + "\n")


class PathRulesTest(Base):
    def test_passing_list_deletes_only_the_listed_paths_and_marks_them(self):
        wanted = [HOME + "/expand10-a", HOME + "/slacklogger-prototype-x", SRV + "/k22/pgdata",
                  HOME + "/projects/slacklogger/verification-old"]
        for path in wanted:
            self.put(path + "/deep/file")
        self.put(HOME + "/expand10-b/other")
        self.link(str(self.real(HOME + "/.rustup")), HOME + "/expand10-a/link-to-kept")
        self.write_list("# 見出し", "", *wanted)
        code, output = self.check()
        self.assertEqual(code, 0, output)
        self.assertIn("area=D entries=1 files=2", output)
        self.assertTrue(all(self.real(p).exists() for p in wanted), "check は消さない")
        for path in wanted:
            self.assertNotIn(path, output)
        code, output = self.delete(output.rsplit("fingerprint=", 1)[1].strip())
        self.assertEqual(code, 0, output)
        self.assertIn("delete result=pass deleted=4", output)
        self.assertFalse(any(self.real(p).exists() for p in wanted))
        self.assertTrue(self.real(HOME + "/expand10-b/other").exists())
        # 消すものの中のリンクは、参照先をたどらない。
        self.assertTrue(self.real(HOME + "/.rustup/toolchain").exists())
        lines = self.listing.read_text().splitlines()
        self.assertEqual(lines[:2], ["# 見出し", ""])
        self.assertTrue(all(line.startswith("# 済 ") and line.endswith(path) for line, path in zip(lines[2:], wanted)))
        self.assertEqual(self.listing.stat().st_mode & 0o777, 0o600)

    def test_syntax_and_scope_rules(self):
        for bad, reason in (
                ("home/slackdev/expand10-x", "not_absolute"),
                (HOME + "/tls-*", "bad_characters"),
                (HOME + "/expand10-?", "bad_characters"),
                (HOME + "/expand10-x ", "bad_characters"),
                (HOME + "/expand10-x/../ab-revisit-evidence", "not_normalized"),
                (HOME + "/expand10-x/", "not_normalized"),
                (HOME + "/unknown-directory", "outside_plan"),
                (HOME + "/expand10-x/deeper", "outside_plan"),
                ("/etc/systemd/system/slacklogger-k22-api.service", "outside_plan"),
                (SRV + "/k22", "outside_plan"),
                (HOME + "/expand10-missing", "missing")):
            with self.subTest(bad=bad):
                self.assert_rejected(bad, reason)

    def test_kept_paths_their_parents_and_their_children_are_refused(self):
        self.put(HOME + "/rust-cache-pins-20261127/a")
        pins = HOME + "/rust-cache-pins-cache-b-20261127-integ"
        self.put(pins + "/files/debug/deps/lib-a")
        for bad in (pins, pins + "/files", pins + "/files/debug/deps/lib-a"):
            with self.subTest(bad=bad):
                self.assert_rejected(bad, "protected", "--release", bad)
        self.put(SRV + "/lab/postgres17/bin/psql")
        self.put(SRV + "/ledger-test/rust-cache/cache-a/a")
        for bad in (HOME + "/.rustup", HOME + "/.rustup/toolchain", HOME, "/home", SRV, SRV + "/lab",
                    SRV + "/lab/postgres17", SRV + "/ledger-test", HOME + "/ice_master_data",
                    HOME + "/rust-cache-pins-20261127", HOME + "/.ssh"):
            with self.subTest(bad=bad):
                self.assert_rejected(bad, "protected")
        for bad in (HOME + "/ab-revisit-evidence", HOME + "/tls-hotfix-2026-11-27-evidence",
                    HOME + "/tls-hotfix-2026-11-27-evidence/web", HOME + "/projects",
                    HOME + "/projects/slacklogger", SOURCES[0], SOURCES[4] + "/kept.txt"):
            with self.subTest(bad=bad):
                self.assert_rejected(bad, "kept_until_released")

    def test_release_opens_only_the_named_kept_path(self):
        path = HOME + "/ab-revisit-evidence"
        self.write_list(path)
        fingerprint = self.fingerprint("--release", path)
        # 指紋は --release も含むので、指定を落とすと通らない。
        code, output = self.delete(fingerprint)
        self.assertEqual(code, D.EXIT_REJECTED, output)
        self.assertIn("list_changed", output)
        code, output = self.delete(fingerprint, "--release", path)
        self.assertEqual(code, 0, output)
        self.assertFalse(self.real(path).exists())
        self.assert_rejected(HOME + "/projects/slacklogger", "kept_until_released",
                             "--release", HOME + "/projects/slacklogger")
        self.assert_rejected(HOME + "/.rustup", "protected", "--release", HOME + "/.rustup")

    def test_release_that_is_not_in_the_list_is_refused(self):
        self.put(HOME + "/expand10-a/x")
        self.write_list(HOME + "/expand10-a")
        code, output = self.check("--release", HOME + "/ab-revisit-evidence")
        self.assertEqual(code, D.EXIT_REJECTED, output)
        self.assertIn("release_not_in_list", output)

    def test_symlinks_are_refused(self):
        self.put(HOME + "/expand10-real/x")
        os.symlink(str(self.real(HOME + "/ab-revisit-evidence")), str(self.real(HOME + "/expand10-link")))
        self.assert_rejected(HOME + "/expand10-link", "symlink")
        self.real(HOME + "/projects/slacklogger").mkdir(parents=True, exist_ok=True)
        # 親が symlink で、たどると別の場所になる。
        self.put(HOME + "/elsewhere/systemd/user/slacklogger-a.service")
        self.real(HOME + "/.config").mkdir()
        os.symlink(str(self.real(HOME + "/elsewhere/systemd")), str(self.real(HOME + "/.config/systemd")))
        self.assert_rejected(HOME + "/.config/systemd/user/slacklogger-a.service", "parent_is_symlink")

    def test_target_of_a_kept_symlink_is_protected(self):
        self.put(HOME + "/src/cargo-data/x")
        shutil.rmtree(self.real(HOME + "/.rustup"))
        os.symlink(str(self.real(HOME + "/src/cargo-data")), str(self.real(HOME + "/.rustup")))
        self.assert_rejected(HOME + "/src", "protected")

    def test_recent_items_wait_unless_they_are_named_in_the_plan(self):
        att = HOME + "/slacklogger-auth-verification-openbao-1"
        evidence = HOME + "/attach-verify-2026-11-28-evidence"
        fresh = HOME + "/projects/slacklogger/verification-os-users-new"
        # 名前の形での例外は無い。昼にできたものも、後からできたものも拒む。
        sources = [HOME + "/projects/slacklogger/verification-" + name
                   for name in ("revisit-e2e-957675bd85db", "revisit-0123456789ab",
                                "tls-web-testfix", "tls-other-testfix")]
        for path in (att, evidence, fresh, *sources):
            self.put(path + "/x")
            self.born(path)
            with self.subTest(path=path):
                self.assert_rejected(path, "recent")
        allowed = [HOME + "/slacklogger-auth-verification-tls-web",
                   HOME + "/slacklogger-auth-verification-diag-testfix2-membership"]
        for path in allowed:
            self.put(path + "/x")
            self.born(path)
        self.write_list(*allowed)
        self.assertEqual(self.check()[0], 0, self.check()[1])
        self.assertEqual(len(REMOTE["TLS_DIRS"]), 16)
        # 担当が確かめたものは、そのパスを指定して外す。
        for path in (att, sources[0], sources[2]):
            self.write_list(path)
            self.assertEqual(self.check("--release", path)[0], 0)
        # 複数のパスは、1 つずつ指定する。指定の無いパスは外れない。
        self.write_list(sources[0], sources[2])
        code, output = self.check("--release", sources[0])
        self.assertEqual(code, D.EXIT_REJECTED, output)
        self.assertIn("reject line=2 reason=recent", output)
        self.assertEqual(self.check("--release", sources[0], "--release", sources[2])[0], 0)
        # 11-27 より前にできたものは、これまでどおり消せる。
        older = [HOME + "/projects/slacklogger/verification-" + name
                 for name in ("revisit-older", "tls-older-testfix")]
        for path in older:
            self.put(path + "/x")
        self.write_list(*older)
        self.assertEqual(self.check()[0], 0, self.check()[1])

    def test_unknown_creation_time_is_refused(self):
        path = HOME + "/expand10-unknown"
        self.put(path + "/x")
        self.born(path, 0)
        self.assert_rejected(path, "birth_unknown")

    def test_old_lab_and_ledger_leftovers_are_deleted_and_new_ones_wait(self):
        old = [SRV + "/lab/" + n for n in ("artifacts", "bao-data", "bao.hcl", "copies", "pgdata", "private",
                                           "object-secrets", "objects", "socket")]
        old += [SRV + "/ledger-test/" + n for n in ("cargo-home", "compiler-tmp-k22", "evidence", "helpers", "src",
                                                    "src-k22-abc", "tde17-k22-r1")]
        for path in old:
            self.put(path if path.endswith(".hcl") else path + "/x")
        self.write_list(*old)
        code, output = self.check()
        self.assertEqual(code, 0, output)
        self.assertIn("area=V4 entries=9 ", output)
        self.assertIn("area=V5 entries=7 ", output)
        # 今の試験が使う 4 つは消せない。
        self.put(SRV + "/ledger-test/slacklogger-auth-build.lock")
        for bad in (SRV + "/lab/bin", SRV + "/lab/postgres17", SRV + "/ledger-test/rust-cache",
                    SRV + "/ledger-test/slacklogger-auth-build.lock"):
            self.put(bad + "/x" if not bad.endswith(".lock") else bad)
            with self.subTest(bad=bad):
                self.assert_rejected(bad, "protected", "--release", bad)
        # 同じ形でも、11-27 以降にできたものは止める。
        for path in (SRV + "/ledger-test/tde17-k22-new", SRV + "/ledger-test/src-new"):
            self.put(path + "/x")
            self.born(path)
            with self.subTest(path=path):
                self.assert_rejected(path, "recent")

    def test_merged_integration_work_is_deletable_by_its_exact_names(self):
        slack = HOME + "/projects/slacklogger"
        named = [slack + "/verification-integrate-e2335d074243", HOME + "/slacklogger-auth-verification-integ-1127",
                 HOME + "/integ-verify-2026-11-27-evidence"]
        for path in named:
            self.put(path + "/x")
            self.born(path)
        self.write_list(*named)
        code, output = self.check()
        self.assertEqual(code, 0, output)
        self.assertIn("area=V1 entries=1 ", output)
        self.assertIn("area=V3 entries=2 ", output)
        # 似た名前の新しいものは止める。ほかの日の証跡は区切りに無い。控えは丸ごと残る。
        for path, reason in ((slack + "/verification-integrate-0123456789ab", "recent"),
                             (HOME + "/slacklogger-auth-verification-integ-1128", "recent")):
            self.put(path + "/x")
            self.born(path)
            with self.subTest(path=path):
                self.assert_rejected(path, reason)
        other = HOME + "/integ-verify-2026-11-28-evidence"
        self.put(other + "/x")
        self.assert_rejected(other, "outside_plan")
        pins = HOME + "/rust-cache-pins-cache-b-20261127-integ"
        self.put(pins + "/MANIFEST.tsv")
        self.assert_rejected(pins, "protected", "--release", pins)
        code, output = self.delete(self.fingerprint_of(*named))
        self.assertEqual(code, 0, output)
        self.assertFalse(any(self.real(p).exists() for p in named))
        self.assertTrue(self.real(pins + "/MANIFEST.tsv").exists())

    def test_work_of_the_attachment_owner_is_kept(self):
        slack = HOME + "/projects/slacklogger"
        kept = [HOME + "/slacklogger-auth-verification-att-dir-145233", HOME + "/attach-verify-2026-11-27-evidence",
                slack + "/verification-attach-baa9d5f-testfix", slack + "/verification-attach-baa9d5f-testfix2"]
        for path in kept:
            self.put(path + "/x")
        # 作成時刻が古くても、名前で残す。
        for path in kept:
            with self.subTest(path=path):
                self.assert_rejected(path, "kept_until_released")
                self.assert_rejected(path + "/x", "kept_until_released")
        self.assert_rejected(slack, "kept_until_released", "--release", slack)
        # 反映の後は、そのパスを指定して外す。
        self.write_list(*kept)
        releases = [value for path in kept for value in ("--release", path)]
        self.assertEqual(self.check(*releases)[0], 0, self.check(*releases)[1])
        # 同じ形でないものは、いつもの区切りで消せる。
        other = [HOME + "/slacklogger-auth-verification-attach-old", HOME + "/attach-verify-2026-11-20-evidence"]
        for path in other:
            self.put(path + "/x")
        self.write_list(*other)
        self.assertEqual(self.check()[0], 0, self.check()[1])

    def test_day_of_keep_list_duplicates_and_nesting(self):
        self.put(HOME + "/attachment-now/inner/x")
        self.assert_rejected(HOME + "/attachment-now", "in_progress", "--keep", HOME + "/attachment-now/inner")
        self.write_list(HOME + "/attachment-now", HOME + "/attachment-now")
        code, output = self.check()
        self.assertIn("reason=duplicate", output)
        self.put(HOME + "/projects/slacklogger/verification-old/x")
        self.put(HOME + "/projects/other/x")
        self.write_list(HOME + "/projects/other", HOME + "/projects/other")
        self.assertEqual(self.check()[0], D.EXIT_REJECTED)

    def test_directory_that_would_stop_rm_is_found_before_anything_is_deleted(self):
        if os.geteuid() == 0:
            self.skipTest("root は読める")
        path = HOME + "/maintenance-20261031"
        self.put(path + "/state/done")
        self.real(path + "/state").chmod(0o000)
        self.assert_rejected(path, "not_deletable")

    def test_read_only_directory_of_another_owner_and_read_only_parent_are_refused(self):
        if os.geteuid() == 0:
            self.skipTest("root は書き込める")
        # 06PC の maintenance-*/state のように、他の人が持ち主で書き込めないディレクトリ。
        path = HOME + "/maintenance-20261031"
        self.put(path + "/state/root-phase.done")
        self.real(path + "/state").chmod(0o555)
        self.put(HOME + "/expand10-good/a.json")
        self.write_list(HOME + "/expand10-good", path)
        with mock.patch.dict(os.environ, {"PC06_DELETE_UID": str(os.geteuid() + 1)}):
            code, output = self.forced()
        self.assertEqual(code, D.EXIT_REJECTED, output)
        self.assertIn("reject line=2 reason=not_deletable area=D", output)
        self.assertTrue(self.real(HOME + "/expand10-good/a.json").exists())
        parent = HOME + "/projects/slacklogger"
        self.put(parent + "/verification-old/x")
        self.real(parent).chmod(0o555)
        self.assert_rejected(parent + "/verification-old", "not_deletable")

    def test_own_read_only_bundle_is_deleted(self):
        path = HOME + "/slacklogger-multi-runtime-abc"
        self.put(path + "/bin/slacklogger")
        self.real(path + "/bin").chmod(0o555)
        self.real(path).chmod(0o555)
        self.write_list(path)
        code, output = self.delete(self.fingerprint())
        self.assertEqual(code, 0, output)
        self.assertFalse(self.real(path).exists())

    def test_changed_list_is_not_deleted(self):
        self.put(HOME + "/expand10-a/x")
        self.put(HOME + "/expand10-b/x")
        self.write_list(HOME + "/expand10-a")
        fingerprint = self.fingerprint()
        self.write_list(HOME + "/expand10-a", HOME + "/expand10-b")
        code, output = self.delete(fingerprint)
        self.assertEqual(code, D.EXIT_REJECTED, output)
        self.assertTrue(self.real(HOME + "/expand10-a/x").exists())

    def test_failure_in_the_middle_stops_and_the_rest_can_be_resumed(self):
        paths = [HOME + "/expand10-%s" % n for n in "abc"]
        for path in paths:
            self.put(path + "/x")
        self.write_list(*paths)
        fingerprint = self.fingerprint()
        with mock.patch.dict(os.environ, {"FAKE_RM_FAIL": "expand10-b"}):
            code, output = self.delete(fingerprint)
        self.assertEqual(code, D.EXIT_STOPPED, output)
        self.assertIn("delete result=stopped deleted=1 remaining=2 line=2 reason=rm_failed", output)
        self.assertEqual([self.real(p).exists() for p in paths], [False, True, True])
        lines = self.listing.read_text().splitlines()
        self.assertTrue(lines[0].startswith("# 済 "))
        self.assertEqual(lines[1:], paths[1:])
        # 残りは、もう一度 check してから消す。前の指紋では消せない。
        self.assertEqual(self.delete(fingerprint)[0], D.EXIT_REJECTED)
        code, output = self.delete(self.fingerprint())
        self.assertEqual(code, 0, output)
        self.assertFalse(any(self.real(p).exists() for p in paths))

    def test_each_entry_is_examined_again_right_before_it_is_deleted(self):
        first, second = HOME + "/expand10-a", HOME + "/expand10-b"
        victim = repr(str(self.real(second)))
        kept = repr(str(self.real(HOME + "/ab-revisit-evidence")))
        ice = repr(str(self.real(HOME + "/ice_new")))
        for reason, hook in (
                # 1 件目を消す間に、2 件目が symlink に置き換わった。
                ("symlink", "import os, shutil; shutil.rmtree(%s); os.symlink(%s, %s)" % (victim, kept, victim)),
                # 1 件目を消す間に、2 件目が ICE の参照先になった。
                ("protected", "import os; os.symlink(%s, %s)" % (victim, ice))):
            with self.subTest(reason=reason):
                self.put(first + "/x")
                self.put(second + "/x")
                self.write_list(first, second)
                fingerprint = self.fingerprint()
                with mock.patch.dict(os.environ, {"FAKE_RM_ON": "expand10-a", "FAKE_RM_HOOK": hook}):
                    code, output = self.delete(fingerprint)
                self.assertEqual(code, D.EXIT_STOPPED, output)
                self.assertIn("delete result=stopped deleted=1 remaining=1 line=2 reason=%s" % reason, output)
                self.assertTrue(os.path.lexists(self.real(second)))
                self.assertTrue(self.real(HOME + "/ab-revisit-evidence/kept.txt").exists())
                if reason == "symlink":
                    self.real(second).unlink()
                else:
                    self.assertTrue(self.real(second + "/x").exists())
                    self.real(HOME + "/ice_new").unlink()
                    shutil.rmtree(self.real(second))

    def test_ice_names_below_projects_and_src_protect_the_item_and_its_parents(self):
        self.put(HOME + "/projects/ice-manager-work/a")
        self.assert_rejected(HOME + "/projects/ice-manager-work", "protected",
                             "--release", HOME + "/projects/ice-manager-work")
        for name in ("ice_master_tool", "ICE-Manager", "rust-cache-pins-x"):
            with self.subTest(name=name):
                self.put(HOME + "/src/%s/a" % name)
                self.put(HOME + "/src/other/a")
                self.assert_rejected(HOME + "/src", "protected", "--release", HOME + "/src")
                shutil.rmtree(self.real(HOME + "/src"))
        self.put(HOME + "/src/other/a")
        self.put(HOME + "/projects/slacklogger/ice_notes/a")
        self.assert_rejected(HOME + "/projects/slacklogger/ice_notes", "protected")
        self.write_list(HOME + "/src")
        self.assertEqual(self.check()[0], 0, self.check()[1])

    def test_item_with_a_recently_written_file_waits(self):
        old = [HOME + "/expand10-reused", HOME + "/projects/slacklogger/verification-old",
               SRV + "/ledger-test/evidence", HOME + "/resource-log"]
        for path in old:
            self.put(path + "/deep/old")
            self.put(path + "/deep/er/new", mtime=TODAY)
            with self.subTest(path=path):
                self.assert_rejected(path, "modified_recently")
                self.write_list(path)
                self.assertEqual(self.check("--release", path)[0], 0)
        # symlink の更新時刻と、一覧がファイルの場合も同じ。
        self.put(HOME + "/expand10-linked/old")
        self.link("old", HOME + "/expand10-linked/new-link", mtime=TODAY)
        self.assert_rejected(HOME + "/expand10-linked", "modified_recently")
        self.put(SRV + "/lab/bao.hcl", mtime=TODAY)
        self.assert_rejected(SRV + "/lab/bao.hcl", "modified_recently")
        # 中を消しただけでは、ディレクトリの更新時刻が変わっても止めない。
        self.put(HOME + "/expand10-shrunk/a/old")
        self.put(HOME + "/expand10-shrunk/a/gone")
        self.real(HOME + "/expand10-shrunk/a/gone").unlink()
        # 計画に名前のある今日の作業は、書き換わっていても消せる。
        for name in ("revisit-older", "tls-web-testfix"):
            rewritten = HOME + "/projects/slacklogger/verification-" + name
            self.put(rewritten + "/x", mtime=TODAY)
            self.assert_rejected(rewritten, "modified_recently")
        named = [HOME + "/slacklogger-auth-verification-tls-web", HOME + "/integ-verify-2026-11-27-evidence"]
        for path in named:
            self.put(path + "/x", mtime=TODAY)
        self.write_list(HOME + "/expand10-shrunk", *named)
        self.assertEqual(self.check()[0], 0, self.check()[1])

    def test_keep_path_that_protects_nothing_is_refused(self):
        self.put(HOME + "/expand10-a/inner/x")
        self.write_list(HOME + "/expand10-a")
        for keep, reason in ((HOME + "/expand10-a/inner/", "keep_not_normalized"),
                             ("expand10-a/inner", "keep_not_normalized"),
                             (HOME + "/expand10-a/../expand10-a/inner", "keep_not_normalized"),
                             (HOME + "/expand10-a/innner", "keep_not_found")):
            with self.subTest(keep=keep):
                code, output = self.check("--keep", HOME + "/.rustup", "--keep", keep)
                self.assertEqual(code, D.EXIT_REJECTED, output)
                self.assertIn("reject line=0 reason=%s area=keep2" % reason, output)
                code, output = self.forced("--keep", keep)
                self.assertEqual(code, D.EXIT_REJECTED, output)
                self.assertIn("deleted=0", output)
                self.assertTrue(self.real(HOME + "/expand10-a/inner/x").exists())

    def test_entry_inside_another_entry_is_refused(self):
        outer = HOME + "/projects/slacklogger"
        inner = outer + "/verification-old"
        self.put(inner + "/x")
        self.write_list(inner)
        self.assertEqual(self.check()[0], 0)
        self.write_list(outer, inner)
        code, output = self.check()
        self.assertEqual(code, D.EXIT_REJECTED, output)
        self.assertIn("reject line=2 reason=inside_another_entry ", output)

    def test_mount_points_are_refused(self):
        path = HOME + "/expand10-mounted"
        self.put(path + "/a/b/x")
        env = REMOTE["Env"]()
        kept = REMOTE["kept_sets"](env, ())
        self.assertIsNone(REMOTE["examine"](env, path, {}, kept)[0])
        for mounted, reason in ((path, "mount_point"), (path + "/a/b", "mount_inside")):
            real = str(self.real(mounted))
            with self.subTest(reason=reason), mock.patch("os.path.ismount", lambda p: str(p) == real):
                for as_root in (False, True):
                    self.assertEqual(REMOTE["tree_reason"](env, str(self.real(path)), as_root)[0], reason)
                self.assertEqual(REMOTE["examine"](env, path, {}, kept)[0], reason)

    def test_overrides_are_read_only_together_with_the_prefix(self):
        values = {"PC06_DELETE_HOSTNAME": "SEISAKUHP-06", "PC06_DELETE_USER": "synthetic-user",
                  "PC06_DELETE_UID": "12345"}
        with mock.patch.dict(os.environ, values):
            os.environ.pop("PC06_DELETE_PREFIX")
            with mock.patch("socket.gethostname", return_value="elsewhere"):
                env = REMOTE["Env"]()
        self.assertEqual(env.host, "elsewhere")
        self.assertNotEqual(env.user, "synthetic-user")
        self.assertEqual(env.uid, os.geteuid())
        self.assertIsNone(env.births)
        self.assertEqual(env.real("/x"), "/x")

    def test_wrong_host_or_user_deletes_nothing(self):
        self.put(HOME + "/expand10-a/x")
        self.write_list(HOME + "/expand10-a")
        for name, value, reason in (("PC06_DELETE_HOSTNAME", "SEISAKUHP-07", "host_mismatch"),
                                    ("PC06_DELETE_USER", "other", "user_mismatch")):
            with mock.patch.dict(os.environ, {name: value}):
                code, output = self.forced()
            self.assertEqual(code, D.EXIT_REJECTED, output)
            self.assertIn("remote_" + reason, output)
            self.assertTrue(self.real(HOME + "/expand10-a/x").exists())

    def test_root_list_has_its_own_areas(self):
        unit = "/etc/systemd/system/slacklogger-k22-api.service"
        log = "/var/log/postgresql/postgresql-16-slacklogger_dev.log.1"
        maintenance = HOME + "/maintenance-20261031"
        for path in (unit, log):
            self.put(path)
        self.put(maintenance + "/state/done")
        self.put("/var/log/postgresql/postgresql-17-ice_manager.log")
        with mock.patch.dict(os.environ, {"PC06_DELETE_USER": "root"}):
            for bad in ("/var/log/postgresql/postgresql-17-ice_manager.log", "/etc/systemd/system/ssh.service",
                        HOME + "/expand10-good"):
                with self.subTest(bad=bad):
                    self.put(bad)
                    self.write_list(unit, bad)
                    code, output = self.check("--root")
                    self.assertEqual(code, D.EXIT_REJECTED, output)
                    self.assertIn("reason=outside_plan", output)
            # 開発用の DB のデータが残る間は、置き場ごと消せない。
            self.put(SRV + "/dev/pgdata/PG_VERSION")
            self.put(SRV + "/dev/artifacts/a")
            self.write_list(unit, SRV + "/dev")
            code, output = self.forced("--root")
            self.assertEqual(code, D.EXIT_REJECTED, output)
            self.assertIn("reason=dev_cluster_not_dropped area=V6", output)
            self.assertTrue(self.real(SRV + "/dev/pgdata/PG_VERSION").exists())
            shutil.rmtree(self.real(SRV + "/dev/pgdata"))
            self.write_list(unit, log, maintenance, SRV + "/dev")
            code, output = self.delete(self.fingerprint("--root"), "--root")
            self.assertEqual(code, 0, output)
        self.assertTrue(self.real("/var/log/postgresql/postgresql-17-ice_manager.log").exists())


@unittest.skipUnless(AGE and AGE_KEYGEN, "age が無い")
class ClusterTest(Base):
    DATADIR = SRV + "/dev/pgdata"
    CONFIGDIR = "/etc/postgresql/16/slacklogger_dev"
    MARKER = "SYNTHETIC-DATABASE-CONTENT-0001"

    def setUp(self):
        super().setUp()
        patcher = mock.patch.dict(os.environ, {"PC06_DELETE_USER": "root"})
        patcher.start()
        self.addCleanup(patcher.stop)
        self.put(self.DATADIR + "/PG_VERSION", "16\n")
        self.put(self.DATADIR + "/base/1/100", (self.MARKER + "\n") * 5000)
        self.put(self.DATADIR + "/global/1", "g\n")
        os.link(self.real(self.DATADIR + "/global/1"), self.real(self.DATADIR + "/global/2"))
        os.symlink("../base", self.real(self.DATADIR + "/global/link"))
        self.put(self.CONFIGDIR + "/postgresql.conf", "port = 55432\n")
        self.put(self.CONFIGDIR + "/pg_hba.conf", "local all all peer\n")
        self.identity = self.tmp / "identity.txt"
        subprocess.run([AGE_KEYGEN, "-o", str(self.identity)], check=True, capture_output=True,
                       env=dict(os.environ, PATH=SEARCH_PATH))
        self.recipient = self.tmp / "recipient.pub"
        self.recipient.write_bytes(subprocess.run([AGE_KEYGEN, "-y", str(self.identity)], check=True,
                                                  capture_output=True).stdout)
        self.out = self.tmp / "nixos-home"

    def dropped(self):
        return self.drop_log.read_text().splitlines() if self.drop_log.exists() else []

    def export(self, *extra):
        return self.run_tool("cluster-export", "--recipient", str(self.recipient), "--identity", str(self.identity),
                             "--out-root", str(self.out), *extra)

    def exports(self):
        return sorted(p for p in self.out.rglob("*") if p.is_file())

    def archive(self) -> Path:
        found = list(self.out.glob("*/*.tar.age"))
        self.assertEqual(len(found), 1)
        return found[0]

    def cluster_fingerprint(self):
        code, output = self.run_tool("cluster-check")
        self.assertEqual(code, 0, output)
        return output.rsplit("fingerprint=", 1)[1].strip()

    def drop(self, export: Path, fingerprint=None):
        return self.run_tool("cluster-drop", "--expect", fingerprint or self.cluster_fingerprint(),
                             "--export", str(export), "--identity", str(self.identity))

    def test_export_is_encrypted_verified_and_leaves_no_plaintext(self):
        code, output = self.export()
        self.assertEqual(code, 0, output)
        self.assertIn("cluster-export result=pass", output)
        self.assertIn(" pgdata_files=4 ", output)
        self.assertIn(" slacklogger_dev_files=2 slacklogger_dev_bytes=32", output)
        self.assertNotIn(self.MARKER, output)
        self.assertNotIn("PG_VERSION", output)
        archive = self.archive()
        self.assertEqual(sorted(p.name for p in self.exports()),
                         sorted([archive.name, archive.name + ".json", archive.name + ".sha256"]))
        for path in self.exports():
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            self.assertNotIn(self.MARKER.encode(), path.read_bytes())
        self.assertEqual(archive.parent.stat().st_mode & 0o777, 0o700)
        raw = subprocess.run([AGE, "-d", "-i", str(self.identity), str(archive)], check=True,
                             capture_output=True).stdout
        with tarfile.open(fileobj=io.BytesIO(raw)) as tar:
            self.assertIn("pgdata/base/1/100", tar.getnames())
            self.assertEqual(tar.extractfile("pgdata/base/1/100").read().count(self.MARKER.encode()), 5000)
            self.assertEqual(tar.extractfile("slacklogger_dev/postgresql.conf").read(), b"port = 55432\n")
        record = json.loads(archive.with_name(archive.name + ".json").read_text())
        self.assertEqual({name: row["files"] for name, row in record["trees"].items()},
                         {"pgdata": 4, "slacklogger_dev": 2})
        self.assertEqual(record["trees"]["pgdata"]["bytes"],
                         sum(os.lstat(p).st_size for p in self.real(self.DATADIR).rglob("*")
                             if p.is_file() and not p.is_symlink()))
        self.assertEqual(self.dropped(), [])

    def test_drop_needs_a_verified_export_of_the_current_data(self):
        fingerprint = self.cluster_fingerprint()
        code, output = self.drop(self.tmp / "missing.tar.age", fingerprint)
        self.assertEqual(code, D.EXIT_REJECTED, output)
        self.assertIn("export_not_verified", output)
        with self.assertRaises(SystemExit):
            D.build_parser().parse_args(["cluster-drop", "--expect", fingerprint])
        self.assertEqual(self.export()[0], 0)
        archive = self.archive()
        good = archive.read_bytes()
        broken = bytearray(good)
        broken[-20] ^= 1
        archive.write_bytes(bytes(broken))
        code, output = self.drop(archive, fingerprint)
        self.assertEqual(code, D.EXIT_REJECTED, output)
        archive.write_bytes(good)
        # 写した後にデータが変わった。
        changed = self.put(self.DATADIR + "/base/1/101", "new\n")
        code, output = self.drop(archive, fingerprint)
        self.assertEqual(code, D.EXIT_REJECTED, output)
        self.assertIn("datadir_changed_since_export", output)
        changed.unlink()
        # 写した後に設定が変わった。
        added = self.put(self.CONFIGDIR + "/extra.conf", "x\n")
        code, output = self.drop(archive, fingerprint)
        self.assertEqual(code, D.EXIT_REJECTED, output)
        self.assertIn("config_changed_since_export", output)
        added.unlink()
        # 記録の大きさが書庫と合わない。
        record = archive.with_name(archive.name + ".json")
        original = record.read_text()
        value = json.loads(original)
        value["trees"]["pgdata"]["bytes"] += 1
        record.write_text(json.dumps(value))
        code, output = self.drop(archive, fingerprint)
        self.assertEqual(code, D.EXIT_REJECTED, output)
        self.assertIn("export_not_verified", output)
        record.write_text(original)
        self.assertEqual(self.dropped(), [])
        code, output = self.drop(archive, fingerprint)
        self.assertEqual(code, 0, output)
        self.assertEqual(self.dropped(), ["16 slacklogger_dev"])
        self.assertEqual(self.state.read_text(), ICE_ROW + "\n")

    def test_failed_export_leaves_nothing(self):
        for env, extra, reason in (
                ({"FAKE_SSH_CORRUPT": "1"}, (), None),
                ({"FAKE_TAR_FAIL": "1"}, (), "remote_tar_failed"),
                ({}, ("--max-bytes", "1000"), "remote_too_large_bytes_"),
                ({"PC06_DELETE_HOSTNAME": "SEISAKUHP-07"}, (), "remote_host_mismatch"),
                ({"PC06_DELETE_USER": "slackdev"}, (), "remote_user_mismatch")):
            with self.subTest(env=env, extra=extra), mock.patch.dict(os.environ, env):
                code, output = self.export(*extra)
                self.assertNotEqual(code, 0, output)
                self.assertIn("cluster-export result=failed", output)
                if reason:
                    self.assertIn(reason, output)
                self.assertEqual(self.exports(), [], output)
        other = self.tmp / "other.txt"
        subprocess.run([AGE_KEYGEN, "-o", str(other)], check=True, capture_output=True,
                       env=dict(os.environ, PATH=SEARCH_PATH))
        code, output = self.run_tool("cluster-export", "--recipient", str(self.recipient), "--identity", str(other),
                                     "--out-root", str(self.out))
        self.assertEqual(code, D.EXIT_STOPPED, output)
        self.assertEqual(self.exports(), [])

    def test_export_is_compared_with_the_size_of_the_source(self):
        for tree in (self.DATADIR + "/base/1/100", self.CONFIGDIR + "/postgresql.conf"):
            with self.subTest(tree=tree), \
                    mock.patch.dict(os.environ, {"FAKE_TAR_SWAP": str(self.real(tree))}):
                code, output = self.export()
                self.assertEqual(code, D.EXIT_STOPPED, output)
                self.assertIn("phase=export_mismatch", output)
                self.assertEqual(self.exports(), [])

    def test_data_that_changes_while_it_is_read_is_not_kept(self):
        for label, tree in (("datadir", self.DATADIR + "/base/1/100"),
                            ("config", self.CONFIGDIR + "/postgresql.conf")):
            with self.subTest(label=label), \
                    mock.patch.dict(os.environ, {"FAKE_TAR_TOUCH": str(self.real(tree))}):
                code, output = self.export()
                self.assertNotEqual(code, 0, output)
                self.assertIn("phase=remote_%s_changed_while_reading" % label, output)
                self.assertEqual(self.exports(), [])

    def test_links_that_leave_the_exported_directories_stop_the_export(self):
        self.put(SRV + "/dev/wal/000000010000000000000001")
        self.put("/etc/postgresql/17/ice_manager/postgresql.conf")
        for label, link, to in (("datadir", self.DATADIR + "/pg_wal", str(self.real(SRV + "/dev/wal"))),
                                ("datadir", self.DATADIR + "/pg_tblspc/16400", "../../wal"),
                                ("datadir", self.DATADIR + "/base/dangling", "/nowhere/synthetic"),
                                ("config", self.CONFIGDIR + "/conf.d", "../../17/ice_manager")):
            self.real(link).parent.mkdir(exist_ok=True)
            os.symlink(to, str(self.real(link)))
            with self.subTest(link=link):
                code, output = self.export()
                self.assertEqual(code, D.EXIT_REJECTED, output)
                self.assertIn("phase=remote_%s_link_outside" % label, output)
                self.assertEqual(self.exports(), [])
            self.real(link).unlink()
        self.assertEqual(self.export()[0], 0)

    def test_data_or_config_directory_that_is_a_link_is_refused(self):
        self.assertEqual(self.export()[0], 0)
        archive = self.archive()
        value = self.cluster_fingerprint()
        for label, logical in (("datadir", self.DATADIR), ("config", self.CONFIGDIR), ("datadir", SRV + "/dev")):
            real, moved = self.real(logical), self.tmp / "moved"
            real.rename(moved)
            os.symlink(str(moved), str(real))
            with self.subTest(logical=logical):
                for command in (("cluster-check",),
                                ("cluster-drop", "--expect", value, "--export", str(archive),
                                 "--identity", str(self.identity))):
                    code, output = self.run_tool(*command)
                    self.assertEqual(code, D.EXIT_REJECTED, output)
                    self.assertIn("phase=dev_%s_not_a_real_directory" % label, output)
                code, output = self.run_tool("cluster-export", "--recipient", str(self.recipient),
                                             "--identity", str(self.identity), "--out-root", str(self.tmp / "o2"))
                self.assertIn("phase=remote_dev_%s_not_a_real_directory" % label, output)
            real.unlink()
            moved.rename(real)
        self.assertEqual(self.dropped(), [])

    def test_drop_that_changes_the_ice_cluster_is_reported(self):
        self.assertEqual(self.export()[0], 0)
        with mock.patch.dict(os.environ, {"FAKE_DROP_TOUCH_ICE": "1"}):
            code, output = self.drop(self.archive())
        self.assertEqual(code, D.EXIT_STOPPED, output)
        self.assertIn("phase=drop_failed_gone_1_ice_same_0", output)

    def test_running_cluster_is_not_exported(self):
        self.state.write_text(DEV_ROW.replace("down  ", "online") + "\n" + ICE_ROW + "\n")
        code, output = self.export()
        self.assertEqual(code, D.EXIT_REJECTED, output)
        self.assertIn("remote_dev_cluster_not_down", output)
        self.assertEqual(self.exports(), [])

    def test_unexpected_clusters_are_not_dropped(self):
        self.assertEqual(self.export()[0], 0)
        for rows, reason in (
                ([ICE_ROW], "dev_cluster_not_found"),
                ([DEV_ROW.replace("down  ", "online"), ICE_ROW], "dev_cluster_not_down"),
                ([DEV_ROW.replace("/srv/slacklogger/dev/pgdata", "/srv/ice-manager/x"), ICE_ROW],
                 "dev_cluster_datadir"),
                ([DEV_ROW], "ice_cluster_unexpected"),
                ([DEV_ROW, ICE_ROW.replace("online", "down  ")], "ice_cluster_unexpected"),
                ([DEV_ROW.replace("55432", "55439"), ICE_ROW], "same_port"),
                ([DEV_ROW, ICE_ROW, DEV_ROW.replace("slacklogger_dev ", "second ")], "another_cluster_under_dev")):
            self.state.write_text("".join(r + "\n" for r in rows))
            with self.subTest(reason=reason):
                for command in (("cluster-check",),
                                ("cluster-drop", "--expect", "x", "--export", str(self.archive()),
                                 "--identity", str(self.identity))):
                    code, output = self.run_tool(*command)
                    self.assertEqual(code, D.EXIT_REJECTED, output)
                    self.assertIn("phase=" + reason, output)
        self.assertEqual(self.dropped(), [])

    def test_wrong_fingerprint_and_failed_drop(self):
        self.assertEqual(self.export()[0], 0)
        code, output = self.drop(self.archive(), "0" * 16)
        self.assertEqual(code, D.EXIT_REJECTED, output)
        self.assertEqual(self.dropped(), [])
        value = self.cluster_fingerprint()
        with mock.patch.dict(os.environ, {"FAKE_DROP_FAIL": "1"}):
            code, output = self.drop(self.archive(), value)
        self.assertEqual(code, D.EXIT_STOPPED, output)
        self.assertIn("drop_failed", output)


class ConsistencyTest(unittest.TestCase):
    def test_the_three_tools_agree_on_what_is_kept(self):
        archive = runpy.run_path(str(ROOT / "scripts" / "ops" / "k22_file_archive_remote.py"), run_name="loaded")
        self.assertEqual(sorted(archive["PC06_KEPT_SOURCES"]), sorted(SOURCES))
        for name in ("DATA_DIRS", "VERIFICATION_DIRS"):
            self.assertEqual(REMOTE[name], archive["PC06_" + name])
        keep = runpy.run_path(str(ROOT / "scripts" / "ops" / "pc06_keep_check.py"), run_name="loaded")
        self.assertEqual(sorted(HOME + "/" + r for r in keep["ROOTS"]),
                         sorted(REMOTE["KEEP_UNTIL_RELEASED"]
                                + [p for p in REMOTE["KEEP_ALWAYS"] if "rust-cache-pins" in p]))
        # 残すディレクトリは、書庫の範囲の中か、リンクの参照先として残すと分かっている場所。
        for root in keep["ROOTS"]:
            in_scope = "/" not in root and any(fnmatch.fnmatchcase(root, p) for p in archive["PC06_VERIFICATION_DIRS"])
            self.assertTrue(in_scope or HOME + "/" + root in archive["PC06_KEPT_TARGETS"], root)
        # 書庫で調べる場所のうち、消してよい範囲に入らない場所が無いこと。
        for pattern in archive["PC06_OTHER_HOME_DIRS"]:
            if pattern != "projects":
                self.assertTrue(any(pattern in patterns for _, base, patterns in REMOTE["USER_AREAS"]
                                    if base == HOME), pattern)


if __name__ == "__main__":
    unittest.main()
