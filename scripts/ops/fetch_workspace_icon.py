#!/usr/bin/env python3
"""用途: Slack のワークスペースのアイコンを取り、Web が配る場所に置く（07PC で実行）。

  python3 -I fetch_workspace_icon.py --config <avatars の設定> --output-dir <Web の設定の隣の workspace-icons> [--check]

`--config` は slacklogger-avatars の設定（slack_token_file、team_id、workspace_id）を読む。
呼ぶのは auth.test、team.info（bot の scope team:read）と画像の GET 1 回。DB には接続しない。
--check は取得と検査だけで、何も書かない。アイコンを変えたら実行し直す。Web の再起動は要らない。
token、URL、ID、ワークスペース名は表示しない。
"""
from __future__ import annotations

import argparse
import json
import os
import stat
import sys
import urllib.error
import urllib.parse
import urllib.request
import uuid
from pathlib import Path

API = "https://slack.com/api/"
IMAGE_HOSTS = frozenset({"avatars.slack-edge.com", "a.slack-edge.com"})
# 画面では 38px で表示する。高精細の画面でも足りる大きさから順に選ぶ。
SIZE_KEYS = ("image_132", "image_102", "image_230", "image_88", "image_68")
# Web の検査（archive-adapters の MAX_AVATAR_BYTES）と同じ上限。
MAX_IMAGE_BYTES = 256 * 1024
MAX_API_BYTES = 128 * 1024
TIMEOUT_SECONDS = 30


class Stop(Exception):
    """ここで止める。メッセージは表示してよい内容だけにする。"""


class _NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, *args, **kwargs):
        return None


def fetch(url: str, headers: dict[str, str], limit: int) -> bytes:
    opener = urllib.request.build_opener(_NoRedirect)
    request = urllib.request.Request(url, headers={"User-Agent": "workspace-icon/1.0", **headers})
    try:
        with opener.open(request, timeout=TIMEOUT_SECONDS) as response:
            if response.status != 200:
                raise Stop(f"HTTP {response.status}")
            body = response.read(limit + 1)
    except urllib.error.HTTPError as error:
        raise Stop(f"HTTP {error.code}") from None
    except OSError as error:
        raise Stop(f"通信に失敗しました（{type(error).__name__}）") from None
    if len(body) > limit:
        raise Stop("応答が大きすぎます")
    return body


def slack(method: str, token: str, get=fetch) -> dict:
    try:
        body = json.loads(get(API + method, {"Authorization": "Bearer " + token}, MAX_API_BYTES))
    except ValueError:
        raise Stop(f"{method}: 応答を読めません") from None
    if not isinstance(body, dict) or body.get("ok") is not True:
        # Slack のエラーの区分だけを出す。想定外の形の値は出さない。
        code = body.get("error") if isinstance(body, dict) else None
        known = code if code in ("missing_scope", "invalid_auth", "token_revoked", "account_inactive", "ratelimited") else "other"
        raise Stop(f"{method}: 失敗しました（{known}）")
    return body


def content_type(data: bytes) -> str:
    if data.startswith(b"\x89PNG\r\n\x1a\n"):
        return "image/png"
    if data.startswith(b"\xff\xd8") and data.endswith(b"\xff\xd9"):
        return "image/jpeg"
    if data.startswith((b"GIF87a", b"GIF89a")):
        return "image/gif"
    if data.startswith(b"RIFF") and data[8:12] == b"WEBP":
        return "image/webp"
    raise Stop("画像が PNG・JPEG・GIF・WebP ではありません")


def image_url(value: object) -> str:
    if not isinstance(value, str) or len(value) > 2048 or not value.isascii() or any(c <= " " or c in "\\#" for c in value):
        raise Stop("画像の URL の形が想定と違います")
    parts = urllib.parse.urlsplit(value)
    # netloc を丸ごと比べて、利用者名・port の付いた URL を断る。
    if parts.scheme != "https" or parts.netloc not in IMAGE_HOSTS:
        raise Stop("画像の取得先が想定の Slack のホストではありません")
    return value


def read_settings(path: Path) -> tuple[str, str, str]:
    try:
        settings = json.loads(path.read_text(encoding="utf-8"))
        token_file, team = settings["slack_token_file"], settings["team_id"]
        workspace = str(uuid.UUID(settings["workspace_id"]))
        token = Path(token_file).read_text(encoding="ascii").removesuffix("\n")
    except (OSError, ValueError, KeyError, TypeError, AttributeError):
        raise Stop("設定か token のファイルを読めません") from None
    if workspace != settings["workspace_id"] or not isinstance(team, str):
        raise Stop("設定の workspace_id か team_id の形が違います")
    if not token or not all("!" <= c <= "~" for c in token):
        raise Stop("token の形が違います（中身は表示しません）")
    return token, team, workspace


def icon(token: str, team: str, get=fetch) -> tuple[str, bytes, str]:
    """(選んだ大きさの項目名, 画像, MIME) を返す。"""
    if slack("auth.test", token, get).get("team_id") != team:
        raise Stop("token のワークスペースが設定の team_id と違います")
    found = slack("team.info", token, get).get("team")
    if not isinstance(found, dict) or found.get("id") != team or not isinstance(found.get("icon"), dict):
        raise Stop("team.info の応答の形が想定と違います")
    images = found["icon"]
    if images.get("image_default"):
        raise Stop("ワークスペースのアイコンが設定されていません（Slack の既定の画像）")
    key = next((k for k in SIZE_KEYS if images.get(k)), None)
    if key is None:
        raise Stop("使える大きさのアイコンがありません")
    # 画像の GET には token を付けない。
    data = get(image_url(images[key]), {}, MAX_IMAGE_BYTES)
    return key, data, content_type(data)


def write_private(directory: Path, name: str, data: bytes) -> None:
    try:
        directory.mkdir(mode=0o700, exist_ok=True)
        info = os.lstat(directory)
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != os.getuid() or stat.S_IMODE(info.st_mode) != 0o700:
            raise Stop("置き場は、実行ユーザーの権限 700 のディレクトリにしてください")
        temporary = directory / f".{name}.{os.getpid()}.tmp"
        descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        try:
            with os.fdopen(descriptor, "wb") as handle:
                os.fchmod(handle.fileno(), 0o600)
                handle.write(data)
                handle.flush()
                os.fsync(handle.fileno())
            os.replace(temporary, directory / name)
        finally:
            temporary.unlink(missing_ok=True)
    except OSError as error:
        raise Stop(f"置き場に書けません（{type(error).__name__}）") from None


def main(argv: list[str] | None = None, get=fetch) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0], allow_abbrev=False)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    parser.add_argument("--check", action="store_true", help="取得と検査だけで、何も書かない")
    args = parser.parse_args(argv)
    try:
        token, team, workspace = read_settings(args.config)
        key, data, kind = icon(token, team, get)
        if not args.check:
            write_private(args.output_dir, workspace, data)
    except Stop as error:
        print(f"停止: {error}")
        return 1
    except Exception as error:  # 例外の本文には値が入りうるので、種類だけを出す
        print(f"停止: 想定外の失敗（{type(error).__name__}）")
        return 1
    print(f"OK {key} {kind} {len(data)} バイト" + ("（確認だけ。書いていない）" if args.check else " を置きました"))
    return 0


if __name__ == "__main__":
    sys.exit(main())
