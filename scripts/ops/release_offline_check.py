#!/usr/bin/env python3
"""配布版の実行ファイルの `check` を、合成の設定だけで実行する。標準ライブラリだけを使う。

使い方:
  python3 -I release_offline_check.py --bin-dir <bundle>/bin [--only slacklogger-web ...]

build した機械で、実行ファイルが起動して設定を読めることを確かめる。本番の設定・token・DB は使わない。
`check` は手元のファイルを読むだけで、DB にも Slack にも接続しない。
本番の設定を新しい版が受け付けるかは、配置のときに本番の機械で `check` を実行して確かめる。

設定と秘密の代わりのファイルは、0700 の一時ディレクトリに 0600 で作り、終わったら消す。
終了コード: 0 全部成功 / 1 失敗 / 2 引数か実行ファイルが足りない。
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import uuid
from pathlib import Path

TIMEOUT_S = 60
DATABASE_URL = "postgres://synthetic_user:synthetic-password@127.0.0.1:1/synthetic_db\n"
SYNTHETIC_TOKEN = "synthetic-not-a-slack-token\n"
SYNTHETIC_CURSOR_KEY = "ab" * 32
SYNTHETIC_CLIENT = {"version": 1, "client_id": "100000.200000", "client_secret": "synthetic-client-secret"}


def uid(n: int) -> str:
    return str(uuid.UUID(int=n))


def web_document(files: dict) -> dict:
    return {
        "version": 2, "public_origin": "https://synthetic.invalid", "listen_port": 18083,
        "database_url_file": files["database"], "cursor_key_file": files["cursor"],
        "slack_credentials_file": files["client"], "allowed_team": "TSYNTHETIC1",
    }


def directory_document(files: dict) -> dict:
    return {
        "version": 1, "database_url_file": files["database"], "slack_token_file": files["token"],
        "scope": {"workspace_id": uid(1), "team_id": "TTEST", "channel_id": uid(2), "channel_slack_id": "CTEST"},
    }


def membership_document(files: dict) -> dict:
    return {
        "version": 1, "database_url_file": files["database"], "slack_token_file": files["token"],
        "scopes": [{
            "workspace_id": uid(1), "slack_team_id": "TTEST", "channel_id": uid(2), "slack_channel_id": "CTEST",
            "viewers": [{"principal_id": uid(3), "identity_link_id": uid(4), "slack_user_id": "UTEST"}],
        }],
    }


def avatars_document(files: dict) -> dict:
    return {
        "version": 1, "database_url_file": files["database"], "slack_token_file": files["token"],
        "workspace_id": uid(1), "channel_id": uid(2), "team_id": "TTEST",
    }


# 実行ファイル名 → (設定を作る関数（None は --help）, 成功の出力の形)
SERVICES = {
    "slacklogger": (None, r"^Usage: slacklogger"),
    "slacklogger-web": (web_document, r"^browser_check_ok$"),
    "slacklogger-directory": (directory_document, r"^directory_check_ok$"),
    "slacklogger-membership": (membership_document, r"^membership_check_ok$"),
    "slacklogger-avatars": (avatars_document, r"^avatar_check_ok mode=[A-Za-z0-9_-]+ scope=[A-Za-z0-9_-]+$"),
}


def write_private(path: Path, text: str) -> str:
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(text)
    os.chmod(path, 0o600)
    return str(path)


def make_files(root: Path) -> dict:
    return {
        "database": write_private(root / "database-url", DATABASE_URL),
        "token": write_private(root / "slack-token", SYNTHETIC_TOKEN),
        "cursor": write_private(root / "cursor.key", SYNTHETIC_CURSOR_KEY),
        "client": write_private(root / "oidc-client.json", json.dumps(SYNTHETIC_CLIENT)),
    }


def run_one(binary: Path, name: str, files: dict, root: Path) -> tuple[bool, str]:
    builder, marker = SERVICES[name]
    if builder is None:
        command = [str(binary), "--help"]
    else:
        config = write_private(root / (name + ".json"), json.dumps(builder(files)))
        command = [str(binary), "--config", config, "check"]
    try:
        # 環境は空に近くする。PG で始まる変数があると check は失敗する。
        done = subprocess.run(command, capture_output=True, text=True, timeout=TIMEOUT_S,
                              env={"PATH": "/usr/bin:/bin", "HOME": str(root)}, cwd=str(root))
    except subprocess.TimeoutExpired:
        return False, "timeout"
    except OSError as exc:
        return False, "spawn_" + type(exc).__name__
    if done.returncode != 0:
        # 合成の設定だけを渡しているので、実行ファイルの区分の文字列はそのまま出してよい。
        reason = (done.stderr.strip().splitlines() or [""])[0][:80]
        return False, "exit_%d %s" % (done.returncode, reason)
    if not re.search(marker, done.stdout, re.MULTILINE):
        return False, "marker_missing"
    return True, "ok"


def main(argv=None) -> int:
    parser = argparse.ArgumentParser(description="合成の設定で配布版の check を実行する")
    parser.add_argument("--bin-dir", required=True, type=Path)
    parser.add_argument("--only", nargs="+", choices=sorted(SERVICES), help="確かめる実行ファイルを指定する")
    args = parser.parse_args(argv)
    bin_dir = args.bin_dir
    if not bin_dir.is_dir():
        print("offline_check_error reason=bin_dir_missing", file=sys.stderr)
        return 2
    bin_dir = bin_dir.resolve()
    names = args.only or [n for n in sorted(SERVICES) if (bin_dir / n).is_file()]
    if not names or any(not (bin_dir / n).is_file() for n in names):
        print("offline_check_error reason=binary_missing", file=sys.stderr)
        return 2
    # check は祖先の symlink をたどらないので、実体のパスに作る。
    root = Path(tempfile.mkdtemp(prefix="release-offline-check-")).resolve()
    failed = 0
    try:
        os.chmod(root, 0o700)
        files = make_files(root)
        for name in names:
            ok, detail = run_one(bin_dir / name, name, files, root)
            failed += 0 if ok else 1
            print("offline_check name=%s result=%s%s" % (name, "ok" if ok else "failed", "" if ok else " " + detail))
    finally:
        shutil.rmtree(root, ignore_errors=True)
    print("offline_check_total checked=%d failed=%d" % (len(names), failed))
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
