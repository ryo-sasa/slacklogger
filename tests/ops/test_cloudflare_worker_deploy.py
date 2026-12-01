"""cloudflare_worker_deploy.py の単体テスト。node・npm は偽物に差し替え、公開側の応答も差し替える。

合成の値だけを使い、Cloudflare にも npm の配布元にも接続しない。
"""
from __future__ import annotations

import contextlib
import hashlib
import io
import json
import os
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))

import cloudflare_worker_deploy as D  # noqa: E402

TOKEN = "cfat_SYNTHETIC0token0value0000000000000000000"
ACCOUNT = "0123456789abcdef0123456789abcdef"
OLD = "aaaaaaaa-1111-4111-8111-111111111111"
NEW = "bbbbbbbb-2222-4222-8222-222222222222"
ORIGIN = "https://synthetic-app.example-team.workers.dev"
EMAIL = "someone@example.com"
SERVICE_ID = "cccccccc-3333-4333-8333-333333333333"

CONFIG = f'''name = "synthetic-app"
main = "worker.mjs"
[assets]
directory = "../../apps/slacklogger/web-ui"
binding = "ASSETS"
[vars]
PUBLIC_ORIGIN = "{ORIGIN}"
PRIVATE_PROXY_ENABLED = "false"
PRIVATE_ORIGIN = "http://synthetic.invalid:1"
[[vpc_services]]
binding = "RUST_WEB"
service_id = "{SERVICE_ID}"
'''

FAKE_NODE = r'''#!%(python)s
import json, os, sys
state_dir = %(state)r
argv = sys.argv[2:]
with open(os.path.join(state_dir, "calls.jsonl"), "a") as fh:
    fh.write(json.dumps({"argv": argv, "env": dict(os.environ), "cwd": os.getcwd()}) + "\n")
state = json.load(open(os.path.join(state_dir, "state.json")))
leak = "%%s %%s %%s %%s/x" %% (os.environ.get("CLOUDFLARE_API_TOKEN", ""), os.environ.get("CLOUDFLARE_ACCOUNT_ID", ""),
                        state["email"], state["origin"])
def save():
    json.dump(state, open(os.path.join(state_dir, "state.json"), "w"))
if argv == ["--version"]:
    print("4.153.0")
elif argv[:2] == ["deployments", "status"]:
    print(json.dumps({"author_email": state["email"], "versions": [{"version_id": state["current"], "percentage": 100}]}))
elif argv[:2] == ["deployments", "list"]:
    print(json.dumps([{"author_email": state["email"], "versions": [{"version_id": v, "percentage": 100}]}
                      for v in (state["old"], state["new"])]))
elif argv[0] == "deploy" and "--dry-run" in argv:
    print("Read 8 files from the assets directory /x")
    print("RUST_WEB ASSETS PUBLIC_ORIGIN PRIVATE_PROXY_ENABLED PRIVATE_ORIGIN")
    print("--dry-run: exiting now.")
elif argv[0] == "deploy":
    print(leak)
    if state.get("deploy_switches", True):
        state["current"] = state["new"]; save()
    if state.get("deploy_fails"):
        print("request failed: /accounts/" + leak, file=sys.stderr); sys.exit(1)
    print(state["origin"])
    print("Current Version ID: " + state["new"])
elif argv[0] == "rollback":
    state["current"] = argv[1]; save()
    print(leak)
else:
    sys.exit(9)
'''


class Base(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dir = Path(temp.name)
        self.secrets = self.dir / "secrets"
        self.secrets.mkdir(mode=0o700)
        self.write_private(D.TOKEN_FILE, TOKEN)
        self.write_private(D.ACCOUNT_FILE, ACCOUNT + "\n")
        self.write_private(D.CONFIG_FILE, CONFIG)
        self.config_hash = hashlib.sha256(CONFIG.encode()).hexdigest()

    def write_private(self, name, text, mode=0o600):
        path = self.secrets / name
        path.write_text(text)
        path.chmod(mode)
        return path

    def make_bundle(self, extra=None, tamper=False):
        files = {name: f"synthetic {name}\n".encode() for name in D.BUNDLE_FILES}
        sums = "".join(f"{hashlib.sha256(data).hexdigest()}  {name}\n" for name, data in sorted(files.items()))
        files["SHA256SUMS"] = sums.encode()
        if tamper:
            files[f"{D.WORKER_DIR}/worker.mjs"] = b"changed\n"
        files.update(extra or {})
        path = self.dir / "bundle.tar.gz"
        with tarfile.open(path, "w:gz") as tar:
            for name, data in files.items():
                info = tarfile.TarInfo(f"top/{name}")
                info.size = len(data)
                tar.addfile(info, io.BytesIO(data))
        self.files = files
        return path, hashlib.sha256(path.read_bytes()).hexdigest()


class FileChecks(Base):
    def test_reads_private_files(self):
        self.assertEqual(D.read_credentials(self.secrets),
                         {"CLOUDFLARE_API_TOKEN": TOKEN, "CLOUDFLARE_ACCOUNT_ID": ACCOUNT})

    def assert_stops_without_token(self, function, *args):
        with self.assertRaises(D.Stop) as caught:
            function(*args)
        self.assertNotIn(TOKEN, str(caught.exception))

    def test_rejects_open_permissions(self):
        for name in (D.TOKEN_FILE, D.ACCOUNT_FILE):
            for mode in (0o640, 0o644, 0o700):
                (self.secrets / name).chmod(mode)
                self.assert_stops_without_token(D.read_credentials, self.secrets)
                (self.secrets / name).chmod(0o600)
        self.secrets.chmod(0o755)
        self.assert_stops_without_token(D.read_credentials, self.secrets)

    def test_rejects_symlink_and_missing(self):
        real = self.dir / "real"
        (self.secrets / D.TOKEN_FILE).rename(real)
        self.assert_stops_without_token(D.read_credentials, self.secrets)
        (self.secrets / D.TOKEN_FILE).symlink_to(real)
        self.assert_stops_without_token(D.read_credentials, self.secrets)

    def test_rejects_bad_format(self):
        for text in ("", "short", TOKEN + "\n\n", TOKEN + " x", f"CLOUDFLARE_API_TOKEN={TOKEN}"):
            self.write_private(D.TOKEN_FILE, text)
            self.assert_stops_without_token(D.read_credentials, self.secrets)

    def test_config_hash_and_build_section(self):
        D.load_config(self.secrets, self.config_hash[:12])
        with self.assertRaises(D.Stop):
            D.load_config(self.secrets, "0" * 12)
        with self.assertRaises(D.Stop):
            D.load_config(self.secrets, "")
        changed = CONFIG + '[build]\ncommand = "env"\n'
        self.write_private(D.CONFIG_FILE, changed)
        with self.assertRaises(D.Stop):
            D.load_config(self.secrets, hashlib.sha256(changed.encode()).hexdigest())


class BundleChecks(Base):
    def extract(self, bundle, digest):
        destination = Path(tempfile.mkdtemp(dir=self.dir))
        return D.extract_bundle(bundle, digest, destination)

    def test_good_bundle(self):
        self.assertTrue((self.extract(*self.make_bundle()) / D.WORKER_DIR / "worker.mjs").is_file())

    def test_rejects(self):
        path, _ = self.make_bundle()
        for bundle, digest in ((path, "0" * 64),):
            with self.assertRaises(D.Stop):
                self.extract(bundle, digest)
        for kwargs in ({"tamper": True}, {"extra": {f"{D.WORKER_DIR}/.env": b"X=1"}}, {"extra": {"../escape": b"x"}}):
            with self.assertRaises(D.Stop):
                self.extract(*self.make_bundle(**kwargs))


class Arguments(unittest.TestCase):
    def test_required_arguments(self):
        base = ["--bundle", "b", "--bundle-sha256", "h"]
        bad = (
            [], ["--deploy", *base], ["--status", *base], ["--dry-run"],
            ["--rollback", *base, "--expect-version", "aaaaaaaa"],
            ["--deploy", *base, "--expect-version", "aaa"], ["--dry-run", "--deploy", *base],
            ["--dep", *base, "--expect-version", "aaaaaaaa"],
        )
        for argv in bad:
            with self.subTest(argv=argv), contextlib.redirect_stderr(io.StringIO()), self.assertRaises(SystemExit):
                D.parse_args(argv)
        self.assertEqual(D.parse_args(["--dry-run", *base]).mode, "dry-run")

    def test_deploy_always_has_var(self):
        wrangler = D.Wrangler("node", Path("/r"), Path("/h"), Path("/r/c.toml"), [])
        for dry in (True, False):
            args = wrangler.deploy_args(dry_run=dry)
            self.assertEqual(args[args.index("--var") + 1], "PRIVATE_PROXY_ENABLED:true")
            self.assertEqual("--dry-run" in args, dry)
        self.assertNotIn("wrangler.static.toml", " ".join(args))

    def test_redact(self):
        text = f"{TOKEN} /accounts/{ACCOUNT}/x {EMAIL} {ORIGIN}/a {OLD} host.example.workers.dev"
        result = D.redact(text.replace(ACCOUNT, f"\x1b[1m{ACCOUNT}\x1b[0m"), [])
        for value in (TOKEN, ACCOUNT, EMAIL, "example-team", OLD):
            self.assertNotIn(value, result)


class EndToEnd(Base):
    def setUp(self):
        super().setUp()
        self.bin = self.dir / "bin"
        self.bin.mkdir()
        self.state = {"current": OLD, "old": OLD, "new": NEW, "email": EMAIL, "origin": ORIGIN}
        node = self.bin / "node"
        node.write_text(FAKE_NODE % {"python": sys.executable, "state": str(self.dir)})
        node.chmod(0o755)
        npm = self.bin / "npm"
        npm.write_text(f"#!{sys.executable}\nimport json, os, sys\n"
                       f"open({str(self.dir / 'npm.json')!r}, 'w').write(json.dumps([sys.argv[1:], dict(os.environ)]))\n")
        npm.chmod(0o755)
        self.bundle, self.digest = self.make_bundle()
        self.broken_public = False

    def fake_get(self, url):
        self.assertTrue(url.startswith(ORIGIN + "/"))
        path = url[len(ORIGIN):]
        for route, want, _ in D.STATUSES:
            if path == route:
                return want, b""
        name = dict(D.ROUTES)[path]
        return (503, b"") if self.broken_public else (200, self.files[f"{D.WEB_UI}/{name}"])

    def run_main(self, *mode, env=None):
        (self.dir / "state.json").write_text(json.dumps(self.state))
        argv = [*mode, "--bundle", str(self.bundle), "--bundle-sha256", self.digest,
                "--secrets-dir", str(self.secrets), "--config-sha256", self.config_hash]
        environ = {"PATH": f"{self.bin}:{os.environ['PATH']}", **(env or {})}
        output = io.StringIO()
        with mock.patch.dict(os.environ, environ), mock.patch.object(D, "http_get", self.fake_get), \
                mock.patch.object(D.time, "sleep", lambda _: None), contextlib.redirect_stdout(output), \
                contextlib.redirect_stderr(output):
            code = D.main(argv)
        text = output.getvalue()
        for value in (TOKEN, ACCOUNT, EMAIL, ORIGIN, "example-team", SERVICE_ID, OLD, NEW):
            self.assertNotIn(value, text)
        log = self.dir / "calls.jsonl"
        calls = [json.loads(line) for line in log.read_text().splitlines()] if log.exists() else []
        return code, text, calls

    @staticmethod
    def real_deploys(calls):
        return [c for c in calls if c["argv"][0] == "deploy" and "--dry-run" not in c["argv"]]

    def test_dry_run_needs_no_token(self):
        (self.secrets / D.TOKEN_FILE).unlink()
        (self.secrets / D.ACCOUNT_FILE).unlink()
        code, text, calls = self.run_main("--dry-run", env={"CLOUDFLARE_API_TOKEN": TOKEN, "NODE_OPTIONS": "--x"})
        self.assertEqual(code, 0, text)
        self.assertEqual([c["argv"][0] for c in calls], ["--version", "deploy"])
        for call in calls:
            self.assertNotIn("CLOUDFLARE_API_TOKEN", call["env"])
            self.assertNotIn("NODE_OPTIONS", call["env"])

    def test_deploy_success_and_secret_handling(self):
        code, text, calls = self.run_main("--deploy", "--expect-version", OLD[:8])
        self.assertEqual(code, 0, text)
        self.assertIn("反映した版 bbbbbbbb（戻し先 aaaaaaaa）", text)
        self.assertEqual(len(self.real_deploys(calls)), 1)
        npm_argv, npm_env = json.loads((self.dir / "npm.json").read_text())
        self.assertEqual(npm_argv, ["ci", "--ignore-scripts", "--no-audit", "--no-fund"])
        self.assertNotIn("CLOUDFLARE_API_TOKEN", npm_env)
        for call in calls:
            self.assertNotIn(TOKEN, " ".join(call["argv"]))
            self.assertNotIn(ACCOUNT, " ".join(call["argv"]))
            needs_auth = call["argv"][0] != "--version" and "--dry-run" not in call["argv"]
            self.assertEqual(call["env"].get("CLOUDFLARE_API_TOKEN"), TOKEN if needs_auth else None)
            self.assertNotEqual(call["env"]["HOME"], os.environ["HOME"])
        # 作業ディレクトリ（設定の写しを含む）は残さない
        self.assertFalse(Path(calls[0]["cwd"]).exists())

    def test_unexpected_version_stops_before_deploy(self):
        code, text, calls = self.run_main("--deploy", "--expect-version", "cccccccc")
        self.assertEqual(code, 1)
        self.assertEqual(self.real_deploys(calls), [])

    def test_failed_public_check_shows_rollback(self):
        self.broken_public = True
        code, text, calls = self.run_main("--deploy", "--expect-version", OLD[:8])
        self.assertEqual(code, 1)
        self.assertIn("--rollback", text)
        self.assertIn("--expect-version bbbbbbbb --to-version aaaaaaaa", text)
        self.assertNotIn("rollback", [c["argv"][0] for c in calls])

    def test_failed_deploy_output_is_redacted(self):
        self.state["deploy_fails"] = True
        code, text, _ = self.run_main("--deploy", "--expect-version", OLD[:8])
        self.assertEqual(code, 1)
        self.assertIn("<伏せ字>", text)
        self.assertIn("--to-version aaaaaaaa", text)

    def test_failed_deploy_without_switch(self):
        self.state.update(deploy_fails=True, deploy_switches=False)
        code, text, _ = self.run_main("--deploy", "--expect-version", OLD[:8])
        self.assertEqual(code, 1)
        self.assertIn("配信中の版は aaaaaaaa のままです", text)
        self.assertNotIn("--rollback", text)

    def test_status_is_read_only(self):
        code, _, calls = self.run_main("--status", "--expect-version", OLD[:8])
        self.assertEqual(code, 0)
        self.assertEqual([c["argv"][:2] for c in calls[1:]], [["deployments", "status"]])

    def test_rollback(self):
        self.state["current"] = NEW
        code, text, calls = self.run_main("--rollback", "--expect-version", NEW[:8], "--to-version", OLD[:8])
        self.assertEqual(code, 0, text)
        self.assertIn(OLD, [c["argv"][1] for c in calls if c["argv"][0] == "rollback"])

    def test_rollback_to_a_version_without_a_later_asset(self):
        self.state["current"] = NEW
        served = self.fake_get

        def without_emoji(url):
            return (404, b"") if url.endswith("/emoji-data.js") else served(url)

        self.fake_get = without_emoji
        code, text, _ = self.run_main("--rollback", "--expect-version", NEW[:8], "--to-version", OLD[:8])
        self.assertEqual(code, 0, text)
        self.assertIn("OK /emoji-data.js 404", text)


if __name__ == "__main__":
    unittest.main()
