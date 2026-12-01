"""fetch_custom_emoji.py の単体テスト。通信は差し替え、合成の値だけを使う。"""
from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))

import fetch_custom_emoji as E  # noqa: E402

TOKEN = "xoxb-SYNTHETIC-token-value"
TEAM = "TSYNTHETIC"
WORKSPACE = "00000000-0000-4000-8000-000000000001"
BASE = "https://emoji.slack-edge.com/TSYNTHETIC/"
GIF = b"GIF89a\x01\x00\x01\x00\x80\x00\x00\x00\x00\x00\xff\xff\xff;"
PNG = b"\x89PNG\r\n\x1a\nsynthetic\x00\x00\x00\x00IEND\xaeB`\x82"


def digest(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


class FetchCustomEmojiTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        token = self.root / "token"
        token.write_text(TOKEN + "\n", encoding="ascii")
        self.config = self.root / "avatars.json"
        self.config.write_text(json.dumps({"slack_token_file": str(token), "team_id": TEAM, "workspace_id": WORKSPACE}))
        self.output = self.root / "custom-emoji"
        self.directory = self.output / WORKSPACE
        self.auth = {"ok": True, "team_id": TEAM}
        self.emoji = {"合成の絵": BASE + "a/1.gif", "synthetic_pic": BASE + "b/2.png",
                      "合成の別名": "alias:合成の絵", "synthetic_chain": "alias:合成の別名", "synthetic_yes": "alias:+1"}
        self.files = {BASE + "a/1.gif": GIF, BASE + "b/2.png": PNG}
        self.calls = []

    def get(self, url, headers, limit):
        self.calls.append((url, headers, limit))
        if url == E.icon.API + "auth.test":
            return json.dumps(self.auth).encode()
        if url == E.icon.API + "emoji.list":
            return json.dumps({"ok": True, "emoji": self.emoji}).encode()
        data = self.files.get(url)
        if data is None:
            raise E.Stop("HTTP 503")
        if len(data) > limit:
            raise E.Stop(E.TOO_LARGE)
        return data

    def run_script(self, *extra):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = E.main(["--config", str(self.config), "--output-dir", str(self.output), *extra],
                          get=self.get, pause=lambda: None)
        text = out.getvalue()
        # どの結果でも、秘密と識別子と名前と URL は出さない。
        for secret in (TOKEN, TEAM, WORKSPACE, "slack-edge.com", "合成", "synthetic_"):
            self.assertNotIn(secret, text)
        return code, text

    def index(self):
        return json.loads((self.directory / "index.json").read_text(encoding="utf-8"))

    def downloads(self):
        return [url for url, _, _ in self.calls if not url.startswith(E.icon.API)]

    def test_stores_private_files_and_never_sends_the_token_to_the_image_host(self):
        code, text = self.run_script()
        self.assertEqual(code, 0, text)
        self.assertEqual(self.index(), {"version": 1, "aliases": {"synthetic_yes": "+1"}, "images": {
            "合成の絵": digest(GIF), "合成の別名": digest(GIF), "synthetic_chain": digest(GIF), "synthetic_pic": digest(PNG)}})
        self.assertEqual((self.directory / digest(GIF)).read_bytes(), GIF)
        for path in (self.output, self.directory):
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o700)
        for path in self.directory.iterdir():
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600, path.name)
        self.assertEqual(len(list(self.directory.iterdir())), 4)
        self.assertTrue(all(not headers for url, headers, _ in self.calls if not url.startswith(E.icon.API)))
        self.assertIn("新しく取得=2 保存済み=0", text)

    def test_a_second_run_downloads_only_changed_images_and_keeps_deleted_emoji(self):
        self.assertEqual(self.run_script()[0], 0)
        self.calls.clear()
        self.assertEqual(self.run_script()[0], 0)
        self.assertEqual(self.downloads(), [])
        # 1 つを Slack で消し（別名も消える）、もう 1 つは画像を差し替える。
        for name in ("合成の絵", "合成の別名", "synthetic_chain"):
            del self.emoji[name]
        self.emoji["synthetic_pic"] = BASE + "b/3.gif"
        self.files[BASE + "b/3.gif"] = GIF + b";"
        self.calls.clear()
        code, text = self.run_script()
        self.assertEqual(code, 0, text)
        self.assertEqual(self.downloads(), [BASE + "b/3.gif"])
        self.assertEqual(self.index()["images"], {"合成の絵": digest(GIF), "合成の別名": digest(GIF),
                                                  "synthetic_chain": digest(GIF), "synthetic_pic": digest(GIF + b";")})
        self.assertIn("Slack に無いが残している=3", text)
        for data in (GIF, PNG, GIF + b";"):
            self.assertTrue((self.directory / digest(data)).is_file())
        # 空の一覧が返っても、何も消さない。
        self.emoji = {}
        before = self.index()
        self.assertEqual(self.run_script()[0], 0)
        self.assertEqual(self.index(), before)

    def test_failed_and_rejected_images_keep_the_previous_entry(self):
        self.assertEqual(self.run_script()[0], 0)
        self.emoji = {"合成の絵": BASE + "gone.gif", "synthetic_pic": BASE + "bad.png",
                      "synthetic_big": BASE + "big.gif", "synthetic_elsewhere": "https://external.invalid/x.png",
                      "synthetic space": BASE + "a/1.gif"}
        self.files[BASE + "bad.png"] = PNG + b"trailing"
        self.files[BASE + "big.gif"] = b"GIF89a" + b"0" * E.MAX_IMAGE_BYTES + b";"
        self.calls.clear()
        code, text = self.run_script()
        self.assertEqual(code, 1, text)
        self.assertIn("取得の失敗=1 受け付けない画像=3", text)
        self.assertIn("対象外の名前=1", text)
        self.assertEqual(self.index()["images"]["合成の絵"], digest(GIF))
        self.assertEqual(self.index()["images"]["synthetic_pic"], digest(PNG))
        self.assertNotIn("synthetic_big", self.index()["images"])
        self.assertNotIn("https://external.invalid/x.png", self.downloads())

    def test_repeated_network_failures_stop_the_downloads(self):
        self.emoji = {f"synthetic_{n}": f"{BASE}missing/{n}.png" for n in range(40)}
        code, text = self.run_script()
        self.assertEqual(code, 1)
        self.assertEqual(len(self.downloads()), E.MAX_CONSECUTIVE_FAILURES)
        self.assertIn("取得の失敗=40", text)

    def test_check_writes_nothing(self):
        code, text = self.run_script("--check")
        self.assertEqual(code, 0, text)
        self.assertIn("確認だけ", text)
        self.assertIn("新しく取得=2", text)
        self.assertFalse(self.output.exists())

    def test_stops_without_replacing_an_unreadable_index_or_a_wrong_workspace(self):
        self.assertEqual(self.run_script()[0], 0)
        (self.directory / "index.json").write_text("{", encoding="utf-8")
        code, text = self.run_script()
        self.assertEqual(code, 1)
        self.assertIn("何も置き換えません", text)
        self.assertEqual((self.directory / "index.json").read_text(encoding="utf-8"), "{")
        self.auth = {"ok": True, "team_id": "TOTHER"}
        self.assertEqual(self.run_script()[0], 1)

    def test_hide_and_unhide_use_a_private_list_without_calling_slack(self):
        self.assertEqual(self.run_script()[0], 0)
        self.calls.clear()
        hidden = self.directory / "hidden.txt"
        self.assertEqual(self.run_script("--hide", ":合成の絵:"), (0, "OK 外している名前は 1 件\n"))
        self.assertEqual(self.run_script("--hide", "synthetic_yes")[0], 0)
        self.assertEqual(hidden.read_text(encoding="utf-8").split(), ["synthetic_yes", "合成の絵"])
        self.assertEqual(stat.S_IMODE(hidden.stat().st_mode), 0o600)
        self.assertEqual(self.run_script("--hide", "synthetic_typo")[0], 1)
        self.assertEqual(self.run_script("--unhide", "synthetic_pic")[0], 1)
        self.assertEqual(self.run_script("--unhide", "synthetic_yes")[0], 0)
        self.assertEqual(self.run_script("--unhide", "合成の絵")[0], 0)
        self.assertFalse(hidden.exists())
        self.assertEqual(self.calls, [])
        # 毎日の取得は、外した一覧を変えない。
        self.run_script("--hide", "合成の絵")
        self.assertEqual(self.run_script()[0], 0)
        self.assertEqual(hidden.read_text(encoding="utf-8"), "合成の絵\n")

    def test_a_second_writer_stops(self):
        self.assertEqual(self.run_script()[0], 0)
        with E.locked(self.directory):
            code, text = self.run_script()
        self.assertEqual(code, 1)
        self.assertIn("別の実行", text)

    def test_runs_in_isolated_mode_from_the_directory_of_the_scripts(self):
        result = subprocess.run([sys.executable, "-I", "-B", str(ROOT / "scripts" / "ops" / "fetch_custom_emoji.py"), "--help"],
                                capture_output=True, cwd=self.root, timeout=60, env={"PATH": os.environ.get("PATH", "")})
        self.assertEqual(result.returncode, 0, result.stderr.decode())


if __name__ == "__main__":
    unittest.main()
