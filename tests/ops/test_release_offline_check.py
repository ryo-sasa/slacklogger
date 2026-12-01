"""release_offline_check.py の試験。実行ファイルは偽物（シェル）に差し替える。

本物の版（web・directory・avatars・membership・CLI）での確認は、build した実行ファイルに対して道具を実行して行う。
"""
from __future__ import annotations

import io
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))

import release_offline_check as C  # noqa: E402

# 引数が「--config <file> check」で、設定が指すファイルがすべて 0600 なら、成功の行を出す。
FAKE = r'''#!%(python)s
import json, os, stat, sys
open(%(log)r, "a").write(json.dumps({"argv": sys.argv[1:], "env": sorted(os.environ), "cwd": os.getcwd()}) + "\n")
if sys.argv[1:] == ["--help"]:
    print("Usage: slacklogger <COMMAND>"); sys.exit(0)
assert sys.argv[1] == "--config" and sys.argv[3] == "check"
document = json.load(open(sys.argv[2]))
for key, value in document.items():
    if key.endswith("_file"):
        assert stat.S_IMODE(os.stat(value).st_mode) == 0o600
assert stat.S_IMODE(os.stat(sys.argv[2]).st_mode) == 0o600
if %(mode)r == "fail":
    print("synthetic_configuration_invalid", file=sys.stderr); sys.exit(1)
if %(mode)r == "silent":
    sys.exit(0)
print(%(marker)r)
'''

MARKERS = {
    "slacklogger": "",
    "slacklogger-web": "browser_check_ok",
    "slacklogger-directory": "directory_check_ok",
    "slacklogger-membership": "membership_check_ok",
    "slacklogger-avatars": "avatar_check_ok mode=legacy_unbudgeted scope=channel",
}


class OfflineCheckTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.bin = Path(self.tmp.name) / "bin"
        self.bin.mkdir()
        self.log = Path(self.tmp.name) / "calls.jsonl"

    def fake(self, name, mode="ok"):
        path = self.bin / name
        path.write_text(FAKE % {"python": sys.executable, "log": str(self.log), "mode": mode,
                                "marker": MARKERS[name]})
        path.chmod(0o755)

    def run_tool(self, *extra):
        out, err = io.StringIO(), io.StringIO()
        with redirect_stdout(out), redirect_stderr(err):
            code = C.main(["--bin-dir", str(self.bin), *extra])
        return code, out.getvalue(), err.getvalue()

    def calls(self):
        return [json.loads(line) for line in self.log.read_text().splitlines()]

    def test_all_services_pass_and_temporary_files_are_removed(self):
        for name in MARKERS:
            self.fake(name)
        code, out, _ = self.run_tool()
        self.assertEqual(code, 0, out)
        self.assertIn("offline_check_total checked=5 failed=0", out)
        for call in self.calls():
            self.assertFalse([k for k in call["env"] if k.startswith("PG")])
            self.assertFalse(os.path.exists(call["cwd"]))

    def test_no_production_path_is_used(self):
        self.fake("slacklogger-web")
        self.assertEqual(self.run_tool()[0], 0)
        argv = self.calls()[0]["argv"]
        self.assertNotIn("/.config/slacklogger", argv[1])
        source = (ROOT / "scripts" / "ops" / "release_offline_check.py").read_text()
        self.assertNotIn(".config/slacklogger", source)
        self.assertNotIn("/srv/slacklogger", source)

    def test_rejected_configuration_fails(self):
        self.fake("slacklogger-web", "fail")
        self.fake("slacklogger-directory")
        code, out, _ = self.run_tool()
        self.assertEqual(code, 1, out)
        self.assertIn("name=slacklogger-web result=failed exit_1 synthetic_configuration_invalid", out)
        self.assertIn("checked=2 failed=1", out)

    def test_missing_marker_fails(self):
        self.fake("slacklogger-membership", "silent")
        code, out, _ = self.run_tool()
        self.assertEqual(code, 1, out)
        self.assertIn("marker_missing", out)

    def test_requested_binary_must_exist(self):
        self.fake("slacklogger-web")
        self.assertEqual(self.run_tool("--only", "slacklogger-avatars")[0], 2)
        (self.bin / "slacklogger-web").unlink()
        self.assertEqual(self.run_tool()[0], 2)


if __name__ == "__main__":
    unittest.main()
