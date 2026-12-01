"""pc06_keep_check.py の試験。合成のファイルだけを使う。ssh は偽物にして、遠隔側をこの機械で実行する。"""
from __future__ import annotations

import io
import os
import runpy
import shutil
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))

import pc06_keep_check as K  # noqa: E402

HOME = "home/slackdev/"
FAKE_SSH = r'''#!%(python)s
import os, sys
if os.environ.get("FAKE_SSH_RC"):
    sys.exit(int(os.environ["FAKE_SSH_RC"]))
if os.environ.get("FAKE_SSH_OUT") is not None:
    sys.stdout.write(os.environ["FAKE_SSH_OUT"])
    sys.exit(0)
if sys.argv[-1].endswith("python3 -I -"):
    os.execv(%(python)r, [%(python)r, "-I", "-"])
sys.exit(8)
'''


class KeepCheckTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="pc06-keep-test-")).resolve()
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.target = self.tmp / "target"
        bin_dir = self.tmp / "bin"
        bin_dir.mkdir()
        (bin_dir / "ssh").write_text(FAKE_SSH % {"python": sys.executable})
        (bin_dir / "ssh").chmod(0o755)
        patcher = mock.patch.dict(os.environ, {
            "PATH": str(bin_dir) + os.pathsep + os.environ.get("PATH", ""),
            "PC06_KEEP_PREFIX": str(self.target), "PC06_KEEP_HOSTNAME": "SEISAKUHP-06"})
        patcher.start()
        self.addCleanup(patcher.stop)
        for root in K.ROOTS:
            self.put(root + "/record.json", "{}\n")
        self.baseline = self.tmp / "baseline.tsv"
        self.assertEqual(self.run_tool("--record")[0], 0)

    def path(self, relative: str) -> Path:
        return self.target / (HOME + relative)

    def put(self, relative: str, data: str = "x\n") -> Path:
        path = self.path(relative)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(data)
        return path

    def run_tool(self, *extra):
        buffer = io.StringIO()
        with redirect_stdout(buffer):
            code = K.main(["--baseline", str(self.baseline), *extra])
        return code, buffer.getvalue()

    def state(self):
        return self.baseline.read_bytes(), K.id_path(self.baseline).read_bytes()

    def test_all_kept_directories_are_watched(self):
        self.assertEqual(len(set(K.ROOTS)), 26)
        self.assertEqual(len(K.ROOTS), 26)
        self.assertIn("rust-cache-pins-cache-b-20261127-integ", K.ROOTS)
        for name in ("period4h-101364b6b6a8-evidence", "rust-cache-pins-cache-b-20261127-p4h1013",
                     "slacklogger-auth-verification-p4h-1013",
                     "projects/slacklogger/verification-period4h-101364b6b6a8",
                     "period4h-ca0932e35ce1-evidence", "rust-cache-pins-cache-b-20261127-p4hca09",
                     "slacklogger-auth-verification-p4h-ca09",
                     "projects/slacklogger/verification-period4h-ca0932e35ce1",
                     "period4h-4b759bd7fbe0-evidence", "rust-cache-pins-cache-b-20261128-p4h4b75",
                     "slacklogger-auth-verification-p4h-4b75",
                     "projects/slacklogger/verification-period4h-4b759bd7fbe0",
                     "ab-revisit-2274e6894b98-evidence", "rust-cache-pins-cache-b-20261127-ab2274",
                     "slacklogger-auth-verification-ab2274-1127",
                     "projects/slacklogger/verification-revisit-2274e6894b98"):
            self.assertIn(name, K.ROOTS)
        code, output = self.run_tool()
        self.assertEqual(code, 0, output)
        self.assertIn("result=same entries=%d " % self.baseline.read_text().count("\n"), output)
        for root in K.ROOTS:
            target = self.path(root + "/record.json")
            target.write_text("changed\n")
            code, output = self.run_tool()
            self.assertEqual(code, K.EXIT_DIFFERENT, root)
            self.assertIn("changed f %s/record.json" % root, output)
            target.write_text("{}\n")
        self.assertEqual(self.baseline.stat().st_mode & 0o777, 0o600)

    def test_mode_type_link_and_removal_are_differences(self):
        record = self.path(K.ROOTS[2] + "/record.json")
        record.chmod(0o755)
        code, output = self.run_tool()
        self.assertEqual(code, K.EXIT_DIFFERENT, output)
        record.chmod(0o644)
        directory = self.path(K.ROOTS[3])
        directory.chmod(0o700)
        code, output = self.run_tool()
        self.assertEqual(code, K.EXIT_DIFFERENT, output)
        self.assertIn("changed d " + K.ROOTS[3], output)
        directory.chmod(0o755)
        self.assertEqual(self.run_tool()[0], 0, self.run_tool()[1])
        shutil.rmtree(self.path(K.ROOTS[-1]))
        code, output = self.run_tool()
        self.assertEqual(code, K.EXIT_DIFFERENT, output)
        self.assertIn("removed=2", output)

    def test_link_target_change_is_a_difference(self):
        link = self.path(K.ROOTS[0] + "/link")
        os.symlink("record.json", link)
        code, output = self.run_tool()
        self.assertEqual(code, K.EXIT_ADDED, output)
        self.run_tool("--accept-added", output.rsplit("added_fingerprint=", 1)[1].strip())
        link.unlink()
        os.symlink("other", link)
        self.assertEqual(self.run_tool()[0], K.EXIT_DIFFERENT)

    def test_broken_or_truncated_baseline_is_not_used(self):
        self.put(K.ROOTS[0] + "/new.log")
        good, good_id = self.state()
        lines = good.splitlines(True)
        for label, data, ident in (
                ("empty", b"", good_id), ("truncated", b"".join(lines[:3]), good_id),
                ("half_line", good[:-10], good_id), ("edited", good.replace(b":644:", b":600:", 1), good_id),
                ("bad_id", good, b"entries=1 sha256=0\n"),
                ("bad_line_with_matching_id", b"garbage\n",
                 (K.identity("garbage\n") + "\n").encode()),
                ("duplicate_with_matching_id", lines[0] * 2,
                 (K.identity(lines[0].decode() * 2) + "\n").encode())):
            with self.subTest(label=label):
                self.baseline.write_bytes(data)
                K.id_path(self.baseline).write_bytes(ident)
                for extra in ((), ("--accept-added", "x")):
                    code, output = self.run_tool(*extra)
                    self.assertEqual(code, K.EXIT_BASELINE, output)
                    self.assertIn("reason=baseline_broken", output)
                    self.assertNotIn("added_only", output)
        K.id_path(self.baseline).unlink()
        self.assertEqual(self.run_tool()[0], K.EXIT_BASELINE)

    def test_accept_added_needs_the_fingerprint_of_the_list_that_was_seen(self):
        self.put(K.ROOTS[0] + "/trial-1.log")
        code, output = self.run_tool()
        self.assertEqual(code, K.EXIT_ADDED, output)
        self.assertIn("added f %s/trial-1.log" % K.ROOTS[0], output)
        seen = output.rsplit("added_fingerprint=", 1)[1].strip()
        before = self.state()
        # 見た後に増えた。
        extra = self.put(K.ROOTS[0] + "/trial-2.log")
        code, output = self.run_tool("--accept-added", seen)
        self.assertEqual(code, K.EXIT_ADDED, output)
        self.assertIn("result=added_list_changed", output)
        self.assertEqual(self.state(), before)
        extra.unlink()
        # 見た後に中身が変わった。
        self.put(K.ROOTS[0] + "/trial-1.log", "other\n")
        self.assertIn("added_list_changed", self.run_tool("--accept-added", seen)[1])
        self.assertEqual(self.state(), before)
        self.put(K.ROOTS[0] + "/trial-1.log", "x\n")
        code, output = self.run_tool("--accept-added", seen)
        self.assertEqual(code, 0, output)
        self.assertIn("result=rebaselined", output)
        copies = sorted(self.tmp.glob("baseline.tsv*.before-*"))
        self.assertEqual(sorted(c.read_bytes() for c in copies), sorted(before))
        self.assertEqual(self.run_tool()[0], 0)

    def test_accept_added_is_refused_when_something_changed_or_vanished(self):
        before = self.state()
        self.put(K.ROOTS[0] + "/new.log")
        self.put(K.ROOTS[1] + "/record.json", "changed\n")
        code, output = self.run_tool("--accept-added", "x")
        self.assertEqual(code, K.EXIT_DIFFERENT, output)
        self.assertEqual(self.state(), before)
        self.put(K.ROOTS[1] + "/record.json", "{}\n")
        self.path(K.ROOTS[1] + "/record.json").unlink()
        self.assertEqual(self.run_tool("--accept-added", "x")[0], K.EXIT_DIFFERENT)
        self.assertEqual(self.state(), before)

    def test_unusual_names_and_ids_are_handled(self):
        identifier = "C" + "0SYNTH12345"
        uuid = "-".join(("11111111", "2222", "3333", "4444", "555555555555"))
        for name in ("a\nb", "back\\slash", "run_%s_x" % identifier, "run-%s" % uuid, "  two  spaces"):
            self.put(K.ROOTS[0] + "/" + name)
        code, output = self.run_tool()
        self.assertEqual(code, K.EXIT_ADDED, output)
        self.assertIn("added=5", output)
        for hidden in (identifier, uuid):
            self.assertNotIn(hidden, output)
        self.assertIn("run_<id>_x", output)
        self.assertEqual(self.run_tool("--accept-added", output.rsplit("added_fingerprint=", 1)[1].strip())[0], 0)
        text = self.baseline.read_text()
        self.assertNotIn(identifier, text)
        self.assertNotIn(uuid, text)
        self.assertEqual(self.run_tool()[0], 0)

    def test_empty_directory_and_empty_file(self):
        self.path(K.ROOTS[0] + "/empty-dir").mkdir()
        self.put(K.ROOTS[0] + "/empty-file", "")
        code, output = self.run_tool()
        self.assertEqual(code, K.EXIT_ADDED, output)
        self.run_tool("--accept-added", output.rsplit("added_fingerprint=", 1)[1].strip())
        self.path(K.ROOTS[0] + "/empty-dir").rmdir()
        self.assertEqual(self.run_tool()[0], K.EXIT_DIFFERENT)

    def test_remote_failures_are_not_a_verdict(self):
        before = self.state()
        for env in ({"FAKE_SSH_RC": "255"}, {"FAKE_SSH_OUT": ""}, {"FAKE_SSH_OUT": '["f","644","a","x"]\n'},
                    {"FAKE_SSH_OUT": "garbage\n"}, {"FAKE_SSH_OUT": '["DONE", 0]\n'},
                    {"PC06_KEEP_HOSTNAME": "SEISAKUHP-07"}):
            with mock.patch.dict(os.environ, env):
                for extra in ((), ("--accept-added", "x")):
                    code, output = self.run_tool(*extra)
                    self.assertEqual(code, K.EXIT_REMOTE, output)
                    self.assertNotIn("result=same", output)
        self.assertEqual(self.state(), before)

    def test_unreadable_item_on_06pc_is_not_a_verdict(self):
        if os.geteuid() == 0:
            self.skipTest("root は読める")
        self.put(K.ROOTS[0] + "/sub/data", "x\n")
        self.run_tool("--accept-added", self.run_tool()[1].rsplit("added_fingerprint=", 1)[1].strip())
        before = self.state()
        for relative, mode in ((K.ROOTS[0] + "/sub/data", 0o644), (K.ROOTS[0] + "/sub", 0o755)):
            target = self.path(relative)
            target.chmod(0)
            try:
                for extra in ((), ("--accept-added", "x")):
                    with self.subTest(relative=relative, extra=extra):
                        code, output = self.run_tool(*extra)
                        self.assertEqual(code, K.EXIT_REMOTE, output)
                        self.assertIn("result=ng reason=remote_", output)
                self.assertEqual(self.state(), before)
                # 読めないものがあるまま、基準を作らない。
                other = self.tmp / "other.tsv"
                buffer = io.StringIO()
                with redirect_stdout(buffer):
                    code = K.main(["--baseline", str(other), "--record"])
                self.assertEqual(code, K.EXIT_REMOTE, buffer.getvalue())
                self.assertFalse(other.exists())
            finally:
                target.chmod(mode)
        self.assertEqual(self.run_tool()[0], 0)

    def test_host_name_override_is_read_only_together_with_the_prefix(self):
        remote = runpy.run_path(str(ROOT / "scripts" / "ops" / "pc06_keep_check_remote.py"), run_name="loaded")
        os.environ.pop("PC06_KEEP_PREFIX")
        with mock.patch("socket.gethostname", return_value="elsewhere"), \
                mock.patch("sys.stderr", new_callable=io.StringIO) as errors:
            code = remote["main"]({"roots": []})
        self.assertEqual(code, 3)
        self.assertEqual(errors.getvalue(), "ERR|host_mismatch\n")

    def test_record_does_not_overwrite_and_needs_every_directory(self):
        before = self.state()
        code, output = self.run_tool("--record")
        self.assertEqual(code, K.EXIT_BASELINE, output)
        self.assertEqual(self.state(), before)
        self.baseline.unlink()
        K.id_path(self.baseline).unlink()
        shutil.rmtree(self.path(K.ROOTS[5]))
        code, output = self.run_tool("--record")
        self.assertEqual(code, K.EXIT_BASELINE, output)
        self.assertIn("root_missing_1", output)
        self.assertFalse(self.baseline.exists())


if __name__ == "__main__":
    unittest.main()
