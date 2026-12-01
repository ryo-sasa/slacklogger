"""日次の取得（refresh_from_db.sh）を通しで実行し、大きさが変わった添付の取り直しを確かめる。

NixOS の台本と fetcher.py は実物。07PC の側だけを偽物にする：ssh は手元で命令を実行し、make_worklist.py は実物の
wsl_make_worklist.py の DB と Slack を置き換え、本体は mock_wsl.py が返す。外には接続しない。
"""

import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

TESTS = Path(__file__).resolve().parent
CODE = TESTS.parent / "code"
ENCRYPT = TESTS.parent / "encrypted" / "encrypt_for_import.py"
# 取得は、空きが 50 GiB を下回ると始めない。
NEEDED_FREE = 55 << 30

FAKE_SSH = """#!/bin/sh
while [ "$1" = -o ]; do shift 2; done
shift
cd "$FAKE_REMOTE" && exec sh -c "$*"
"""

FAKE_WORKLIST = '''import importlib.util, json, os, sys, time, types
spec = importlib.util.spec_from_file_location("real_worklist", os.environ["FAKE_WORKLIST_SCRIPT"])
module = importlib.util.module_from_spec(spec)
spec.loader.exec_module(module)
db = json.load(open(os.environ["FAKE_DB"]))
def psql(command, **kwargs):
    if "to_regclass" in command[-1]:
        return types.SimpleNamespace(returncode=0, stdout="f\\n", stderr="")
    rows = [{"file_id": file_id, "name": file_id + ".bin", "mime": "application/octet-stream", "size": file["size"],
             "kind": "public", "channel": "CSYNTHETIC", "ts": "1795000000.%06d" % n, "thread": None,
             "user": "USYNTHETIC", "month": "2026-11"} for n, (file_id, file) in enumerate(db.items())]
    return types.SimpleNamespace(returncode=0, stdout="".join(json.dumps(r) + "\\n" for r in rows), stderr="")
class Connection:
    def __init__(self, *args, **kwargs):
        pass
    def request(self, method, path, headers):
        self.file_id = path.rsplit("=", 1)[1]
    def getresponse(self):
        url = "https://files.slack.com/files-pri/T0SYN-%s/synthetic.bin" % self.file_id
        file = {"url_private_download": url} if db[self.file_id].get("url", True) else {}
        return types.SimpleNamespace(status=200, read=lambda: json.dumps({"ok": True, "file": file}).encode())
module.env = lambda name: os.environ["FAKE_TOKEN_FILE"] if name == "SLACKLOGGER_SLACK_TOKEN_FILE" else "synthetic"
module.subprocess = types.SimpleNamespace(run=psql)
module.http = types.SimpleNamespace(client=types.SimpleNamespace(HTTPSConnection=Connection))
module.time = types.SimpleNamespace(sleep=lambda seconds: None, strptime=time.strptime)
sys.argv[0] = "make_worklist.py"
module.main()
'''

# 本体の大きさは、DB の大きさではなく、Slack が返す大きさ（slack_size）にする。
FAKE_FETCH = '''import json, os, sys
db = json.load(open(os.environ["FAKE_DB"]))
with open(os.environ["FAKE_SERVED"], "w") as served:
    for file_id, file in db.items():
        served.write(json.dumps({"file_id": file_id, "declared_size": file.get("slack_size", file["size"])}) + "\\n")
os.environ["MOCK_WORKLIST"] = os.environ["FAKE_SERVED"]
os.execv(sys.executable, [sys.executable, os.environ["FAKE_MOCK"]])
'''


@unittest.skipUnless(shutil.disk_usage(tempfile.gettempdir()).free > NEEDED_FREE, "the fetcher needs 50 GiB free")
class RefreshTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        base = Path(directory.name)
        self.root, remote, binaries = base / "root", base / "remote", base / "bin"
        for path in (self.root / "input", self.root / "control", self.root / "tmp",
                     remote / "attachment-worklist-db", binaries):
            path.mkdir(mode=0o700, parents=True)
        (self.root / "code").symlink_to(CODE)
        (self.root / "manifest.jsonl").touch(mode=0o600)
        for path, text, mode in (
                (binaries / "ssh", FAKE_SSH, 0o700),
                (remote / "attachment-worklist-db" / "make_worklist.py", FAKE_WORKLIST, 0o600),
                (base / "fake_fetch.py", FAKE_FETCH, 0o600),
                (base / "token", "synthetic", 0o600)):
            path.write_text(text)
            path.chmod(mode)
        self.database = base / "db.json"
        self.scenario = base / "scenario.json"
        self.scenario.write_text("{}")
        self.environment = dict(
            os.environ, HOME=str(base), SLACK_ATTACH_ROOT=str(self.root), PYTHON=sys.executable,
            PYTHONDONTWRITEBYTECODE="1",
            PATH=os.pathsep.join([str(binaries), os.path.dirname(sys.executable), os.environ["PATH"]]),
            SLACK_ATTACH_TRANSPORT=json.dumps([sys.executable, str(base / "fake_fetch.py")]),
            FAKE_REMOTE=str(remote), FAKE_DB=str(self.database), FAKE_TOKEN_FILE=str(base / "token"),
            FAKE_WORKLIST_SCRIPT=str(CODE / "wsl_make_worklist.py"), FAKE_SERVED=str(base / "served.jsonl"),
            FAKE_MOCK=str(TESTS / "mock_wsl.py"), MOCK_SCENARIO=str(self.scenario), MOCK_STATE=str(base / "state.json"))
        self.files = {}

    def set_file(self, file_id, **values):
        file = {"size": values.pop("size", self.files.get(file_id, {}).get("size"))}
        file.update(values)
        self.files[file_id] = file

    def day(self, *expected, missing=False):
        self.database.write_text(json.dumps(self.files))
        result = subprocess.run(["sh", str(self.root / "code" / "refresh_from_db.sh")], env=self.environment,
                                capture_output=True, text=True, timeout=300)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        for line in expected:
            self.assertIn(line + "\n", result.stdout)
        return result.stdout

    def rows(self, file_id=None):
        lines = (self.root / "manifest.jsonl").read_text().splitlines()
        return [row for row in map(json.loads, lines) if file_id in (None, row["file_id"])]

    def results(self, file_id):
        return [(row["result"], row["error_kind"], row["declared_size"]) for row in self.rows(file_id)]

    def saved(self, file_id):
        """ok の版の (大きさ, 指紋) を順に返し、どの版の本体も残っていることを確かめる。"""
        versions = [row for row in self.rows(file_id) if row["result"] == "ok"]
        for row in versions:
            self.assertEqual((self.root / row["blob_path"]).stat().st_size, row["size_bytes"])
        return [(row["size_bytes"], row["sha256"]) for row in versions]

    def test_a_changed_size_is_fetched_again_and_every_version_is_kept(self):
        self.set_file("FSYNTHA", size=100)
        self.set_file("FSYNTHB", size=50)
        self.set_file("FNOSIZE", size=None, slack_size=40)
        self.day("new_items=3", "size_changed=0 refetch=0")
        self.assertEqual([size for size, _ in self.saved("FSYNTHA")], [100])
        # 大きさが同じか DB に大きさが無い添付は、取り直さない。
        self.set_file("FNOSIZE", size=None, slack_size=45)
        self.day("new_items=0")

        self.set_file("FSYNTHA", size=120)
        self.day("new_items=1", "size_changed=1 refetch=1")
        versions = self.saved("FSYNTHA")
        self.assertEqual([size for size, _ in versions], [100, 120])
        self.assertNotEqual(versions[0][1], versions[1][1])
        self.day("new_items=0")

        # 取った大きさが DB と違えば隔離に残し、保存済みの版は変えず、次の日にまた取る。
        self.set_file("FSYNTHA", size=130, slack_size=125)
        self.day("size_changed=1 refetch=1")
        self.day("size_changed=1 refetch=1")
        self.assertEqual(self.results("FSYNTHA")[-2:], [("quarantined", "size_mismatch", 130)] * 2)
        self.assertEqual(len(list((self.root / "quarantine").iterdir())), 1)
        self.assertEqual(self.saved("FSYNTHA"), versions)
        self.set_file("FSYNTHA", size=130)
        self.day("size_changed=1 refetch=1")
        self.assertEqual([size for size, _ in self.saved("FSYNTHA")], [100, 120, 130])

        # 前の大きさに戻っても、最後に保存した版と違うので取り直す。
        self.set_file("FSYNTHA", size=100)
        self.day("size_changed=1 refetch=1")
        self.assertEqual(self.saved("FSYNTHA")[-1], versions[0])

        # URL が無い間は記録を 1 回だけ残し、URL が出たら取る。
        self.set_file("FSYNTHB", size=60, url=False)
        self.day("size_changed=1 refetch=1")
        count = len(self.rows())
        self.day("size_changed=1 refetch=0")
        self.assertEqual(len(self.rows()), count)
        self.assertEqual(self.results("FSYNTHB")[-1], ("skipped", "no_url", 60))
        self.set_file("FSYNTHB", size=60)
        self.day("size_changed=1 refetch=1")
        self.assertEqual([size for size, _ in self.saved("FSYNTHB")], [50, 60])

        # 恒久的な失敗は同じ大きさでは取り直さない。大きさがまた変われば取る。
        self.set_file("FSYNTHB", size=70)
        self.scenario.write_text(json.dumps({"FSYNTHB": {"kind": "http404"}}))
        self.day("size_changed=1 refetch=1")
        count = len(self.rows())
        self.day("size_changed=1 refetch=0")
        self.assertEqual(len(self.rows()), count)
        self.assertEqual(self.results("FSYNTHB")[-1], ("failed", "http_404", 70))
        self.set_file("FSYNTHB", size=80)
        self.scenario.write_text("{}")
        self.day("size_changed=1 refetch=1")
        self.assertEqual([size for size, _ in self.saved("FSYNTHB")], [50, 60, 80])
        self.day("new_items=0")
        self.assertEqual([size for size, _ in self.saved("FNOSIZE")], [40])

        # 暗号化は、最後の版を現在の版、ほかの版を置き換わった版にする。
        spec = importlib.util.spec_from_file_location("encrypt_for_refresh_test", ENCRYPT)
        encrypt = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(encrypt)
        items, _, _, _ = encrypt.plan(self.root)
        for file_id in ("FSYNTHA", "FSYNTHB"):
            listed = {(item.origin, item.sha256) for item in items if item.file_id == file_id
                      and item.origin in ("fetched", "superseded")}
            current = self.saved(file_id)[-1][1]
            self.assertEqual(listed, {("fetched", current)} | {
                ("superseded", sha) for _, sha in self.saved(file_id) if sha != current})


if __name__ == "__main__":
    unittest.main()
