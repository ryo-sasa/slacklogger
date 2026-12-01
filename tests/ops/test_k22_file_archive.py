"""k22_file_archive.py と遠隔側のプログラムの試験。合成のファイルだけを使う。

ssh は偽物にして、遠隔側のプログラムをこの機械で実行する。対象の機械のパスは K22_ARCHIVE_PREFIX で
一時ディレクトリの下に置き換える。暗号化と復号は本物の age と、試験のたびに作る鍵を使う。age が無ければ飛ばす。
"""
from __future__ import annotations

import hashlib
import io
import json
import os
import re
import runpy
import shutil
import stat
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

import k22_file_archive as A  # noqa: E402

A_REMOTE = runpy.run_path(str(ROOT / "scripts" / "ops" / "k22_file_archive_remote.py"), run_name="loaded")

AGE_DIR = os.path.expanduser("~/.local/share/slacklogger-ops/age/bin")
SEARCH_PATH = os.environ.get("PATH", "") + os.pathsep + AGE_DIR
AGE = shutil.which("age", path=SEARCH_PATH)
AGE_KEYGEN = shutil.which("age-keygen", path=SEARCH_PATH)

FAKE_SSH = r'''#!%(python)s
import os, sys
command = sys.argv[-1]
if command == "python3 -I -":
    os.execv(%(python)r, [%(python)r, "-I", "-"])
sys.exit(8)
'''

# 秘密の形の合成の値は、実行時に組み立てる（秘密の検査の道具がこのファイルで反応しないように）。
FAKE_SLACK_TOKEN = "xox" + "b-" + "0000000000-0000000000-" + "SYNTHETICsynthetic00"
FAKE_DB_URL = "postgres" + "://user:" + "synthetic-pass@127.0.0.1:1/db"
FAKE_ENV_SECRET = "SYNTHETIC-ENV-VALUE-0001"
FAKE_KEY_VALUE = "SYNTHETIC-KEY-FILE-VALUE-0002"
ELF = b"\x7fELF" + b"\0" * 64
CHANNEL_DIR = "synthetic-channel-name"


@unittest.skipUnless(AGE and AGE_KEYGEN, "age が無い")
class Base(unittest.TestCase):
    profile = "pc07-config"
    hostname = "SEISAKUHP-07"

    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="k22-archive-test-")).resolve()
        self.addCleanup(self._cleanup)
        self.target = self.tmp / "target"
        self.out = self.tmp / "out"
        bin_dir = self.tmp / "bin"
        bin_dir.mkdir()
        fake = bin_dir / "ssh"
        fake.write_text(FAKE_SSH % {"python": sys.executable})
        fake.chmod(0o755)
        self.identity = self.tmp / "identity.txt"
        subprocess.run([AGE_KEYGEN, "-o", str(self.identity)], check=True, capture_output=True)
        public = subprocess.run([AGE_KEYGEN, "-y", str(self.identity)], check=True, capture_output=True).stdout
        self.recipient = self.tmp / "recipient.pub"
        self.recipient.write_bytes(public)
        patcher = mock.patch.dict(os.environ, {
            "PATH": str(bin_dir) + os.pathsep + SEARCH_PATH,
            "K22_ARCHIVE_PREFIX": str(self.target),
            "K22_ARCHIVE_HOSTNAME": self.hostname,
        })
        patcher.start()
        self.addCleanup(patcher.stop)
        self.build_tree()

    def _cleanup(self):
        for path in self.tmp.rglob("*"):
            if path.is_file() and not path.is_symlink():
                path.chmod(0o600)
        shutil.rmtree(self.tmp, ignore_errors=True)

    def build_tree(self):
        raise NotImplementedError

    def put(self, logical: str, data=b"x\n") -> Path:
        path = self.target / logical.lstrip("/")
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data.encode() if isinstance(data, str) else data)
        return path

    def link(self, logical: str, to: str):
        path = self.target / logical.lstrip("/")
        path.parent.mkdir(parents=True, exist_ok=True)
        os.symlink(to, path)

    def run_tool(self, *argv):
        buffer = io.StringIO()
        with redirect_stdout(buffer):
            code = A.main(list(argv))
        return code, buffer.getvalue()

    def snapshot(self, *extra):
        return self.run_tool("snapshot", "--profile", self.profile, "--recipient", str(self.recipient),
                             "--identity", str(self.identity), "--out-root", str(self.out), *extra)

    def archive_path(self) -> Path:
        found = list(self.out.glob("*/*.tar.gz.age"))
        self.assertEqual(len(found), 1)
        return found[0]

    def check(self, *extra):
        return self.run_tool("check", "--profile", self.profile, "--archive", str(self.archive_path()),
                             "--identity", str(self.identity), *extra)

    def plaintext(self) -> tuple:
        raw = subprocess.run([AGE, "-d", "-i", str(self.identity), str(self.archive_path())],
                             check=True, capture_output=True).stdout
        files, links = {}, {}
        with tarfile.open(fileobj=io.BytesIO(raw), mode="r:gz") as tar:
            for member in tar:
                if member.issym():
                    links[member.name] = member.linkname
                else:
                    files[member.name] = tar.extractfile(member).read()
        return files, links

    def manifest_status(self, files) -> dict:
        manifest = json.loads(files[A.MANIFEST_NAME])
        return {i["p"]: i["s"] for i in manifest["items"]}


class Pc07ConfigTest(Base):
    def build_tree(self):
        home = "/home/slackdev"
        self.put("/etc/systemd/system/slacklogger-a.service", "[Service]\nExecStart=/bin/true\n")
        self.put("/etc/systemd/system/slacklogger-a.service.d/10-token.conf", "[Service]\nNice=1\n")
        self.put("/etc/systemd/system/unrelated.service", "[Service]\n")
        self.link("/etc/systemd/system/multi-user.target.wants/slacklogger-a.service",
                  "/etc/systemd/system/slacklogger-a.service")
        self.link("/etc/systemd/system/multi-user.target.wants/unrelated.service",
                  "/etc/systemd/system/unrelated.service")
        self.put(home + "/.config/systemd/user/slacklogger-b.timer", "[Timer]\n")
        self.put("/usr/local/libexec/slacklogger/auto-register-priv", "#!/usr/bin/python3\nprint(1)\n")
        base = home + "/.config/slacklogger"
        self.put(base + "/public/plan.json", '{"targets": []}\n')
        self.put(base + "/public/public-collector.env", "A=" + FAKE_ENV_SECRET + "\n")
        self.put(base + "/cloudflare-trial/tunnel.token", FAKE_KEY_VALUE)
        self.put(base + "/trial-web/cursor.key", FAKE_KEY_VALUE)
        self.put(base + "/trial-web/slack-oidc-client.json", '{"v": "' + FAKE_KEY_VALUE + '"}')
        self.put(base + "/trial-web/database-url", FAKE_DB_URL)
        self.put(base + "/trial-admin/anything.json", '{"v": "' + FAKE_KEY_VALUE + '"}')
        self.put(base + "/trial-avatars/roles.json", '{"v": "' + FAKE_KEY_VALUE + '"}')
        self.put(base + "/public/leaked.json", '{"t": "' + FAKE_SLACK_TOKEN + '"}')
        self.put("/srv/slacklogger/k22/config/bao.hcl", 'storage "file" {}\n')
        self.put("/srv/slacklogger/k22/config/bao-unseal.py", "print('reads a file at run time')\n")
        self.put("/srv/slacklogger/k22/config/hardcoded.py", "URL = '" + FAKE_DB_URL + "'\n")
        self.put("/srv/slacklogger/k22/config/old.private.conf", FAKE_KEY_VALUE)
        self.put("/srv/slacklogger/k22/secrets/bao-init.json", FAKE_KEY_VALUE)
        self.put("/srv/slacklogger/k22/pgdata/pg_hba.conf", "local all all trust\n")
        self.put("/srv/slacklogger/k22/pgdata/PG_VERSION", "17\n")
        self.put("/srv/slacklogger/k22/pgdata/base/1", FAKE_KEY_VALUE)
        self.put(home + "/auto-register/tool/a.py", "print(1)\n")
        self.put(home + "/auto-register/logs/big.log", "log\n")
        self.put(home + "/auto-register/work/tmp.json", "{}\n")
        self.put(home + "/slacklogger-x-runtime-abc/source.manifest", "0 a\n")
        self.put(home + "/slacklogger-x-runtime-abc/bin/slacklogger", ELF)
        self.put("/mnt/c/Users/someone/slacklogger-ops/keepalive.ps1", "Write-Output 1\n")
        self.put("/mnt/c/Users/someone/slacklogger-ops/keepalive.log", "log\n")

    def test_snapshot_includes_only_configuration_and_no_secret(self):
        code, output = self.snapshot()
        self.assertEqual(code, 0, output)
        files, links = self.plaintext()
        names = set(files) - {A.MANIFEST_NAME}
        self.assertEqual(names, {
            "etc/systemd/system/slacklogger-a.service",
            "etc/systemd/system/slacklogger-a.service.d/10-token.conf",
            "home/slackdev/.config/systemd/user/slacklogger-b.timer",
            "usr/local/libexec/slacklogger/auto-register-priv",
            "home/slackdev/.config/slacklogger/public/plan.json",
            "srv/slacklogger/k22/config/bao.hcl",
            "srv/slacklogger/k22/config/bao-unseal.py",
            "srv/slacklogger/k22/pgdata/pg_hba.conf",
            "home/slackdev/auto-register/tool/a.py",
            "home/slackdev/slacklogger-x-runtime-abc/source.manifest",
            "mnt/c/Users/someone/slacklogger-ops/keepalive.ps1",
        })
        self.assertEqual(list(links), ["etc/systemd/system/multi-user.target.wants/slacklogger-a.service"])
        joined = b"".join(files.values())
        for secret in (FAKE_SLACK_TOKEN, FAKE_DB_URL, FAKE_ENV_SECRET, FAKE_KEY_VALUE):
            self.assertNotIn(secret.encode(), joined)
        status = self.manifest_status(files)
        self.assertEqual(status["/home/slackdev/.config/slacklogger/public/leaked.json"], "excluded_secret_content")
        self.assertEqual(status["/srv/slacklogger/k22/config/hardcoded.py"], "excluded_secret_content")
        self.assertEqual(status["/home/slackdev/.config/slacklogger/trial-admin/anything.json"],
                         "excluded_secret_dir")
        self.assertNotIn("/srv/slacklogger/k22/secrets/bao-init.json", status)
        archive = self.archive_path()
        self.assertEqual(stat.S_IMODE(archive.stat().st_mode), 0o600)
        excluded = archive.with_name(archive.name + ".excluded.txt")
        self.assertEqual(stat.S_IMODE(excluded.stat().st_mode), 0o600)
        for secret in (FAKE_SLACK_TOKEN, FAKE_DB_URL, FAKE_ENV_SECRET, FAKE_KEY_VALUE):
            self.assertNotIn(secret, excluded.read_text() + output)
        self.assertNotIn("leaked.json", output)
        self.assertEqual(self.run_tool("verify", "--archive", str(archive), "--identity", str(self.identity))[0], 0)
        self.assertEqual(self.check()[0], 0)

    def test_wrong_host_leaves_no_archive(self):
        with mock.patch.dict(os.environ, {"K22_ARCHIVE_HOSTNAME": "SEISAKUHP-06"}):
            code, output = self.snapshot()
        self.assertEqual(code, A.EXIT_USAGE, output)
        self.assertIn("remote_host_mismatch", output)
        self.assertEqual(list(self.out.glob("*/*")), [])

    def test_unreadable_file_fails_and_leaves_no_archive(self):
        if os.geteuid() == 0:
            self.skipTest("root は読める")
        self.put("/srv/slacklogger/k22/config/locked.hcl").chmod(0)
        code, output = self.snapshot()
        self.assertEqual(code, A.EXIT_FAILED, output)
        self.assertIn("unreadable_or_changed=1", output)
        self.assertEqual(list(self.out.glob("*/*.age*")) and [p.name for p in self.out.glob("*/*.tar.gz.age")], [])

    def test_list_does_not_open_files(self):
        if os.geteuid() == 0:
            self.skipTest("root は読める")
        self.put("/srv/slacklogger/k22/config/locked.hcl").chmod(0)
        code, output = self.run_tool("list", "--profile", self.profile)
        self.assertEqual(code, 0, output)
        self.assertNotIn("unreadable", output)

    def test_damaged_archive_is_rejected(self):
        self.assertEqual(self.snapshot()[0], 0)
        archive = self.archive_path()
        data = bytearray(archive.read_bytes())
        data[-10] ^= 1
        archive.write_bytes(bytes(data))
        code, output = self.run_tool("verify", "--archive", str(archive), "--identity", str(self.identity))
        self.assertEqual(code, A.EXIT_MISMATCH, output)

    def test_other_key_cannot_verify_and_leaves_no_archive(self):
        other = self.tmp / "other.txt"
        subprocess.run([AGE_KEYGEN, "-o", str(other)], check=True, capture_output=True)
        code, output = self.run_tool("snapshot", "--profile", self.profile, "--recipient", str(self.recipient),
                                     "--identity", str(other), "--out-root", str(self.out))
        self.assertEqual(code, A.EXIT_MISMATCH, output)
        self.assertEqual([p.name for p in self.out.glob("*/*.tar.gz.age*") if not p.name.endswith(".txt")], [])


class Pc06DataTest(Base):
    profile = "pc06-data"
    hostname = "SEISAKUHP-06"

    def build_tree(self):
        home = "/home/slackdev"
        self.put(home + "/expand140-2026-10-13/%s/2024-01-01.json" % CHANNEL_DIR,
                 '[{"ts": "1.000001", "text": "synthetic"}]')
        # 本文に秘密の形の文字列があっても、エクスポートの JSON は除かない。
        self.put(home + "/expand140-2026-10-13/%s/2024-01-02.json" % CHANNEL_DIR,
                 '[{"text": "' + FAKE_DB_URL + '"}]')
        self.put(home + "/expand140-2026-10-13/users.json", "[]")
        self.put(home + "/auto-register/gen/rows.csv", "a,b\n1,2\n")
        self.put(home + "/auto-register/tool/bin", ELF)
        self.put(home + "/slacklogger-prototype-x/pg/PG_VERSION", "17")
        self.put(home + "/slacklogger-prototype-x/pg/base/1", "pg")
        self.put(home + "/admission-auto/work/apply.sql", "-- " + FAKE_DB_URL + "\n")
        self.put(home + "/admission-auto/work/notes.sql", "select 1;\n")
        self.put(home + "/admission-auto/owner.env", "A=" + FAKE_ENV_SECRET + "\n")
        self.put(home + "/attachment-worklist-db/list.jsonl", '{"id": 1}\n')
        self.put(home + "/maintenance-20261031/backups/old.dump.age", b"copied-already")
        self.put(home + "/slacklogger-prototype-x/rows.csv", "c\n")
        self.put(home + "/slacklogger-prototype-x/app.log", "log\n")
        self.put(home + "/slacklogger-prototype-x/secrets/test.env", FAKE_ENV_SECRET)
        self.put("/srv/slacklogger/k22/originals/o1.json", "[1]")
        # 06PC に残すディレクトリと、build の環境は範囲の外。
        for kept in ("ab-revisit-evidence", "tls-hotfix-2026-11-27-evidence", "rust-cache-pins-20261127",
                     "rust-cache-pins-cache-b-20261127"):
            self.put(home + "/%s/record.json" % kept, '{"kept": true}')
            self.put(home + "/%s/artifacts/slacklogger" % kept, ELF)
        self.put("/srv/slacklogger/ledger-test/rust-cache/cache-a/record.json", "{}")
        self.put("/srv/slacklogger/lab/postgres17/share/x.json", "{}")
        # ICE と、検証用だけの場所は範囲の外。
        self.put(home + "/ice_master_data/table.csv", "ice\n")
        self.put(home + "/ice_master_updater/data.json", "{}")
        self.put(home + "/.config/ice_master_updater/slack-token", FAKE_SLACK_TOKEN)
        self.put(home + "/ice-manager-source-stage/a.json", "{}")
        self.put("/srv/ice-manager/postgresql/x.csv", "ice\n")
        self.put(home + "/slacklogger-web-runtime-abc/bin/slacklogger-web", ELF)
        self.put(home + "/projects/slacklogger/data.csv", "p\n")

    # データの置き場で除くもの。接続文字列を含む SQL、env、実行ファイル。確かめたものとして名前を指定する。
    ACCEPTED = ("/home/slackdev/admission-auto/work/apply.sql", "/home/slackdev/admission-auto/owner.env",
                "/home/slackdev/auto-register/tool/bin")

    def snapshot(self, *extra):
        accepted = [value for path in self.ACCEPTED for value in ("--accept-excluded", path)]
        return super().snapshot(*accepted, *extra)

    def skip_args(self):
        copies = self.tmp / "nixos-copies"
        copies.mkdir(exist_ok=True)
        (copies / "old.dump.age").write_bytes(b"copied-already")
        return ["--skip-copies-under", str(copies)]

    def test_data_is_archived_and_ice_is_never_touched(self):
        code, output = self.snapshot(*self.skip_args())
        self.assertEqual(code, 0, output)
        files, _ = self.plaintext()
        self.assertEqual(set(files) - {A.MANIFEST_NAME}, {
            "home/slackdev/expand140-2026-10-13/%s/2024-01-01.json" % CHANNEL_DIR,
            "home/slackdev/expand140-2026-10-13/%s/2024-01-02.json" % CHANNEL_DIR,
            "srv/slacklogger/k22/originals/o1.json",
            "home/slackdev/expand140-2026-10-13/users.json",
            "home/slackdev/auto-register/gen/rows.csv",
            "home/slackdev/attachment-worklist-db/list.jsonl",
            "home/slackdev/slacklogger-prototype-x/rows.csv",
            "home/slackdev/admission-auto/work/notes.sql",
            "home/slackdev/projects/slacklogger/data.csv",
        })
        manifest = json.loads(files[A.MANIFEST_NAME])
        paths = [i["p"] for i in manifest["items"]]
        self.assertFalse([p for p in paths if "ice" in p.split("/")[-1] or "/ice" in p])
        for kept in ("ab-revisit-evidence", "tls-hotfix", "rust-cache", "/lab/"):
            self.assertFalse([p for p in paths if kept in p], kept)
        status = {i["p"]: i["s"] for i in manifest["items"]}
        home = "/home/slackdev"
        self.assertEqual(status[home + "/maintenance-20261031/backups/old.dump.age"], "verified_elsewhere")
        self.assertEqual(status[home + "/admission-auto/work/apply.sql"], "excluded_secret_content")
        self.assertEqual(status[home + "/admission-auto/owner.env"], "excluded_secret_name")
        self.assertEqual(status[home + "/slacklogger-prototype-x/secrets/test.env"], "excluded_secret_dir")
        self.assertEqual(status[home + "/slacklogger-prototype-x/app.log"], "skipped_not_data")
        self.assertEqual(status[home + "/auto-register/tool/bin"], "excluded_binary")
        self.assertNotIn(FAKE_ENV_SECRET.encode(), b"".join(files.values()))
        self.assertNotIn(CHANNEL_DIR, output)
        self.assertEqual(self.check(*self.skip_args())[0], 0)

    def test_check_reports_changes_before_deletion(self):
        self.assertEqual(self.snapshot(*self.skip_args())[0], 0)
        # 消えただけなら、書庫に残っているので通る。
        (self.target / "home/slackdev/attachment-worklist-db/list.jsonl").unlink()
        code, output = self.check(*self.skip_args())
        self.assertEqual(code, 0, output)
        self.assertIn("gone=1", output)
        self.put("/home/slackdev/auto-register/gen/rows.csv", "a,b\n1,3\n")
        self.put("/home/slackdev/target-add-2026-11-05/new.csv", "n\n")
        code, output = self.check(*self.skip_args())
        self.assertEqual(code, A.EXIT_MISMATCH, output)
        self.assertIn("new_or_changed=2", output)

    def test_only_named_unreadable_file_is_accepted(self):
        if os.geteuid() == 0:
            self.skipTest("root は読める")
        marker = "/home/slackdev/maintenance-20261031/state/done.marker"
        self.put(marker, "done\n").chmod(0)
        code, output = self.snapshot(*self.skip_args())
        self.assertEqual(code, A.EXIT_FAILED, output)
        code, output = self.snapshot(*self.skip_args(), "--accept-unreadable", marker + "x")
        self.assertEqual(code, A.EXIT_FAILED, output)
        code, output = self.snapshot(*self.skip_args(), "--accept-unreadable", marker)
        self.assertEqual(code, 0, output)
        self.assertEqual(self.check(*self.skip_args())[0], A.EXIT_MISMATCH)
        code, output = self.check(*self.skip_args(), "--accept-unreadable", marker)
        self.assertEqual(code, 0, output)
        self.assertIn("accepted_unreadable=1", output)

    def test_check_without_the_copies_does_not_pass(self):
        self.assertEqual(self.snapshot(*self.skip_args())[0], 0)
        self.assertEqual(self.check()[0], A.EXIT_MISMATCH)

    def test_data_archive_takes_no_replace_option(self):
        listed = self.tmp / "pc07-config-20261127T000000Z.tar.gz.age"
        listed.write_text("x\n")
        code, output = self.snapshot("--replace", str(listed))
        self.assertEqual(code, A.EXIT_USAGE, output)
        self.assertIn("replace_only_for_pc07_config", output)
        self.assertTrue(listed.is_file())

    def test_wider_name_rules_do_not_change_the_data_archive(self):
        # pc07-config で除く控えの名前でも、データの書庫の区分は変えない。
        target = "/home/slackdev/auto-register/gen/server.key.bak"
        self.put(target, "synthetic\n")
        self.assertEqual(self.snapshot()[0], 0)
        files, _ = self.plaintext()
        self.assertEqual(self.manifest_status(files)[target], "include")

    def test_data_archive_takes_no_exclude_list(self):
        listed = self.tmp / "exclude.txt"
        target = "/home/slackdev/auto-register/gen/rows.csv"
        listed.write_text(target + "\n")
        code, output = self.snapshot("--exclude-list", str(listed))
        self.assertEqual(code, A.EXIT_USAGE, output)
        self.assertIn("exclude_list_only_for_pc07_config", output)
        # 遠隔側でも、データの書庫ではこの指定を読まない。
        args = A.build_parser().parse_args(["list", "--profile", self.profile])
        payload, info = A.run_remote(args, "hash", set(), [target])
        status = {i["p"]: i["s"] for i in A.parse_manifest(payload, info["done"])["items"]}
        self.assertEqual(status[target], "include")
        self.assertEqual(self.snapshot()[0], 0)
        code, output = self.run_tool("keys", "--archive", str(self.archive_path()), "--identity", str(self.identity))
        self.assertEqual(code, A.EXIT_USAGE, output)
        self.assertIn("keys_only_for_pc07_config", output)
        # 名前を変えても、書庫の記録の範囲で止める。
        renamed = self.tmp / "pc07-config-renamed.tar.gz.age"
        shutil.copy(self.archive_path(), renamed)
        code, output = self.run_tool("keys", "--archive", str(renamed), "--identity", str(self.identity))
        self.assertIn("keys_only_for_pc07_config", output)
        self.assertNotIn("file=", output)

    def test_profile_of_another_archive_is_rejected(self):
        self.assertEqual(self.snapshot()[0], 0)
        code, output = self.run_tool("check", "--profile", "pc07-config", "--archive", str(self.archive_path()),
                                     "--identity", str(self.identity))
        self.assertEqual(code, A.EXIT_USAGE, output)


# 秘密の形の合成の値。実行時に組み立てる。
ASSIGNED = "SYNTHETIC" + "assignvalue0001"


class AssignmentSecretTest(Base):
    """pc07-config の書庫に、「名前=値」の形の秘密が入らないこと。"""

    def build_tree(self):
        home = "/home/slackdev"
        base = home + "/.config/slacklogger"
        self.secret_files = {
            base + "/readonly/pg_service.conf": "[s]\nhost=127.0.0.1\npass" + "word=" + ASSIGNED + "\n",
            "/etc/systemd/system/slacklogger-a.service.d/20-env.conf":
                "[Service]\nEnvironment=SESSION_SEC" + "RET=" + ASSIGNED + "\n",
            "/etc/systemd/system/slacklogger-q.service":
                '[Service]\nEnvironment="API_TO' + 'KEN=' + ASSIGNED + '"\n',
            base + "/ai/settings.toml": 'api_' + 'key = "' + ASSIGNED + '"\n',
            base + "/users.json": '{"to' + 'ken": "' + ASSIGNED + '"}\n',
            base + "/channels.json": '{"t": "' + FAKE_SLACK_TOKEN + '"}\n',
            base + "/app.yaml": "signing_" + "key: " + ASSIGNED + "\n",
            "/srv/slacklogger/k22/bin/inline.py": 'PASS' + 'WORD = "' + ASSIGNED + '"\n',
            "/mnt/c/Users/someone/slacklogger-ops/start.ps1": "$sec" + "ret = '" + ASSIGNED + "'\n",
            base + "/hash.conf": "pass" + "word=ab#" + ASSIGNED + "\n",
            base + "/short.conf": "pass" + "word=abc12\n",
            base + "/slash.conf": "sec" + "ret=/" + ASSIGNED + "\n",
            base + "/pwd.conf": "p" + "wd=" + ASSIGNED + "\n",
            base + "/cookie.conf": "SLACK_COO" + "KIE=" + ASSIGNED + "\n",
            base + "/cursor.conf": "CURSOR_K" + "EY=" + ASSIGNED + "\n",
            base + "/auth.conf": "auth_k" + "ey=" + ASSIGNED + "\n",
            base + "/cred.conf": "creden" + "tial=" + ASSIGNED + "\n",
            base + "/header.conf": "Authorization: Bea" + "rer " + ASSIGNED + "\n",
            base + "/nextline.yaml": "outer:\n  sec" + "ret:\n    " + ASSIGNED + "\n",
        }
        self.plain_files = {
            "/srv/slacklogger/k22/pgdata/postgresql.conf":
                "password_encryption = scram-sha-256\n#ssl_passphrase_command = ''\n",
            "/etc/systemd/system/slacklogger-a.service":
                "[Service]\nEnvironment=TOKEN_FILE=/run/x/y\nLoadCredential=token:/etc/x/credential\n",
            "/srv/slacklogger/k22/bin/reader.py":
                "token = read_token_file(path)\nsecret = os.environ.get(NAME)\n",
            "/srv/slacklogger/k22/config/run.sh": 'token="$(cat "$file")"\npassword=$1\n',
            "/mnt/c/Users/someone/slacklogger-ops/keepalive.ps1": "$token = Get-Content $path\n",
        }
        for path, text in list(self.secret_files.items()) + list(self.plain_files.items()):
            self.put(path, text)

    def test_assigned_secrets_are_not_archived(self):
        code, output = self.snapshot()
        self.assertEqual(code, 0, output)
        files, _ = self.plaintext()
        self.assertEqual(set(files) - {A.MANIFEST_NAME}, {p.lstrip("/") for p in self.plain_files})
        joined = b"".join(files.values())
        for secret in (ASSIGNED, FAKE_SLACK_TOKEN):
            self.assertNotIn(secret.encode(), joined)
            self.assertNotIn(secret, output)
        status = self.manifest_status(files)
        for path in self.secret_files:
            self.assertTrue(status[path].startswith("excluded_secret"), (path, status[path]))
        # .conf・.service・.d/ の、入れた数と入れなかった数が出る。
        for line in ("kind=conf included=1 not_included=10", "kind=service included=1 not_included=1",
                     "kind=dropin included=0 not_included=1"):
            self.assertIn(line, output)


class Pc06ScopeTest(Base):
    profile = "pc06-data"
    hostname = "SEISAKUHP-06"

    def build_tree(self):
        self.home = "/home/slackdev"
        self.put(self.home + "/auto-register/gen/rows.csv", "a\n1\n")

    def included(self):
        files, _ = self.plaintext()
        return {"/" + name for name in files if name != A.MANIFEST_NAME}

    def manifest(self):
        files, _ = self.plaintext()
        return json.loads(files[A.MANIFEST_NAME])

    def excluded_text(self):
        archive = self.archive_path()
        return archive.with_name(archive.name + ".excluded.txt").read_text()

    def test_every_area_that_is_deleted_is_scanned_for_data(self):
        wanted = [self.home + "/" + p for p in (
            "collector-ab-evidence/r.json", "aisession-1/r.csv", "attach-verify-1/r.jsonl",
            "build-logs-1/r.json", "unit-backup-1/r.csv", "resource-log/r.jsonl", "ui-deploy-1/r.json",
            "git-inventory-1/r.csv", "period4h-verify-1/r.json", "slacklogger-web-query-1/r.json",
            "slacklogger-team-runtime-abc/r.json", "src/tree/r.csv", "integ-verify-2026-11-27-evidence/r.json",
            "slacklogger-auth-verification-integ-1127/r.json",
            "projects/slacklogger/verification-integrate-e2335d074243/r.json",
            "projects/slacklogger/verification-old/r.json",
            "projects/slacklogger/verification-tls-web-testfix/r.json")]
        wanted += ["/srv/slacklogger/" + p for p in (
            "k22/evidence/r.json", "k22/membership-refresh-state/r.json", "k22/state/r.json",
            "lab/copies/r.sql", "lab/objects/o1.age", "lab/artifacts/r.csv", "ledger-test/evidence/r.json",
            "ledger-test/tde17-k22-r1/r.csv", "dev/artifacts/r.json")]
        kept = [self.home + "/projects/slacklogger/%s/r.json" % n.rsplit("/", 1)[-1]
                for n in A_REMOTE["PC06_KEPT_SOURCES"]]
        kept += ["/srv/slacklogger/lab/postgres17/r.json", "/srv/slacklogger/lab/downloads/r.tar.gz",
                 "/srv/slacklogger/ledger-test/rust-cache/cache-a/r.json",
                 self.home + "/ab-revisit-evidence/r.json"]
        for path in wanted + kept:
            self.put(path, "synthetic\n")
        code, output = self.snapshot()
        self.assertEqual(code, 0, output)
        self.assertEqual(self.included(), set(wanted) | {self.home + "/auto-register/gen/rows.csv"})
        self.assertIn("note kind=kept_dir n=9", output)

    def test_secret_places_are_not_entered(self):
        if os.geteuid() == 0:
            self.skipTest("root は読める")
        names = ["/srv/slacklogger/lab/private/sessions/inner-name.json",
                 "/srv/slacklogger/lab/object-secrets/inner-key"]
        for path in names:
            self.put(path, "synthetic\n")
        # 中に入らないので、読めないディレクトリがあっても気付かず、失敗もしない。
        locked = self.target / "srv/slacklogger/lab/private/sessions"
        locked.chmod(0)
        self.addCleanup(locked.chmod, 0o700)
        self.link(self.home + "/auto-register/to-closed", "/srv/slacklogger/lab/private")
        code, output = self.snapshot()
        self.assertEqual(code, 0, output)
        self.assertIn("note kind=closed_secret_dir n=2", output)
        self.assertNotIn("link_outside_scope", output)
        self.assertFalse([i for i in self.manifest()["items"] if "/lab/" in i["p"]])
        self.assertEqual(self.check()[0], 0)

    def test_sql_and_packed_files_are_kept_and_the_rest_is_counted_by_extension(self):
        base = self.home + "/slacklogger-prototype-x/"
        for name in ("apply.sql", "rows.csv.gz", "all.dump", "old.tar.zst", "a.log", "b.log", "bin.dat"):
            self.put(base + name, "synthetic\n")
        code, output = self.snapshot()
        self.assertEqual(code, 0, output)
        self.assertTrue({base + n for n in ("apply.sql", "rows.csv.gz", "all.dump", "old.tar.zst")}
                        <= self.included())
        self.assertIn("not_data ext=.log files=2 bytes=20", output)
        self.assertIn("not_data ext=.dat files=1 bytes=10", output)

    def test_skipped_directories_are_listed_and_compared(self):
        target = self.home + "/slacklogger-sqlfix-x/target"
        self.put(target + "/rows.csv", "a\n")
        self.put(target + "/debug/lib.rlib", "x")
        self.put(self.home + "/slacklogger-prototype-x/pg/PG_VERSION", "17")
        self.put(self.home + "/slacklogger-prototype-x/pg/base/1/100", "pg")
        code, output = self.snapshot()
        self.assertEqual(code, 0, output)
        self.assertIn("skipped why=build_dir top=~/slacklogger-sqlfix-x dirs=1 files=2 bytes=3 data_like=1 "
                      "unreadable=0\n", output)
        self.assertIn("skipped why=pgdata_dir top=~/slacklogger-prototype-x dirs=1 files=2", output)
        self.assertNotIn("data_place", output)
        self.assertIn("skipped_build_dir\t" + target + "\tfiles=2", self.excluded_text())
        self.assertIn("skipped_pgdata_dir\t" + self.home + "/slacklogger-prototype-x/pg\t", self.excluded_text())
        code, output = self.check()
        self.assertEqual(code, 0, output)
        self.assertIn("skipped_same=2", output)
        # 減っただけなら通る。
        (self.target / (target.lstrip("/") + "/debug/lib.rlib")).unlink()
        code, output = self.check()
        self.assertEqual(code, 0, output)
        self.assertIn("skipped_shrunk=1", output)
        # 書庫の後に増えたら通らない。
        added = self.put(target + "/new.csv", "n\n")
        code, output = self.check()
        self.assertEqual(code, A.EXIT_MISMATCH, output)
        self.assertIn("skipped_new_or_changed=1", output)
        added.unlink()
        # 中身の書き換えも通らない。
        self.put(target + "/rows.csv", "b\n")
        self.assertEqual(self.check()[0], A.EXIT_MISMATCH)
        shutil.rmtree(self.target / target.lstrip("/"))
        code, output = self.check()
        self.assertEqual(code, 0, output)
        self.assertIn("skipped_gone=1", output)

    def test_half_deleted_cluster_does_not_block_the_next_check(self):
        base = self.home + "/slacklogger-prototype-x/pg"
        self.put(base + "/PG_VERSION", "17")
        self.put(base + "/base/1/100", "pg")
        self.put(base + "/global/1", "g")
        self.assertEqual(self.snapshot()[0], 0)
        (self.target / (base.lstrip("/") + "/PG_VERSION")).unlink()
        code, output = self.check()
        self.assertEqual(code, 0, output)
        self.assertIn("remnant=2", output)
        self.put(base + "/global/2", "new")
        self.assertEqual(self.check()[0], A.EXIT_MISMATCH)

    def test_links_that_leave_the_scope_are_reported(self):
        self.put(self.home + "/not-in-scope/rows.csv", "x\n")
        self.put(self.home + "/ab-revisit-evidence/r.json", "{}")
        self.link(self.home + "/auto-register/current", self.home + "/not-in-scope")
        self.link(self.home + "/auto-register/kept", self.home + "/ab-revisit-evidence")
        self.link(self.home + "/auto-register/system", "/usr/bin/true")
        self.link(self.home + "/auto-register/dangling", self.home + "/nothing")
        self.link(self.home + "/auto-register/inside", "gen/rows.csv")
        code, output = self.snapshot()
        self.assertEqual(code, 0, output)
        self.assertIn("note kind=link_outside_scope n=1", output)
        self.assertIn("link_outside_scope from=~/auto-register to=~/not-in-scope links=1", output)
        self.assertIn("link_outside_scope\t%s/auto-register/current\t-> %s/not-in-scope" % (self.home, self.home),
                      self.excluded_text())
        self.assertEqual(self.check()[0], 0)
        self.link(self.home + "/auto-register/second", self.home + "/not-in-scope/rows.csv")
        code, output = self.check()
        self.assertEqual(code, A.EXIT_MISMATCH, output)
        self.assertIn("new_outside_link=1", output)

    def test_export_name_is_exempt_only_inside_export_directories(self):
        body = '[{"text": "pass' + 'word=' + ASSIGNED + " " + FAKE_SLACK_TOKEN + '"}]'
        self.put(self.home + "/expand10-x/channel/2024-01-01.json", body)
        self.put(self.home + "/admission-auto/users.json", '{"t": "' + FAKE_SLACK_TOKEN + '"}')
        self.put(self.home + "/auto-register/2024-01-02.json", body)
        # データの形のファイルは本文が入るので、代入の形では除かない。設定の形のファイルは除く。
        self.put(self.home + "/auto-register/message-rows.csv", "text\npass" + "word: " + ASSIGNED + "\n")
        self.put(self.home + "/auto-register/db.conf", "pass" + "word=" + ASSIGNED + "\n")
        code, output = self.snapshot("--accept-excluded", self.home + "/admission-auto/users.json",
                                     "--accept-excluded", self.home + "/auto-register/2024-01-02.json",
                                     "--accept-excluded", self.home + "/auto-register/db.conf")
        self.assertEqual(code, 0, output)
        status = {i["p"]: i["s"] for i in self.manifest()["items"]}
        self.assertEqual(status[self.home + "/expand10-x/channel/2024-01-01.json"], "include")
        self.assertEqual(status[self.home + "/auto-register/message-rows.csv"], "include")
        self.assertEqual(status[self.home + "/admission-auto/users.json"], "excluded_secret_content")
        self.assertEqual(status[self.home + "/auto-register/2024-01-02.json"], "excluded_secret_content")
        self.assertEqual(status[self.home + "/auto-register/db.conf"], "excluded_secret_assignment")

    def test_work_records_are_not_dropped_by_the_wider_rule_of_the_configuration_archive(self):
        # 07PC の設定の書庫の判定では当たる形。06PC では作業の記録と台本なので、書庫に入れる。
        lines = {"window-only-x/pg.log": "STATEMENT: select 1 where lock_" + "key = hashtext('a')\n",
                 "target-add-x/step.py.orig": "to" + "ken = read_token_file(path)\n",
                 "window-only-x/mk.out": 'changed_k' + 'ey "x"\nchanged_k' + 'ey="SYNTH"\n',
                 "auto-register/short.conf": "pw" + "d=abc12\n"}
        for name, text in lines.items():
            self.put(self.home + "/" + name, text)
            self.assertTrue(A_REMOTE["secret_by_assignment"](name.rsplit("/", 1)[1], text.encode())
                            or name.endswith(".orig"), name)
        code, output = self.snapshot()
        self.assertEqual(code, 0, output)
        self.assertTrue({self.home + "/" + name for name in lines} <= self.included())

    def test_originals_are_archived_even_with_token_shaped_file_urls(self):
        name = "/srv/slacklogger/k22/originals/batch-1/0123abcd"
        self.put(name, '[{"ts": "1.0", "files": [{"url_private": "https://x/f?t=' + FAKE_SLACK_TOKEN + '"}]}]')
        code, output = self.snapshot()
        self.assertEqual(code, 0, output)
        self.assertIn(name, self.included())
        self.assertNotIn(FAKE_SLACK_TOKEN, output)

    def accept(self, *paths):
        return [value for path in paths for value in ("--accept-excluded", path)]

    def test_anything_excluded_from_a_data_directory_stops_the_snapshot(self):
        base = self.home + "/auto-register/"
        # 秘密の名前とディレクトリの規則は、圧縮・表計算・ダンプの形でも除く。拡張子では分けない。
        bad = [base + "gen/token-map.csv.gz", base + "gen/user-token-map.xlsx", base + "private/rows.dump",
               base + "secrets/list.txt", base + "owner.env", self.home + "/period4h-backup-x/rows.json"]
        for path in bad[:-1]:
            self.put(path, "synthetic\n")
        self.put(bad[-1], '{"t": "' + FAKE_SLACK_TOKEN + '"}')
        self.put(base + "gen/tool", ELF)
        bad.append(base + "gen/tool")
        self.link(base + "gen/api-token", "rows.csv")
        bad.append(base + "gen/api-token")
        # 検証用の場所で除いたものは、止める理由にしない。
        self.put(self.home + "/slacklogger-prototype-x/leak.json", '{"t": "' + FAKE_SLACK_TOKEN + '"}')
        code, output = self.snapshot()
        self.assertEqual(code, A.EXIT_MISMATCH, output)
        self.assertIn("phase=data_excluded files=%d" % len(bad), output)
        self.assertIn("excluded status=excluded_secret_name top=~/auto-register ext=.gz files=1 data_place=1", output)
        self.assertIn("excluded status=excluded_secret_content top=~/slacklogger-prototype-x ext=.json files=1\n",
                      output)
        self.assertEqual(list(self.out.glob("*/*.tar.gz.age")), [])
        marked = [line.split("\t") for line in next(self.out.glob("*/*.excluded.txt")).read_text().splitlines()]
        self.assertEqual(sorted(row[1] for row in marked if row[-1] == "data_place"), sorted(bad))
        # 1 つでも指定が足りなければ作らない。
        for missing in bad:
            with self.subTest(missing=missing):
                code, output = self.snapshot(*self.accept(*[p for p in bad if p != missing]))
                self.assertIn("phase=data_excluded files=1", output)
        code, output = self.snapshot(*self.accept(*bad))
        self.assertEqual(code, 0, output)
        self.assertEqual(self.check()[0], 0, self.check()[1])
        # 受け入れたものが、同じ大きさで書き換わった。
        path = self.target / bad[0].lstrip("/")
        path.write_text("SYNTHETIC\n")
        os.utime(path, ns=(1, 1))
        code, output = self.check()
        self.assertEqual(code, A.EXIT_MISMATCH, output)
        self.assertIn("new_or_changed=1 ", output)

    def test_build_directories_inside_a_data_directory_are_archived(self):
        base = self.home + "/plan-migration-x/"
        wanted = {base + name for name in ("target/rows.json", "target/rows.csv.gz", ".git/rows.tsv",
                                           "node_modules/p/rows.jsonl", "__pycache__/rows.sql",
                                           "deep/target/debug/rows.bin")}
        for path in wanted:
            self.put(path, "synthetic\n")
        code, output = self.snapshot()
        self.assertEqual(code, 0, output)
        self.assertTrue(wanted <= self.included(), wanted - self.included())
        self.assertEqual(self.manifest()["skipped"], [])

    def test_unread_directory_inside_a_data_directory_stops_the_snapshot(self):
        for place in ("/period4h-backup-x/pg", "/attachment-x"):
            with self.subTest(place=place):
                self.put(self.home + place + "/PG_VERSION", "17")
                self.put(self.home + place + "/base/1/100", "pg")
                code, output = self.snapshot()
                self.assertEqual(code, A.EXIT_MISMATCH, output)
                self.assertIn("phase=data_skipped dirs=1", output)
                self.assertIn(" unreadable=0 data_place=1", output)
                self.assertEqual(list(self.out.glob("*/*.tar.gz.age")), [])
                shutil.rmtree(self.target / (self.home + place).lstrip("/"))
        self.assertEqual(self.snapshot()[0], 0)
        # 書庫の後にできたら、check も通らない。
        self.put(self.home + "/period4h-backup-y/pg/PG_VERSION", "17")
        self.put(self.home + "/period4h-backup-y/pg/base/1/100", "pg")
        self.assertEqual(self.check()[0], A.EXIT_MISMATCH)

    def test_links_from_a_data_directory_need_their_content_in_the_archive(self):
        source = self.home + "/src/"
        self.put(source + "notes.txt", "n\n")
        self.put(source + "work/a.txt", "a\n")
        self.put(source + "tables/rows.csv", "c\n")
        self.put(source + "mixed/rows.csv", "c\n")
        self.put(source + "mixed/deep/b.log", "b\n")
        self.put(source + "built/rows.csv", "c\n")
        self.put(source + "built/target/rows.csv", "c\n")
        self.put(self.home + "/auto-register/holds-env/owner.env", "A=1\n")
        links = {"notes": source + "notes.txt", "workdir": source + "work", "tables": source + "tables",
                 "one-table": source + "tables/rows.csv", "mixed": source + "mixed", "built": source + "built",
                 "env-holder": self.home + "/auto-register/holds-env", "data": self.home + "/auto-register/gen"}
        for name, to in links.items():
            self.link(self.home + "/auto-register/" + name, to)
        # 検証用の場所からのリンクは、参照先が範囲の中なら数えない。
        self.link(self.home + "/slacklogger-prototype-x/notes", source + "notes.txt")
        code, output = self.snapshot(*self.accept(self.home + "/auto-register/holds-env/owner.env"))
        self.assertEqual(code, 0, output)
        outside = {i["p"].rsplit("/", 1)[1]: i["outside"] for i in self.manifest()["items"] if "outside" in i}
        self.assertEqual(outside, {name: links[name] for name in ("notes", "workdir", "mixed", "built", "env-holder")})
        self.assertIn("note kind=link_outside_scope n=5", output)

    def test_check_fails_when_only_a_link_starts_to_leave_the_scope(self):
        # リンク自体は書庫のときと同じで、参照先が後からできた。
        self.link(self.home + "/auto-register/later", self.home + "/not-in-scope")
        self.assertEqual(self.snapshot()[0], 0)
        self.assertEqual(self.check()[0], 0)
        self.put(self.home + "/not-in-scope/rows.csv", "x\n")
        code, output = self.check()
        self.assertEqual(code, A.EXIT_MISMATCH, output)
        self.assertIn(" new_or_changed=0 ", output)
        self.assertIn(" skipped_new_or_changed=0 ", output)
        self.assertIn(" new_outside_link=1 expected_copy_missing=0", output)

    def test_check_fails_when_only_an_expected_copy_is_not_confirmed(self):
        self.assertEqual(self.snapshot()[0], 0)
        code, output = self.check("--expect-elsewhere", self.home + "/auto-register/gen/rows.csv")
        self.assertEqual(code, A.EXIT_MISMATCH, output)
        self.assertIn(" new_or_changed=0 ", output)
        self.assertIn(" new_outside_link=0 expected_copy_missing=1", output)

    def test_check_fails_when_a_skipped_directory_becomes_partly_unreadable(self):
        if os.geteuid() == 0:
            self.skipTest("root は読める")
        target = self.home + "/slacklogger-sqlfix-x/target"
        self.put(target + "/a/rows.csv", "a\n")
        self.put(target + "/b/lib", "x")
        self.assertEqual(self.snapshot()[0], 0)
        locked = self.target / (target.lstrip("/") + "/b")
        locked.chmod(0)
        self.addCleanup(locked.chmod, 0o700)
        # 読めないと、中のファイルは減ったように見える。
        code, output = self.check()
        self.assertEqual(code, A.EXIT_MISMATCH, output)
        self.assertIn(" new_or_changed=0 ", output)
        self.assertIn(" skipped_new_or_changed=1 ", output)

    def test_summary_shows_no_path_below_the_top_directory_and_masks_ids(self):
        identifier = "C" + "0SYNTH12345"
        top = "private-%s_x" % identifier
        self.put(self.home + "/%s/%s/leak.conf" % (top, CHANNEL_DIR), "pass" + "word=" + ASSIGNED + "\n")
        self.put(self.home + "/%s/%s/target/a.csv" % (top, CHANNEL_DIR), "a")
        code, output = self.snapshot(*self.accept(self.home + "/%s/%s/leak.conf" % (top, CHANNEL_DIR)))
        self.assertEqual(code, 0, output)
        self.assertIn("excluded status=excluded_secret_assignment top=~/private-<id>_x ext=.conf files=1 data_place=1",
                      output)
        for hidden in (identifier, CHANNEL_DIR, "leak"):
            self.assertNotIn(hidden, output)
        # パスを含む一覧は 0600 のファイルだけ。
        self.assertIn(CHANNEL_DIR, self.excluded_text())

    def test_empty_file_is_not_a_copy_and_the_expected_copy_is_required(self):
        dump = self.home + "/maintenance-20261031/backups/k22.dump.age"
        empty = self.home + "/maintenance-20261031/state/empty.marker"
        self.put(dump, b"dump-bytes")
        self.put(empty, b"")
        copies = self.tmp / "copies"
        copies.mkdir()
        (copies / "k22.dump.age").write_bytes(b"dump-bytes")
        (copies / "empty").write_bytes(b"")
        args = ["--skip-copies-under", str(copies)]
        code, output = self.snapshot(*args, "--expect-elsewhere", empty)
        self.assertEqual(code, A.EXIT_MISMATCH, output)
        self.assertIn("expected_copy_missing", output)
        self.assertEqual(list(self.out.glob("*/*.tar.gz.age")), [])
        code, output = self.snapshot(*args, "--expect-elsewhere", dump)
        self.assertEqual(code, 0, output)
        self.assertIn("verified_elsewhere files=1 bytes=10", output)
        self.assertEqual({i["p"]: i["s"] for i in self.manifest()["items"]}[empty], "include")
        self.assertEqual(self.check(*args, "--expect-elsewhere", dump)[0], 0)
        (copies / "k22.dump.age").write_bytes(b"other-bytes")
        code, output = self.check(*args, "--expect-elsewhere", dump)
        self.assertEqual(code, A.EXIT_MISMATCH, output)
        self.assertIn("expected_copy_missing=1", output)

    def test_unreadable_directory_blocks_until_it_is_named(self):
        if os.geteuid() == 0:
            self.skipTest("root は読める")
        locked = self.target / "srv/slacklogger/dev/pgdata"
        self.put("/srv/slacklogger/dev/pgdata/secretish", "x")
        locked.chmod(0)
        self.addCleanup(locked.chmod, 0o700)
        code, output = self.snapshot()
        self.assertEqual(code, A.EXIT_FAILED, output)
        self.assertIn("unreadable_or_changed=1", output)
        accept = ["--accept-unreadable", "/srv/slacklogger/dev/pgdata"]
        code, output = self.snapshot(*accept)
        self.assertEqual(code, 0, output)
        self.assertEqual(self.check()[0], A.EXIT_MISMATCH)
        self.assertEqual(self.check(*accept)[0], 0)

    def test_garbled_remote_output_is_a_failure_without_a_traceback(self):
        for body in ('import sys\nprint("CNT|include|many|1", file=sys.stderr)\n',
                     'import sys\nprint("not json")\nprint("DONE|1", file=sys.stderr)\n'):
            program = self.tmp / "garbled.py"
            program.write_text(body)
            code, output = self.run_tool("list", "--profile", self.profile, "--remote-program", str(program))
            self.assertEqual(code, A.EXIT_FAILED, output)
            self.assertIn("phase=remote_bad_output", output)
            self.assertNotIn("many", output)


# 出してはいけないもの。どれも合成。
ROOM = "zzqroom"
SLACK_ID = "C" + "0SYNTH12345"
SLACK_ID_KEY = "C" + "0SYNTHKEY99"
LETTER_UUID = "-".join(("abcdef12", "2222", "3333", "4444", "555555555555"))
HEX_NAME = "deadbeef" * 3
ID_SHAPED_NAME = "DBPASS" + "WORD1"
VALUE = "VALUEMARK"
WINDOWS_USER = ROOM + "winuser"
# 名前を出してよい語。ID・UUID・長い 16 進は、語の一覧にあっても出さないことを確かめる。
WORDS = ("Service Environment ExecStart APP_HOST TOKEN_FILE config channel targets id name note host data desc "
         "description mode Task Principal UserId Command password Password enabled version "
         "api_key " + " ".join((SLACK_ID, LETTER_UUID, HEX_NAME)))
FIXED_PLACES = {"/etc/systemd/system", "~/.config/systemd/user", "/usr/local/libexec", "~/.config/slacklogger",
                "/srv/slacklogger/k22/config", "/srv/slacklogger/k22/pgdata", "/srv/slacklogger/k22/bin",
                "~/auto-register", "~/admission-auto", "~/resource-log", "~/plan-migration-2026-10-24/tools", "~",
                "/mnt/c/Users/*/slacklogger-ops"}
KEY_LINE = re.compile(
    r"^file=(?P<file>\d+) place=(?P<place>\S+) kind=(?P<kind>dropin|service|conf|script|json|other) "
    r"lines=(?P<lines>\d+) unkeyed=(?P<unkeyed>\d+) hidden=(?P<hidden>\d+) "
    r"hidden_secretish=(?P<hidden_secretish>-|[a-z]+:\d+(?:,[a-z]+:\d+)*) "
    r"secretish=(?P<secretish>\S+) keys=(?P<keys>\S+)(?P<flags>(?: encoding=utf-16)?(?: nul=1)?)$")
CATEGORIES = ("password passwd passphrase pwd secret token cookie credential bearer authorization auth salt "
              "webhook conninfo dsn key pass pw session").split()
COUNTS = r"-|(?:%(c)s):\d+(?:,(?:%(c)s):\d+)*" % {"c": "|".join(CATEGORIES)}
# 指定なしの出力は、番号・種類・決まった区分の語・決まった印だけ。
SUMMARY_LINE = re.compile(
    r"^file=(?P<file>\d+) kind=(?P<kind>dropin|service|conf|script|json|other) "
    r"secret_words=(?P<secret_words>" + COUNTS + r") unnamed=(?P<unnamed>" + COUNTS + r") "
    r"flags=(?P<flags>-|(?:no_keys|utf16|nul)(?:,(?:no_keys|utf16|nul))*)$")


class KeyListTest(Base):
    def build_tree(self):
        home = "/home/slackdev"
        base = home + "/.config/slacklogger"
        windows = "/mnt/c/Users/%s/slacklogger-ops" % WINDOWS_USER
        self.paths = {
            "dropin": "/etc/systemd/system/slacklogger-a.service.d/10-x.conf",
            "plan": base + "/public/plan.json",
            "notes": base + "/public/notes.conf",
            "named": "%s/%s-dir/%s.json" % (base, ROOM, SLACK_ID),
            "task": windows + "/task.xml",
            "script": windows + "/start.ps1",
            "bare": base + "/public/%s-bare.txt" % ROOM,
            "nobom": windows + "/nobom.xml",
        }
        self.put(self.paths["dropin"],
                 '[Service]\nEnvironment="APP_HOST=%s1" "TOKEN_FILE=/run/%s2/x" "%s_ENV=1"\n'
                 "ExecStart=/bin/true --config=/etc/%s3 --channel %s4 --%s-flag\n" % (VALUE, VALUE, ROOM, VALUE, VALUE, ROOM))
        self.put(self.paths["plan"], json.dumps({
            "targets": [{"id": SLACK_ID, "name": ROOM + "-alpha"}], SLACK_ID_KEY: 1, SLACK_ID: 2, LETTER_UUID: 3,
            HEX_NAME: 4, ROOM + "-beta": {"name": VALUE + "5"}, "経理の部屋": 6,
            # ID と同じ形になるキー名。名前は出さないが、区分は数える。
            ID_SHAPED_NAME: True, "C0SYNTH_" + ROOM: [ROOM + "-gamma"]}, ensure_ascii=False, indent=1) + "\n")
        self.put(self.paths["notes"], "\n".join((
            "host=" + VALUE + "6", ROOM + "-delta=1", ROOM + "_token_file=/run/x/y",
            "data=QUJDVkFMVUVNQVJL=", "desc=a " + VALUE + "7:rest, " + ROOM + "=b",
            "description: https://" + VALUE + "8:5432/?mode=" + VALUE + "9",
            "# memo " + ROOM + "-comment: api_key = $VAR " + ROOM + "_secret=$VAR",
            "; " + ROOM + "-epsilon = 1", VALUE + "BARE", ROOM + " " + VALUE + " words", "")))
        xml = ('<?xml version="1.0" encoding="UTF-16"?>\n<Task version="1.2">\n  <Principal><UserId>%s</UserId>'
               "</Principal>\n  <Command>%s10</Command>\n  <%sElement/>\n</Task>\n" % (WINDOWS_USER, VALUE, ROOM))
        self.put(self.paths["task"], xml.encode("utf-16"))
        # BOM の無い UTF-16 は読めない。NUL の印で分かるようにする。
        self.put(self.paths["nobom"], ("<a>%s12</a>\n" % VALUE).encode("utf-16-le"))
        self.put(self.paths["script"], '$channel = "%s-ps"\n$Password = $env:%s\n$%s_room = 1\n' % (ROOM, VALUE, ROOM))
        self.put(self.paths["named"], '{"enabled": true}\n')
        self.put(self.paths["bare"], "%s-line-one\n%s11\n" % (ROOM, VALUE))
        self.link("/etc/systemd/system/multi-user.target.wants/slacklogger-a.service", "/etc/%s-link" % ROOM)
        self.words = self.tmp / "words"
        # 語になるのはキーの位置の名前だけ。説明の文の語、tests の下、追跡していないファイルは語にしない。
        for name, text in (("deploy/words.txt", "\n".join(w + ": x" for w in WORDS.split())),
                           ("docs/prose.md", "説明の文に %s-delta と %s がある。" % (ROOM, ROOM)),
                           ("tests/words.txt", ROOM + "-delta: x"), ("scripts/tests/more.txt", ROOM + "-beta: x"),
                           (".local-notes/memo.txt", ROOM + "_token_file: x")):
            path = self.words / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text + "\n")
        subprocess.run(["git", "init", "-q", str(self.words)], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(self.words), "add", "deploy", "docs", "tests", "scripts"], check=True,
                       capture_output=True)

    def keys(self, *extra, archive=None, vocabulary=True):
        options = ["--vocabulary-repo", str(self.words)] if vocabulary else []
        return self.run_tool("keys", "--archive", str(archive or self.archive_path()), "--identity",
                             str(self.identity), *options, *extra)

    def numbered(self) -> dict:
        """手元の対応表から、試験の名前 → 番号。"""
        index = self.archive_path().with_name(self.archive_path().name + ".files.tsv")
        self.assertEqual(stat.S_IMODE(index.stat().st_mode), 0o600)
        paths = dict(line.split("\t")[::-1] for line in index.read_text().splitlines())
        return {name: int(paths[path]) for name, path in self.paths.items() if path in paths}

    def named(self, *numbers, **options):
        return self.keys(*[value for number in numbers for value in ("--names", str(number))], **options)

    def fingerprint(self, archive=None) -> str:
        return hashlib.sha256((archive or self.archive_path()).read_bytes()).hexdigest()[:16]

    def drop(self, *numbers, expect=None, exclude=None):
        options = [value for number in numbers for value in ("--drop", str(number))]
        if exclude:
            options += ["--exclude-list", str(exclude)]
        return self.keys("--expect", expect or self.fingerprint(), *options)

    def rows(self, output, form=KEY_LINE) -> dict:
        found = {}
        for line in output.splitlines()[:-1]:
            match = form.match(line)
            self.assertIsNotNone(match, line)
            found[int(match["file"])] = match.groupdict()
        return found

    def assert_nothing_private(self, output):
        for hidden in (VALUE, ROOM, "C0SYNTH", SLACK_ID, SLACK_ID_KEY, LETTER_UUID, HEX_NAME, ID_SHAPED_NAME, "経理",
                       "QUJDVkFM",
                       "5432", "rest", "/run/", "$VAR", "https"):
            self.assertNotIn(hidden.lower(), output.lower(), hidden)

    def test_default_output_has_numbers_kinds_and_fixed_words_only(self):
        self.assertEqual(self.snapshot()[0], 0)
        code, output = self.keys()
        self.assertEqual(code, 0, output)
        self.assert_nothing_private(output)
        rows = self.rows(output, SUMMARY_LINE)
        number = self.numbered()
        found = {name: (rows[n]["kind"], rows[n]["secret_words"], rows[n]["unnamed"], rows[n]["flags"])
                 for name, n in number.items() if n in rows}
        self.assertEqual(found, {
            "dropin": ("dropin", "token:1", "-", "-"),
            # `key` は伏せた ID の中の文字。誤って数える分には、確かめるファイルが増えるだけ。
            "plan": ("json", "key:1,password:1", "key:1,password:1", "-"),
            "notes": ("conf", "key:1,secret:1,token:1", "secret:1,token:1", "-"),
            "task": ("other", "-", "-", "utf16"),
            "script": ("script", "password:1", "-", "-"),
            "bare": ("other", "-", "-", "no_keys"),
            "nobom": ("other", "-", "-", "no_keys,nul")})
        self.assertEqual(len(rows), 7)
        self.assertEqual(output.splitlines()[-1],
                         "keys result=ok files=8 links=1 listed=7 fingerprint=" + self.fingerprint())
        # キーの名前と置き場所は出さない。
        for name in ("APP_HOST", "TOKEN_FILE", "Environment", "ExecStart", "api_key", "Password", "UserId",
                     "Command", "targets", "channel", "enabled", "description", "place=", "keys=", "secretish="):
            self.assertNotIn(name, output)

    def test_names_are_printed_only_for_the_numbers_asked_for(self):
        self.assertEqual(self.snapshot()[0], 0)
        self.assertEqual(self.keys()[0], 0)
        number = self.numbered()
        code, output = self.named(number["dropin"])
        self.assertEqual(code, 0, output)
        self.assertEqual(list(self.rows(output)), [number["dropin"]])
        self.assertIn("TOKEN_FILE", output)
        for other in ("api_key", "Password", "UserId", "targets", "enabled"):
            self.assertNotIn(other, output)
        self.assertEqual(output.splitlines()[-1],
                         "keys result=ok files=8 links=1 shown=1 fingerprint=" + self.fingerprint())
        code, output = self.named(number["script"], number["notes"])
        self.assertEqual(sorted(self.rows(output)), sorted([number["script"], number["notes"]]))
        self.assertNotIn("TOKEN_FILE", output)
        for bad in (0, 9, -1):
            code, output = self.named(number["dropin"], bad)
            self.assertEqual(code, A.EXIT_USAGE, output)
            self.assertIn("no_such_number", output)
            self.assertNotIn("file=", output)
        with self.assertRaises(SystemExit), mock.patch("sys.stderr", new_callable=io.StringIO):
            A.build_parser().parse_args(["keys", "--archive", "a", "--names", "1", "--drop", "1"])

    def test_named_output_has_only_known_names_counts_and_fixed_words(self):
        self.assertEqual(self.snapshot()[0], 0)
        code, output = self.named(*range(1, len(self.paths) + 1))
        self.assertEqual(code, 0, output)
        self.assert_nothing_private(output)
        rows = self.rows(output)
        number = self.numbered()
        self.assertEqual(sorted(number), sorted(self.paths))
        self.assertEqual(sorted(rows), list(range(1, len(self.paths) + 1)))
        self.assertIn("keys result=ok files=8 links=1 shown=8", output)
        allowed = set(WORDS.split())
        for row in rows.values():
            self.assertIn(row["place"], FIXED_PLACES)
            for field in ("keys", "secretish"):
                if row[field] != "-":
                    self.assertTrue(set(row[field].split(",")) <= allowed, row)
        def field(name, column):
            return rows[number[name]][column]
        self.assertEqual((field("dropin", "kind"), field("dropin", "lines"), field("dropin", "place")),
                         ("dropin", "3", "/etc/systemd/system"))
        self.assertEqual(field("dropin", "keys"), "APP_HOST,Environment,ExecStart,TOKEN_FILE,channel,config")
        self.assertEqual((field("dropin", "secretish"), field("dropin", "hidden")), ("TOKEN_FILE", "2"))
        self.assertEqual((field("plan", "kind"), field("plan", "keys")), ("json", "id,name,targets"))
        self.assertEqual(field("notes", "keys"), "api_key,data,desc,description,host")
        self.assertEqual((field("notes", "secretish"), field("notes", "hidden_secretish")),
                         ("api_key", "secret:1,token:1"))
        self.assertEqual((field("notes", "lines"), field("notes", "unkeyed")), ("10", "2"))
        self.assertEqual((field("task", "flags"), field("task", "place")),
                         (" encoding=utf-16", "/mnt/c/Users/*/slacklogger-ops"))
        self.assertEqual(field("task", "keys"), "Command,Principal,Task,UserId,version")
        self.assertEqual((field("script", "keys"), field("script", "secretish")), ("Password,channel", "Password"))
        self.assertEqual((field("named", "keys"), field("named", "place")), ("enabled", "~/.config/slacklogger"))
        self.assertEqual((field("bare", "keys"), field("bare", "hidden"), field("bare", "unkeyed")), ("-", "0", "2"))

    def test_a_secret_word_followed_by_a_space_and_a_value_is_flagged(self):
        value = "VALUE" + "MARK"
        for text, expected in (
                ("require" + "pass " + value, {"pass": 1}), ("<Arguments>-To" + "ken " + value + "</Arguments>", {"token": 1}),
                ('x -ArgumentList "-Pass' + 'word ' + value + '"', {"password": 1}),
                ("x '-Sec" + "ret " + value + "'", {"secret": 1}), ("api_to" + "ken " + value, {"token": 1}),
                ("# PW " + value, {"pw": 1}), ("ses" + "sion " + value, {"session": 1}),
                ('"pass' + 'word" ' + value, {"password": 1}), ("--db-pass " + value, {"pass": 1}),
                ("passed sessions " + value, {}), ("token", {}), ("plain " + value, {})):
            with self.subTest(text=text):
                row = A.k22_key_names.describe("a.conf", (text + "\n").encode(), {"unrelated"}, A.is_identifier)
                self.assertEqual(row["secret_words"], expected)
                self.assertEqual(row["keys"], [])
        row = A.k22_key_names.describe("a.conf", ("require" + "pass " + value + "\n").encode(),
                                       {"require" + "pass"}, A.is_identifier)
        self.assertEqual(row["secretish"], ["require" + "pass"])

    def test_vocabulary_has_keys_and_environment_names_but_not_prose(self):
        repository = self.tmp / "code"
        files = {"crates/a/src/lib.rs": "pub struct C {\n    pub(crate) listen_port: u16,\n    inner_name: String,\n}\n"
                                        'let v = std::env::var("SYNTH_APP_URL"); // %s-comment words\n' % ROOM,
                 "deploy/a.service": "[Service]\nNoNewPrivileges=yes\n# %s-note is here\n" % ROOM,
                 "docs/a.md": "会話の %s と plain words Mixed_Case の説明。\n" % ROOM,
                 "apps/tests/b.py": '%s_fixture = 1\n' % ROOM}
        for name, text in files.items():
            (repository / name).parent.mkdir(parents=True, exist_ok=True)
            (repository / name).write_text(text)
        subprocess.run(["git", "init", "-q", str(repository)], check=True, capture_output=True)
        subprocess.run(["git", "-C", str(repository), "add", "."], check=True, capture_output=True)
        words = A.k22_key_names.repository_vocabulary([repository])
        self.assertTrue({"listen_port", "inner_name", "SYNTH_APP_URL", "NoNewPrivileges"} <= words, words)
        for hidden in ("words", "plain", "Mixed_Case", ROOM, ROOM + "-comment", ROOM + "-note", ROOM + "_fixture"):
            self.assertNotIn(hidden, words)

    def test_default_vocabulary_is_this_repository_without_its_tests(self):
        self.assertEqual(self.snapshot()[0], 0)
        code, output = self.named(*range(1, len(self.paths) + 1), vocabulary=False)
        self.assertEqual(code, 0, output)
        # この試験のファイルにある合成のチャンネル名は、tests の下なので語に入らない。
        self.assert_nothing_private(output)
        self.assertIn("Environment", output)

    def test_dropped_file_is_left_out_of_the_next_archive(self):
        self.assertEqual(self.snapshot()[0], 0)
        first = self.archive_path()
        self.assertEqual(self.keys()[0], 0)
        number = self.numbered()
        excluded = self.tmp / "exclude.txt"
        code, output = self.drop(number["notes"])
        self.assertEqual(code, A.EXIT_USAGE, output)
        self.assertIn("exclude_list_required", output)
        for bad in ("0", "9", "-1"):
            code, output = self.drop(bad, exclude=excluded)
            self.assertIn("no_such_number", output)
        self.assertFalse(excluded.exists())
        code, output = self.drop(number["notes"], number["named"], exclude=excluded)
        self.assertEqual(code, 0, output)
        self.assertIn("added=2 total=2", output)
        self.assert_nothing_private(output)
        self.assertEqual(stat.S_IMODE(excluded.stat().st_mode), 0o600)
        self.assertEqual(sorted(excluded.read_text().splitlines()),
                         sorted([self.paths["notes"], self.paths["named"]]))
        # 同じ番号をもう一度指定しても増えない。次の番号は足される。
        self.assertIn("added=0 total=2", self.drop(number["notes"], exclude=excluded)[1])
        self.assertIn("added=1 total=3", self.drop(number["bare"], exclude=excluded)[1])
        for path in list(first.parent.iterdir()):
            path.unlink()
        excluded.write_text(excluded.read_text() + "/etc/systemd/system/slacklogger-gone.conf\n")
        code, output = self.snapshot("--exclude-list", str(excluded))
        self.assertEqual(code, 0, output)
        self.assertIn("exclude_list listed=4 excluded=3 unused=1", output)
        self.assert_nothing_private(output)
        files, _ = self.plaintext()
        status = self.manifest_status(files)
        for name in ("notes", "named", "bare"):
            self.assertNotIn(self.paths[name].lstrip("/"), files)
            self.assertEqual(status[self.paths[name]], "excluded_by_review")
        self.assertIn("keys result=ok files=5 ", self.keys()[1])
        # check は、書庫の記録から外したものを引き継ぐ。
        code, output = self.check()
        self.assertEqual(code, 0, output)

    def test_drop_needs_the_fingerprint_of_the_archive_that_was_checked(self):
        self.assertEqual(self.snapshot()[0], 0)
        first = self.fingerprint()
        self.assertIn(" fingerprint=" + first, self.keys()[1])
        excluded = self.tmp / "exclude.txt"
        code, output = self.keys("--drop", "1", "--exclude-list", str(excluded))
        self.assertEqual(code, A.EXIT_USAGE, output)
        self.assertIn("expect_required", output)
        wrong = "0" * 16 if first != "0" * 16 else "1" * 16
        for extra in (("--drop", "1", "--exclude-list", str(excluded)), ("--names", "1"), ()):
            code, output = self.keys("--expect", wrong, *extra)
            self.assertEqual(code, A.EXIT_MISMATCH, output)
            self.assertIn("fingerprint_mismatch", output)
            self.assertNotIn("file=", output)
        self.assertFalse(excluded.exists())
        code, output = self.drop(1, expect=first, exclude=excluded)
        self.assertEqual(code, 0, output)
        self.assertIn(" fingerprint=" + first, output)
        # 作り直した書庫に、前の書庫の番号は使えない。
        before = excluded.read_text()
        code, output = self.snapshot("--exclude-list", str(excluded), "--replace", str(self.archive_path()))
        self.assertEqual(code, 0, output)
        code, output = self.drop(2, expect=first, exclude=excluded)
        self.assertIn("fingerprint_mismatch", output)
        self.assertEqual(excluded.read_text(), before)

    def test_replace_removes_only_the_previous_archive_and_its_files(self):
        excluded = self.tmp / "exclude.txt"
        excluded.write_text(self.paths["bare"] + "\n")
        self.assertEqual(self.snapshot("--exclude-list", str(excluded))[0], 0)
        first = self.archive_path()
        self.assertEqual(self.keys()[0], 0)
        # 途中で止まった keys の残り。
        (first.parent / (first.name + ".files.tsv.tmp")).write_text("x\n")
        others = [first.parent / "memo.txt", first.parent / (first.name + ".memo"),
                  first.parent / "pc07-config-20000101T000000Z.tar.gz.age.sha256"]
        for other in others:
            other.write_text("keep\n")
        related = sorted(p.name for p in first.parent.iterdir()
                         if p.name.startswith(first.name) and p not in others)
        self.assertEqual(related, [first.name + s for s in (
            "", ".excluded.txt", ".files.tsv", ".files.tsv.tmp", ".sha256", ".summary.json")])
        code, output = self.snapshot("--replace", str(first))
        self.assertEqual(code, 0, output)
        self.assertIn("replaced files=6\n", output)
        self.assertIn("other_archives n=0\n", output)
        self.assert_nothing_private(output)
        for name in related:
            self.assertFalse((first.parent / name).exists(), name)
        for other in others:
            self.assertTrue(other.is_file(), other.name)
        new = self.archive_path()
        self.assertNotEqual(new.name, first.name)
        self.assertTrue(new.with_name(new.name + ".sha256").is_file())
        self.assertEqual(self.run_tool("verify", "--archive", str(new), "--identity", str(self.identity))[0], 0)

    def test_snapshot_counts_the_other_archives_of_the_same_scope(self):
        code, output = self.snapshot()
        self.assertEqual(code, 0, output)
        self.assertIn("other_archives n=0\n", output)
        first = self.archive_path()
        # 別の日の書庫と、途中で止まった回の書きかけは数える。ほかの範囲と、関係するファイルは数えない。
        for relative in ("slacklogger-archive-pc07-config-20000101/pc07-config-20000101T000000Z.tar.gz.age",
                         "slacklogger-archive-pc07-config-20000101/pc07-config-20000102T000000Z.tar.gz.age.partial",
                         "slacklogger-archive-pc07-config-20000101/pc07-config-20000103T000000Z.tar.gz.age.sha256",
                         "slacklogger-archive-pc06-data-20000101/pc06-data-20000101T000000Z.tar.gz.age",
                         "elsewhere/pc07-config-20000104T000000Z.tar.gz.age"):
            (self.out / relative).parent.mkdir(exist_ok=True)
            (self.out / relative).write_text("x\n")
        code, output = self.snapshot()
        self.assertEqual(code, 0, output)
        self.assertIn("other_archives n=3\n", output)
        # --replace が消すのは、指定した 1 つだけ。
        code, output = self.snapshot("--replace", str(first))
        self.assertEqual(code, 0, output)
        self.assertIn("other_archives n=3\n", output)
        self.assert_nothing_private(output)

    def test_replace_reports_what_is_left_when_files_cannot_be_removed(self):
        self.assertEqual(self.snapshot()[0], 0)
        first = self.archive_path()
        self.assertEqual(self.keys()[0], 0)
        stuck = {first.name, first.name + ".summary.json"}
        real_unlink = Path.unlink

        def unlink(path, *args, **kwargs):
            if path.name in stuck:
                raise PermissionError("synthetic")
            return real_unlink(path, *args, **kwargs)

        with mock.patch.object(Path, "unlink", unlink):
            code, output = self.snapshot("--replace", str(first))
        self.assertEqual(code, A.EXIT_FAILED, output)
        self.assertNotIn("replaced files", output)
        self.assertNotIn("snapshot result=pass", output)
        self.assert_nothing_private(output)
        # 消せないものがあっても、ほかは消す。残った数と、できた新しい書庫の名前を出す。
        match = re.search(r"phase=replace_failed removed=2 remaining=2 new_file=(\S+)", output)
        self.assertIsNotNone(match, output)
        new = self.out / match[1]
        self.assertTrue(new.is_file())
        self.assertNotEqual(new, first)
        self.assertEqual(sorted(p.name for p in first.parent.iterdir() if p.name.startswith(first.name)),
                         sorted(stuck))
        # 古い書庫が残っているので、数に入る。
        self.assertIn("other_archives n=1\n", output)
        self.assertEqual(self.run_tool("verify", "--archive", str(new), "--identity", str(self.identity))[0], 0)

    def test_replace_keeps_the_previous_archive_when_the_new_one_fails(self):
        self.assertEqual(self.snapshot()[0], 0)
        first = self.archive_path()
        before = {p.name: p.read_bytes() for p in first.parent.iterdir()}
        locked = self.target / self.paths["plan"].lstrip("/")
        locked.chmod(0)
        code, output = self.snapshot("--replace", str(first))
        locked.chmod(0o600)
        self.assertEqual(code, A.EXIT_FAILED, output)
        self.assertIn("phase=incomplete", output)
        self.assertNotIn("replaced", output)
        for name, data in before.items():
            self.assertEqual((first.parent / name).read_bytes(), data, name)

    def test_replace_takes_only_a_configuration_archive_of_this_tool(self):
        self.assertEqual(self.snapshot()[0], 0)
        first = self.archive_path()
        elsewhere = self.tmp / "elsewhere"
        elsewhere.mkdir()
        wrong_name = elsewhere / "pc06-data-20261127T000000Z.tar.gz.age"
        shutil.copy(first, wrong_name)
        not_a_file = elsewhere / "pc07-config-20261127T000001Z.tar.gz.age"
        os.symlink(str(first), str(not_a_file))
        unreadable = elsewhere / "pc07-config-20261127T000002Z.tar.gz.age"
        unreadable.write_text("not an archive\n")
        missing = elsewhere / "pc07-config-20261127T000003Z.tar.gz.age"
        for target, reason in ((wrong_name, "replace_not_an_archive"), (not_a_file, "replace_not_an_archive"),
                               (missing, "replace_not_an_archive"), (unreadable, "phase=")):
            code, output = self.snapshot("--replace", str(target))
            self.assertNotEqual(code, 0, output)
            self.assertIn(reason, output)
            self.assertNotIn("snapshot result=pass", output)
        for kept in (first, wrong_name, not_a_file, unreadable):
            self.assertTrue(os.path.lexists(str(kept)), kept.name)
        self.assertEqual(self.archive_path(), first)
        # 名前が合っていても、記録の範囲が違う書庫は消さない。
        with mock.patch.object(A, "read_archive", return_value=({"profile": "pc06-data", "items": []}, {})):
            code, output = self.snapshot("--replace", str(first))
        self.assertEqual(code, A.EXIT_USAGE, output)
        self.assertIn("replace_not_an_archive", output)
        self.assertTrue(first.is_file())

    def test_exclude_list_that_cannot_be_trusted_stops_the_snapshot(self):
        relative = self.tmp / "relative.txt"
        relative.write_text("etc/systemd/system/x.conf\n")
        for path, reason in ((self.tmp / "missing.txt", "exclude_list_unreadable"),
                             (relative, "exclude_list_bad_line")):
            code, output = self.snapshot("--exclude-list", str(path))
            self.assertEqual(code, A.EXIT_USAGE, output)
            self.assertIn(reason, output)
            self.assertEqual(list(self.out.glob("*/*.tar.gz.age")), [])

    def test_keys_needs_a_usable_vocabulary_and_a_configuration_archive(self):
        self.assertEqual(self.snapshot()[0], 0)
        empty = self.tmp / "not-a-repository"
        empty.mkdir()
        code, output = self.run_tool("keys", "--archive", str(self.archive_path()), "--identity", str(self.identity),
                                     "--vocabulary-repo", str(empty))
        self.assertEqual(code, A.EXIT_USAGE, output)
        self.assertIn("vocabulary_not_a_repository", output)
        self.assertNotIn("file=", output)
        renamed = self.archive_path().with_name("pc06-data-x.tar.gz.age")
        shutil.copy(self.archive_path(), renamed)
        code, output = self.keys(archive=renamed)
        self.assertIn("keys_only_for_pc07_config", output)

    def test_secrets_in_utf16_files_are_not_archived(self):
        windows = "/mnt/c/Users/someone/slacklogger-ops/"
        self.put(windows + "assigned.xml", ('<a pass' + 'word="' + ASSIGNED + '"/>\n').encode("utf-16"))
        self.put(windows + "token-be.xml", b"\xfe\xff" + ("<a>" + FAKE_SLACK_TOKEN + "</a>\n").encode("utf-16-be"))
        code, output = self.snapshot()
        self.assertEqual(code, 0, output)
        files, _ = self.plaintext()
        status = self.manifest_status(files)
        self.assertEqual(status[windows + "assigned.xml"], "excluded_secret_assignment")
        self.assertEqual(status[windows + "token-be.xml"], "excluded_secret_content")
        self.assertIn(self.paths["task"].lstrip("/"), files)


class SecretShapeTest(unittest.TestCase):
    """秘密の形の判定。値は合成で、秘密の検査の道具が反応しないように組み立てる。"""

    P, S, K, T, B = "pass" + "word", "sec" + "ret", "k" + "ey", "to" + "ken", "Bea" + "rer"
    V = "SYNTH" + "value0001"

    def found(self, name, text):
        data = text.encode()
        return A_REMOTE["secret_by_assignment"](name, data) or A_REMOTE["secret_by_content"](data)

    def test_secret_shapes_are_found(self):
        P, S, K, T, B, V = self.P, self.S, self.K, self.T, self.B, self.V
        for name, text in (
                ("a.conf", P + "=ab#cdefgh12345"), ("a.conf", P + "=abc12"), ("a.conf", S + "=/Ab3dEfGh9+Zz=="),
                ("a.conf", "pwd=" + V), ("a.conf", "SLACK_COOKIE=" + V), ("a.conf", "CURSOR_" + K + "=" + V),
                ("a.conf", "auth_" + K + "=" + V), ("a.conf", "credential=" + V), ("a.conf", "bearer=" + V),
                ("a.conf", "api-" + K + ": " + V), ("a.conf", K + '="abc"'),
                ("a.conf", "Authorization: " + B + " " + V),
                ("a.service", 'ExecStart=/usr/bin/curl -H "Authorization: ' + B + " " + V + '" https://x'),
                ("a.py", "h = {'Authorization': '" + B + " " + V + "'}"),
                ("a.yaml", S + ":\n  " + V), ("a.yaml", P + ": |\n  " + V), ("a.yaml", "  " + S + ": >-  # c\n\n    " + V),
                ("a.yaml", S + ":\n  - " + V), ("a.yaml", S + ": # c\n  " + V), ("a.json", '{"' + T + '":\n  "' + V + '"}'),
                ("a.conf", P + "=(abc)"), ("a.conf", P + "=#abc"), ("a.conf", P + ":#abc"), ("a.conf", P + ' = "x"'),
                ("a.conf", P + "=$ab!cd"), ("a.conf", P + '="${A:-fallbackvalue}"'), ("a.conf", "PGPASSWORD=" + V),
                ("a.service", "SetCredential=name:" + V), ("a.py", "SIGNING_" + K.upper() + ' = "x1"'),
                ("a.py", 'cfg = {"api-' + K + '": "abc"}'), ("a.sh", T.upper() + "=" + V),
                ("a.sh", "AUTH_" + K.upper() + "=abc"), ("a.sh", 'curl "https://x/?' + T + "=" + V + '"'),
                ("a.ps1", "$" + S + " = '" + V + "'"),
                # 台本の控えでも引用符のある値は見る。控えでない接尾辞は、台本とみなさない。
                ("a.py.orig-20261016", T.upper() + ' = "' + V + '"'), ("a.sh.bak", T.upper() + "=" + V),
                ("a.py.conf", T + "=abc"), ("a.conf.bak", T + " = abc"), ("a.py.json", T + ": abc")):
            with self.subTest(name=name, text=text):
                self.assertTrue(self.found(name, text))

    def test_references_paths_and_ordinary_lines_are_not_secrets(self):
        P, S, K, T, B = self.P, self.S, self.K, self.T, self.B
        for name, text in (
                ("a.conf", P + "="), ("a.conf", P + '=""'), ("a.conf", P + "_encryption = scram-sha-256"),
                ("a.conf", "#ssl_passphrase_command = ''"), ("a.conf", "ssl_" + K + "_file = 'server." + K + "'"),
                ("a.service", "Environment=TOKEN_FILE=/run/x/y"),
                ("a.service", "LoadCredential=" + T + ":/etc/x/credential"),
                ("a.service", "LoadCredential=" + T + ":db-cred"), ("a.service", "ImportCredential=slacklogger.*"),
                ("a.service", "KeyringMode=private"),
                ("a.conf", T + "=$TOKEN"), ("a.conf", T + '="${TOKEN}"'), ("a.conf", T + "=${#TOKEN}"),
                ("a.conf", T + "=${list[@]}"), ("a.conf", P + "=${A:?set it}"), ("a.conf", T + "=%h/.config/x/y"),
                ("a.conf", S + "=/etc/slacklogger/x"), ("a.conf", K + "=~/keys/a"), ("a.conf", K + "=./a.pub"),
                ("a.conf", T + "=<TOKEN>"), ("a.conf", T + "={" + T + "}"),
                ("a.json", '{"' + K + '": null}'), ("a.json", '{"' + S + '": {\n "name": 1}}'),
                ("a.json", '{"' + T + '": [\n ]}'),
                ("a.yaml", S + ":\n  name: x"), ("a.yaml", S + ":\n  - name: x"), ("a.yaml", S + ":\nnext: 1"),
                ("a.yaml", S + ": # c\nother: 1"),
                ("a.service", 'ExecStart=/usr/bin/curl -H "Authorization: ' + B + ' $TOKEN" https://x'),
                ("a.py", 'h = {"Authorization": "' + B + ' " + ' + T + "}"),
                ("a.py", 'h = {"Authorization": f"' + B + " {" + T + '}"}'),
                ("a.py", T + " = read_token_file(path)\n" + S + " = os.environ.get(NAME)\n"),
                ("a.py", "if " + T + ' == "":\n    pass\n'),
                ("a.py", K + " = '%s_%s' % (kind, verdict)"), ("a.py", 'd = {"' + K + '": "id"}'),
                ("a.sh", T + '="$(cat "$file")"\n' + P + "=$1\n"), ("a.sh", K + '="${line%%=*}"'),
                ("a.sh", 'if [ "$' + K + '" == "x" ]; then :; fi'), ("a.sh", 'echo "Enter ' + P + ': now"'),
                ("a.ps1", "$" + T + " = Get-Content $path"), ("a.rs", "let k = Key::new();"),
                *[("a.py" + suffix, T + " = read_token_file(path)\n" + K + " = name") for suffix in (
                    ".bak", ".bak-before-fast10-20261110", ".orig", ".orig-20261016b", ".prev", ".prev4",
                    ".prev-20261016-221652", ".new", ".pre-163", ".d4f481aa")],
                ("a.sh.orig", 'echo "' + P + ': now"')):
            with self.subTest(name=name, text=text):
                self.assertFalse(self.found(name, text))


class NoSeparatorSecretTest(unittest.TestCase):
    """区切りの記号が無い形、URL の中の認証、短い名前、3 つ重ねた引用符。値は合成。"""

    P, S, K, T, V = "pass" + "word", "sec" + "ret", "k" + "ey", "to" + "ken", "SYNTH" + "value0001"
    R = "require" + "pass"

    def found(self, name, text):
        return SecretShapeTest.found(self, name, text)

    def check_all(self, cases, expected):
        for name, text in cases:
            with self.subTest(name=name, text=text):
                self.assertEqual(self.found(name, text), expected)

    def test_credentials_in_urls(self):
        V, T = self.V, self.T
        self.check_all((
            ("a.conf", "url=https://user:" + V + "@example.invalid/x"), ("a.conf", "redis://:" + V + "@127.0.0.1/0"),
            ("a.py", 'U = "amqp://u:abc@h"'), ("a.service", "Environment=HTTPS_PROXY=http://u:" + V + "@h:8080"),
            ("a.json", '{"u": "smtp://u:' + V + '@h"}'), ("a.conf", "x=https://u:${A:-fallback}@h"),
            ("a.conf", "x=https://u:${A}tail@h"), ("a.sh", "curl https://x-access-" + T + ":" + V + "@h.invalid")), True)
        self.check_all((
            ("a.conf", "x=https://u:${A}@h"), ("a.sh", 'curl "https://u:$PW_VALUE@h"'), ("a.conf", "x=https://u:<pw>@h"),
            ("a.py", 'U = "amqp://%s:%s@%s" % (a, b, c)'), ("a.py", 'U = f"redis://{user}:{value}@{host}"'),
            ("a.conf", "x=https://example.invalid:443/users/@me"), ("a.conf", "x=ssh://git@example.invalid/x"),
            ("a.conf", "remote=git@example.invalid:org/repo.git"), ("a.conf", "x=http://[::1]:8080/@x"),
            ("a.conf", "x=https://user@example.invalid/")), False)

    def test_names_followed_by_a_space_and_a_value(self):
        P, S, T, V, R = self.P, self.S, self.T, self.V, self.R
        self.check_all((
            ("a.conf", R + " " + V), ("a.conf", "# " + R + " " + V), ("a.conf", "; master" + "auth " + V),
            ("a.conf", P + " " + V), ("a.conf", "  " + P + " " + V + "   # note"), ("a.conf", P + " " + V + "\r\n"),
            ("a.conf", S + " " + V), ("a.conf", T + " " + V), ("a.conf", "pass" + "phrase " + V),
            ("a.conf", "pass" + "wd " + V), ("a.conf", P + ' "two words"'), ("a.sh", R + " " + V),
            ("a.py", P + ' "x1"'),
            ("a.conf", R + " ab" + '"' + "cd12"),
            ("netrc", "machine h.invalid login u " + P + " ab'cd12"),
            ("netrc", "machine h.invalid login u " + P + " " + V),
            ("netrc", "default login u " + P + " " + V + " account a"),
            ("a.sql", "ALTER ROLE r " + P.upper() + " '" + V + "';"),
            ("a.sql", "CREATE USER u WITH ENCRYPTED " + P.upper() + " '" + V + "';")), True)
        self.check_all((
            ("a.conf", "# " + P + " must be set"), ("a.conf", "# " + S + " rotation"), ("a.conf", "# " + T + " refresh"),
            ("a.conf", P + " required pam_unix.so"), ("a.conf", P + " $VALUE"), ("a.conf", P + " <VALUE>"),
            ("a.conf", R + " ${REDIS_VALUE}"), ("a.conf", R), ("a.conf", T + "_file /run/x/y"),
            ("a.conf", P + " /etc/x/y"), ("a.hcl", S + ' "transit" {'), ("a.py", '"""\n    ' + T + " file\n" + '"""\n'),
            ("a.sh", "pass" + "wd -l slackdev"), ("netrc", "machine h.invalid login u " + P + " $VALUE"),
            ("a.sql", "ALTER ROLE r " + P.upper() + " NULL;"),
            ("a.sh", 'read -r -s -p "' + P + ' " value'), ("a.py", 'print("old ' + P + ' " + str(n))')), False)

    def test_command_line_options_followed_by_a_value(self):
        P, S, K, T, V = self.P, self.S, self.K, self.T, self.V
        option = "-" + T.capitalize()
        self.check_all((
            ("a.ps1", "run.exe " + option + " " + V), ("a.xml", "<Arguments>" + option + " " + V + "</Arguments>"),
            ("a.ps1", 'Start-Process x -ArgumentList "' + option + " " + V + '"'),
            ("a.ps1", "Start-Process x -ArgumentList '" + option + " " + V + "'"),
            ("a.service", "ExecStart=/bin/x --" + T + " " + V), ("a.service", "ExecStart=/bin/x --db-" + P + " " + V),
            ("a.sh", "x --api-" + K + " " + V), ("a.sh", "x -pw " + V), ("a.sh", "x --db-pass " + V),
            ("a.py", 'c = "x --' + T + " 'abc'\""), ("a.ps1", "x -" + P.capitalize() + " 'abc def'"),
            ("a.conf", "cmd=x -" + S + ' "' + V + '"'), ("a.ps1.orig", "x " + option + " " + V),
            ("a.xml", "<Arguments>" + option + " &quot;" + V + "&quot;</Arguments>")), True)
        self.check_all((
            ("a.sh", "psql --no-" + P + " -h host"), ("a.sh", "x --" + T + "-file /run/x/y"),
            ("a.sh", "x --" + P + "-stdin"), ("a.ps1", "x " + option + " $value"), ("a.ps1", 'x ' + option + ' "$value"'),
            ("a.ps1", "x " + option + " (Get-Content $path)"), ("a.ps1", "x " + option + " $(Get-Content $path)"),
            ("a.sh", "x --" + T + " ${VALUE}"), ("a.sh", "x --" + T + " <VALUE>"), ("a.sh", "x --" + T + " /etc/x/y"),
            ("a.ps1", "powershell -ExecutionPolicy Bypass -File a.ps1"), ("a.sh", "x --bypass abc"),
            ("a.ps1", "Get-" + S.capitalize() + " -Name x"), ("a.py", 'help_text = "use --' + T + ' VALUE"'),
            ("a.sh", "grep -- '--" + T + " ' file"),
            ("a.xml", "<Arguments>" + option + " &quot;$value&quot;</Arguments>")), False)

    def test_names_ending_in_pass_pw_or_session(self):
        V = self.V
        self.check_all((
            ("a.conf", "PASS=" + V), ("a.conf", "DB_PASS=abc"), ("a.conf", "dbPass: abc"), ("a.conf", "SMTPPASS=abc"),
            ("a.conf", "PW=abc"), ("a.conf", "smtp_pw = abc"), ("a.conf", "session=" + V), ("a.sh", "SESSION=" + V),
            ("a.sh", "PASS=" + V), ("a.py", 'PASS = "x1"'), ("a.json", '{"session": "' + V + '"}')), True)
        self.check_all((
            ("a.conf", "bypass=abc"), ("a.conf", "BYPASS: abc"), ("a.conf", "compass=abc"), ("a.conf", "surpass=abc"),
            ("a.conf", "sessions=abc"), ("a.conf", "session_timeout = 10"), ("a.conf", "passed=3"),
            ("a.conf", "session_preload_libraries = 'x'"), ("a.sh", 'echo "PASS: ok"'), ("a.sh", "PASS=$((PASS+1))"),
            ("a.sh", 'session="$1"'), ("a.py", "session = requests.Session()"), ("a.conf", "PASS=/run/x/y")), False)

    def test_values_in_triple_quotes(self):
        P, S, K, T, V = self.P, self.S, self.K, self.T, self.V
        double, single = '"' * 3, "'" * 3
        self.check_all((
            ("a.py", T.upper() + " = " + single + V + single), ("a.py", T.upper() + " = " + double + V + double),
            ("a.py", S + " = " + double + "\n    " + V + "\n" + double), ("a.py", P + " = r" + single + "x1" + single),
            ("a.toml", K + " = " + double + "\n" + V + double), ("a.sh", T + "=" + single + "abc" + single),
            ("a.py", T + " = " + double + "\n${A}\n" + V + "\n" + double),
            ("a.py", 'd = {"' + T + '": ' + double + V + double + "}")), True)
        self.check_all((
            ("a.py", T + " = " + double * 2), ("a.py", P + " = " + single * 2),
            ("a.py", S + " = " + double + "\n${A}\n" + double),
            ("a.py", "def f():\n    " + double + "Return the cached " + T + ":\n    " + double + "\n    return value\n")),
            False)

    def test_webhook_auth_and_salt(self):
        V = self.V
        hook, host = "web" + "hook", "https://hooks." + "slack.com"
        path = "/T000SYN/B000SYN/" + V
        self.check_all((
            ("a.conf", "url=" + host + "/services" + path), ("a.py", 'U = "' + host + "/services" + path + '"'),
            ("a.sh", "curl -d x " + host + "/triggers" + path), ("a.json", '{"u": "' + host + "/workflows" + path + '"}'),
            ("a.conf", hook + "=https://h.invalid/services/" + V), ("a.conf", hook.upper() + "_URL=https://h.invalid/x"),
            ("a.json", '{"' + hook + 'Url": "https://h.invalid/x"}'), ("a.sh", "x --" + hook + "-url https://h.invalid/x"),
            ("a.conf", "auth=" + V), ("a.conf", "BASIC_AUTH: user:abc"), ("a.conf", "auth=trustworthy1"),
            ("a.sh", "x --auth " + V), ("a.service", "ExecStart=/bin/x -auth " + V), ("a.sh", "x --basic-auth u:abc"),
            ("a.conf", "salt=" + V), ("a.conf", "PASSWORD_SALT = abc"), ("a.py", 'SALT = "x1"'),
            # 方式の名前を数えないのは auth だけ。
            ("a.conf", self.P + "=trust"), ("a.sh", "x --" + self.P + " basic")), True)
        self.check_all((
            ("a.conf", hook + "_enabled=true"), ("a.conf", hook + "=${HOOK_VALUE}"), ("a.conf", hook + "_url=/run/x/y"),
            ("a.sh", 'curl "' + host + '/services/${HOOK_PATH}"'), ("a.conf", "# " + host + "/services/..."),
            ("a.sh", "initdb --auth=trust --auth-host=scram-sha-256 -D x"), ("a.sh", "initdb --auth trust"),
            ("a.sh", "initdb --auth=peer"), ("a.conf", "auth = md5"), ("a.conf", "smtpd_sasl_auth: yes"),
            ("a.conf", 'auth="basic"'), ("a.conf", "auth_type = md5"), ("a.conf", "auth_file = /etc/x/userlist"),
            ("a.sh", "x --no-auth -v"), ("a.sh", 'salt="$(openssl rand -hex 8)"'), ("a.py", "salt = os.urandom(16)"),
            ("a.sh", "openssl enc -aes-256-cbc -salt -in a")), False)

    def test_passwords_on_curl_and_mysql_command_lines(self):
        V = self.V
        # 秘密の検査の道具が反応しないように、コマンド名も実行時に組み立てる。
        C = "cu" + "rl"
        self.check_all((
            ("a.sh", C + " -u user:" + V + " https://h.invalid"), ("a.sh", C + ' -sSfu "user:' + V + '" https://h.invalid'),
            ("a.ps1", C + ".exe --user user:" + V), ("a.sh", C + " --user=user:" + V + " x"),
            ("a.sh", C + " -uuser:" + V + " x"), ("a.sh", C + " -s \\\n  -u user:" + V + " x"),
            ("a.sh", C + " -s \\\r\n  -u user:" + V + " x"), ("a.sh", C + " --proxy-user u:" + V),
            ("a.py", 'run("' + C + ' -u user:' + V + ' x")'), ("a.sh", C + ' -u "$USER_NAME:' + V + '" x'),
            ("a.sh", "mysql -u root -p" + V + " db"), ("a.sh", "mysqldump -h h -p'" + V + "' db"),
            ("a.sh", "mariadb-dump \\\n -p" + V)), True)
        self.check_all((
            ("a.sh", C + ' -u "$USER_NAME:$PASS_VALUE" x'), ("a.sh", C + ' -u "${U}:${P}" x'), ("a.sh", C + " -u user x"),
            ("a.sh", C + " https://example.invalid:443/x"), ("a.sh", "date -u +%H:%M:%S"),
            ("a.sh", C + " x; date -u +%Y-%m-%dT%H:%M:%SZ"), ("a.sh", "docker run -u 1000:1000 img"),
            ("a.sh", C + " --url http://h.invalid:80/x"), ("a.sh", C + " -H 'X-Trace: a:b' https://h.invalid"),
            ("a.sh", C + " -sS --unix-socket /run/x:y http://h.invalid/"), ("a.sh", "mysql -P 3306 -h h"),
            ("a.sh", "mysql -P3306 -h h"),
            ("a.sh", "mysql -p -u root"), ("a.sh", 'mysql -p"$PASS_VALUE" db'), ("a.sh", "mkdir -p /var/lib/mysql"),
            ("a.sh", "systemctl show mysql -p ActiveState")), False)

    def test_backup_names_of_secret_files(self):
        by_name = A_REMOTE["secret_by_backup_name"]
        for name in ("server.key.bak", "server.pem.orig", "app.env.bak", "app.env.20261101", "id.agekey.new",
                     "server.key.bak.orig", "db-roles.json.pre-163", "app.env.BAK", "x.cred.prev2"):
            with self.subTest(name=name):
                self.assertTrue(by_name(name))
                self.assertFalse(A_REMOTE["secret_by_name"](name))
        # 元の名前で除くものは、そのまま除く。ふつうの控えは名前では除かない。
        self.assertTrue(by_name("token.sh.bak"))
        for name in ("a.conf.bak", "start.ps1.orig", "plan.json.bak", "keys.md.new", "monkey.bak"):
            self.assertFalse(by_name(name), name)


class WiderRulesInTheArchiveTest(Base):
    """pc07-config の書庫に、新しい形の秘密と、控えの名前の秘密のファイルが入らないこと。"""

    def build_tree(self):
        base = "/home/slackdev/.config/slacklogger/public"
        self.secret_files = {
            base + "/url.conf": "url=https://user:" + ASSIGNED + "@example.invalid\n",
            base + "/redis.conf": "require" + "pass " + ASSIGNED + "\n",
            base + "/short.conf": "DB_PA" + "SS=" + ASSIGNED + "\n",
            "/mnt/c/Users/someone/slacklogger-ops/task.xml":
                ("<Arguments>-To" + "ken " + ASSIGNED + "</Arguments>\n").encode("utf-16"),
        }
        self.named_files = (base + "/server.key.bak", base + "/db-roles.json.20261101")
        self.plain = base + "/plain.conf.bak"
        for path, text in self.secret_files.items():
            self.put(path, text)
        for path in self.named_files:
            self.put(path, "synthetic " + ASSIGNED + "\n")
        self.link(base + "/linked.key.orig", "plain.conf.bak")
        self.put(self.plain, "a=1\n")

    def test_they_are_not_archived(self):
        code, output = self.snapshot()
        self.assertEqual(code, 0, output)
        files, links = self.plaintext()
        self.assertEqual(set(files) - {A.MANIFEST_NAME}, {self.plain.lstrip("/")})
        self.assertEqual(links, {})
        status = self.manifest_status(files)
        for path in self.secret_files:
            self.assertEqual(status[path], "excluded_secret_assignment", path)
        for path in self.named_files + ("/home/slackdev/.config/slacklogger/public/linked.key.orig",):
            self.assertEqual(status[path], "excluded_secret_name", path)
        self.assertNotIn(ASSIGNED, output)


class HostOverrideTest(unittest.TestCase):
    def test_host_name_override_is_read_only_together_with_the_prefix(self):
        env = {"K22_ARCHIVE_HOSTNAME": "SEISAKUHP-06"}
        with mock.patch.dict(os.environ, env):
            os.environ.pop("K22_ARCHIVE_PREFIX", None)
            with mock.patch("socket.gethostname", return_value="elsewhere"), \
                    mock.patch("sys.stderr", new_callable=io.StringIO) as errors:
                code = A_REMOTE["main"]({"profile": "pc06-data", "mode": "list"})
        self.assertEqual(code, 3)
        self.assertEqual(errors.getvalue(), "ERR|host_mismatch\n")


if __name__ == "__main__":
    unittest.main()
