"""fetch_workspace_icon.py の単体テスト。通信は差し替え、合成の値だけを使う。"""
from __future__ import annotations

import contextlib
import io
import json
import os
import stat
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))

import fetch_workspace_icon as F  # noqa: E402

TOKEN = "xoxb-SYNTHETIC-token-value"
TEAM = "TSYNTHETIC"
WORKSPACE = "00000000-0000-4000-8000-000000000001"
URL = "https://avatars.slack-edge.com/2026-01-01/synthetic_132.png"
PNG = b"\x89PNG\r\n\x1a\nsynthetic"


class FetchWorkspaceIconTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.root = Path(self.temporary.name)
        token = self.root / "token"
        token.write_text(TOKEN + "\n", encoding="ascii")
        self.config = self.root / "avatars.json"
        self.config.write_text(json.dumps({"slack_token_file": str(token), "team_id": TEAM, "workspace_id": WORKSPACE}))
        self.output = self.root / "workspace-icons"
        self.auth = {"ok": True, "team_id": TEAM}
        self.info = {"ok": True, "team": {"id": TEAM, "name": "Synthetic team", "icon": {"image_132": URL, "image_34": URL}}}
        self.image = PNG
        self.calls = []

    def get(self, url, headers, limit):
        self.calls.append((url, headers))
        if url == F.API + "auth.test":
            return json.dumps(self.auth).encode()
        if url == F.API + "team.info":
            return json.dumps(self.info).encode()
        return self.image

    def run_script(self, *extra):
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = F.main(["--config", str(self.config), "--output-dir", str(self.output), *extra], get=self.get)
        text = out.getvalue()
        # どの結果でも、秘密と識別子と名前は出さない。
        for secret in (TOKEN, TEAM, WORKSPACE, URL, "avatars.slack-edge.com", "Synthetic team"):
            self.assertNotIn(secret, text)
        return code, text

    def test_writes_a_private_file_without_sending_the_token_to_the_image_host(self):
        code, text = self.run_script()
        self.assertEqual(code, 0, text)
        target = self.output / WORKSPACE
        self.assertEqual(target.read_bytes(), PNG)
        self.assertEqual(stat.S_IMODE(os.stat(target).st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(os.stat(self.output).st_mode), 0o700)
        self.assertEqual([p.name for p in self.output.iterdir()], [WORKSPACE])
        self.assertEqual(self.calls[0][1], {"Authorization": "Bearer " + TOKEN})
        self.assertEqual(self.calls[2], (URL, {}))
        # 2 回目は置き換える。
        self.image = b"GIF89asynthetic"
        self.assertEqual(self.run_script()[0], 0)
        self.assertEqual(target.read_bytes(), self.image)

    def test_check_writes_nothing(self):
        code, text = self.run_script("--check")
        self.assertEqual(code, 0, text)
        self.assertFalse(self.output.exists())

    def test_stops_without_writing(self):
        def default_icon():
            self.info["team"]["icon"]["image_default"] = True

        def missing_scope():
            self.info = {"ok": False, "error": "missing_scope"}

        def unknown_error():
            self.info = {"ok": False, "error": TOKEN}

        def other_team():
            self.auth["team_id"] = "TOTHER"

        def other_host():
            self.info["team"]["icon"] = {"image_132": "https://avatars.slack-edge.com.evil.test/a.png"}

        def userinfo():
            self.info["team"]["icon"] = {"image_132": "https://user@avatars.slack-edge.com/a.png"}

        def plain_http():
            self.info["team"]["icon"] = {"image_132": "http://avatars.slack-edge.com/a.png"}

        def not_an_image():
            self.image = b"<svg xmlns='http://www.w3.org/2000/svg'/>"

        for change in (default_icon, missing_scope, unknown_error, other_team, other_host, userinfo, plain_http, not_an_image):
            with self.subTest(change.__name__):
                self.setUp()
                change()
                code, text = self.run_script()
                self.assertEqual(code, 1, text)
                self.assertTrue(text.startswith("停止: "), text)
                self.assertFalse(self.output.exists())

    def test_refuses_an_open_or_linked_output_directory(self):
        self.output.mkdir(mode=0o755)
        os.chmod(self.output, 0o755)
        self.assertEqual(self.run_script()[0], 1)
        self.assertEqual(list(self.output.iterdir()), [])
        self.output.rmdir()
        real = self.root / "real"
        real.mkdir(mode=0o700)
        self.output.symlink_to(real)
        self.assertEqual(self.run_script()[0], 1)
        self.assertEqual(list(real.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
