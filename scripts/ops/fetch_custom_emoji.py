#!/usr/bin/env python3
"""用途: Slack のオリジナルの絵文字の画像を取り、Web が配る場所に足す（07PC で毎日実行）。

  python3 -I fetch_custom_emoji.py --config <avatars の設定> --output-dir <Web の設定の隣の custom-emoji> [--check]
  python3 -I fetch_custom_emoji.py --config ... --output-dir ... --hide <名前>    # 画面から外す
  python3 -I fetch_custom_emoji.py --config ... --output-dir ... --unhide <名前>  # 戻す

`--config` は slacklogger-avatars の設定（slack_token_file、team_id、workspace_id）を読む。
呼ぶのは auth.test、emoji.list（bot の scope emoji:read）と、まだ取っていない画像の GET。DB には接続しない。
一度保存した絵文字は、Slack で消されても残す。画像のファイルも消さない。
--check は取得と検査だけで、何も書かない。--hide と --unhide は Slack を呼ばず、次の読み込みから効く。
同じ画像の別名も一緒に外れる。Web の再起動は要らない。出すのは件数だけで、名前・URL・ID・token は出さない。
同じディレクトリに fetch_workspace_icon.py を置く。
"""
from __future__ import annotations

import argparse
import contextlib
import fcntl
import hashlib
import json
import os
import re
import sys
import time
import urllib.parse
from pathlib import Path

# -I では台本のディレクトリが検索の対象に入らない。
sys.path.insert(0, str(Path(__file__).resolve().parent))

import fetch_workspace_icon as icon  # noqa: E402
from fetch_workspace_icon import Stop  # noqa: E402

IMAGE_HOSTS = frozenset({"emoji.slack-edge.com", "a.slack-edge.com"})
# Web の検査（archive-adapters の MAX_AVATAR_BYTES、custom_emoji.rs の上限）と同じか、それより小さくする。
MAX_IMAGE_BYTES = 256 * 1024
MAX_LIST_BYTES = 8 * 1024 * 1024
MAX_INDEX_BYTES = 1024 * 1024
MAX_ENTRIES = 5000
# 通信の失敗がこの回数続いたら、残りは取らない。
MAX_CONSECUTIVE_FAILURES = 10
PAUSE_SECONDS = 0.05
TOO_LARGE = "応答が大きすぎます"
IMAGE_ID = re.compile(r"[0-9a-f]{64}")


def valid_name(name: object) -> bool:
    # 日本語の名前がある。画面が `:名前:` を探せない文字を含むものは扱わない。
    return (isinstance(name, str) and 0 < len(name) <= 100 and name.isprintable()
            and not any(c.isspace() or c in ":<>" for c in name))


def complete(data: bytes) -> bool:
    """Web の検査が見る終わりの形。途中で切れた画像や、後ろに余分のある画像は保存しない。"""
    try:
        kind = icon.content_type(data)
    except Stop:
        return False
    if kind == "image/png":
        return data.endswith(b"\x00\x00\x00\x00IEND\xaeB`\x82")
    if kind == "image/gif":
        return len(data) >= 14 and data.endswith(b";")
    if kind == "image/webp":
        return int.from_bytes(data[4:8], "little") + 8 == len(data)
    return True  # JPEG の終わりは content_type が見ている。


def image_url(value: str) -> str | None:
    if len(value) > 2048 or not value.isascii() or any(c <= " " or c in "\\#" for c in value):
        return None
    parts = urllib.parse.urlsplit(value)
    # netloc を丸ごと比べて、利用者名・port の付いた URL を断る。
    return value if parts.scheme == "https" and parts.netloc in IMAGE_HOSTS else None


def emoji_list(token: str, team: str, get) -> dict[str, str]:
    if icon.slack("auth.test", token, get).get("team_id") != team:
        raise Stop("token のワークスペースが設定の team_id と違います")
    body = icon.slack("emoji.list", token, lambda url, headers, _: get(url, headers, MAX_LIST_BYTES))
    found = body.get("emoji")
    if not isinstance(found, dict) or not all(isinstance(v, str) for v in found.values()):
        raise Stop("emoji.list の応答の形が想定と違います")
    return found


def read_state(directory: Path, name: str, keys: tuple[str, ...]) -> list[dict[str, str]]:
    """保存した JSON。無ければ空。読めないときは、消えた絵文字を失わないように止める。"""
    try:
        text = (directory / name).read_text(encoding="utf-8")
    except FileNotFoundError:
        return [{} for _ in keys]
    except (OSError, ValueError):
        raise Stop(f"{name} を読めません。何も置き換えません") from None
    try:
        body = json.loads(text)
        tables = [body[key] for key in keys]
        if body["version"] != 1 or not all(isinstance(t, dict) and all(isinstance(v, str) for v in t.values()) for t in tables):
            raise ValueError
    except (ValueError, KeyError, TypeError):
        raise Stop(f"{name} の形が違います。何も置き換えません") from None
    return tables


def encode(**tables: dict[str, str]) -> bytes:
    return json.dumps({"version": 1, **tables}, ensure_ascii=False, sort_keys=True, separators=(",", ":")).encode()


def update(current: dict[str, str], directory: Path, *, write: bool, get, pause) -> tuple[bytes, bytes, dict[str, int]]:
    """今の一覧を保存した一覧に足す。(index.json, fetched.json, 件数) を返す。画像は取るたびに書く。"""
    images, aliases = read_state(directory, "index.json", ("images", "aliases"))
    (fetched,) = read_state(directory, "fetched.json", ("urls",))
    counts = dict.fromkeys(("images", "aliases", "new", "reused", "failed", "rejected", "ignored"), 0)
    consecutive = 0
    listed = {name: value for name, value in current.items() if valid_name(name)}
    counts["ignored"] = len(current) - len(listed)

    for name, value in listed.items():
        if value.startswith("alias:"):
            continue
        counts["images"] += 1
        url = image_url(value)
        if url is None:
            counts["rejected"] += 1
            continue
        key = hashlib.sha256(url.encode()).hexdigest()
        known = fetched.get(key, "")
        if IMAGE_ID.fullmatch(known) and (directory / known).is_file():
            images[name] = known
            aliases.pop(name, None)
            counts["reused"] += 1
            continue
        if consecutive >= MAX_CONSECUTIVE_FAILURES:
            counts["failed"] += 1
            continue
        pause()
        try:
            data = get(url, {}, MAX_IMAGE_BYTES)  # 画像の GET には token を付けない。
        except Stop as error:
            if str(error) == TOO_LARGE:
                counts["rejected"] += 1
                consecutive = 0
            else:
                counts["failed"] += 1
                consecutive += 1
            continue
        consecutive = 0
        if not complete(data):
            counts["rejected"] += 1
            continue
        identity = hashlib.sha256(data).hexdigest()
        if write:
            icon.write_private(directory, identity, data)
        images[name] = fetched[key] = identity
        aliases.pop(name, None)
        counts["new"] += 1

    for name, value in listed.items():
        if not value.startswith("alias:"):
            continue
        counts["aliases"] += 1
        target, seen = value.removeprefix("alias:"), {name}
        while target in listed and listed[target].startswith("alias:") and target not in seen:
            seen.add(target)
            target = listed[target].removeprefix("alias:")
        if target in images:
            images[name] = images[target]
            aliases.pop(name, None)
        elif target not in listed and valid_name(target):
            # 標準の絵文字の名前。画面の表に無ければ、画面は名前を出す。
            aliases[name] = target
            images.pop(name, None)

    if len(images) + len(aliases) > MAX_ENTRIES:
        raise Stop("一覧の件数が上限を超えます")
    index = encode(images=images, aliases=aliases)
    if len(index) > MAX_INDEX_BYTES:
        raise Stop("一覧が大きすぎます")
    counts["kept"] = len((images.keys() | aliases.keys()) - listed.keys())
    counts["stored"] = len(images) + len(aliases)
    return index, encode(urls=fetched), counts


@contextlib.contextmanager
def locked(directory: Path):
    """毎日の実行と手の操作が、同じ一覧を同時に書き換えないようにする。"""
    try:
        descriptor = os.open(directory, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    except OSError as error:
        raise Stop(f"置き場を開けません（{type(error).__name__}）") from None
    try:
        try:
            fcntl.flock(descriptor, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise Stop("別の実行が動いています") from None
        yield
    finally:
        os.close(descriptor)


def private_directory(path: Path) -> None:
    try:
        path.mkdir(mode=0o700, exist_ok=True)
        info = path.lstat()
    except OSError as error:
        raise Stop(f"置き場を作れません（{type(error).__name__}）") from None
    if path.is_symlink() or not path.is_dir() or info.st_uid != os.getuid() or info.st_mode & 0o7777 != 0o700:
        raise Stop("置き場は、実行ユーザーの権限 700 のディレクトリにしてください")


def change_hidden(directory: Path, name: str, hide: bool) -> int:
    path = directory / "hidden.txt"
    try:
        names = [line.strip() for line in path.read_text(encoding="utf-8").splitlines() if line.strip()]
    except FileNotFoundError:
        names = []
    except (OSError, ValueError):
        raise Stop("hidden.txt を読めません") from None
    if hide:
        images, aliases = read_state(directory, "index.json", ("images", "aliases"))
        if name not in images and name not in aliases:
            raise Stop("その名前は、保存した一覧にありません")
        names = sorted({*names, name})
    else:
        if name not in names:
            raise Stop("その名前は、外していません")
        names = [n for n in names if n != name]
    if names:
        icon.write_private(directory, "hidden.txt", "".join(n + "\n" for n in names).encode())
    else:
        path.unlink(missing_ok=True)
    return len(names)


def main(argv: list[str] | None = None, get=icon.fetch, pause=lambda: time.sleep(PAUSE_SECONDS)) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0], allow_abbrev=False)
    parser.add_argument("--config", type=Path, required=True)
    parser.add_argument("--output-dir", type=Path, required=True)
    action = parser.add_mutually_exclusive_group()
    action.add_argument("--check", action="store_true", help="取得と検査だけで、何も書かない")
    action.add_argument("--hide", metavar="名前", help="この名前の絵文字を画面に出さない")
    action.add_argument("--unhide", metavar="名前", help="外した名前を戻す")
    args = parser.parse_args(argv)
    try:
        token, team, workspace = icon.read_settings(args.config)
        directory = args.output_dir / workspace
        if args.hide is not None or args.unhide is not None:
            private_directory(directory)
            with locked(directory):
                hidden = change_hidden(directory, (args.hide or args.unhide or "").strip(":"), args.hide is not None)
            print(f"OK 外している名前は {hidden} 件")
            return 0
        current = emoji_list(token, team, get)
        if not args.check:
            private_directory(args.output_dir)
            private_directory(directory)
        with contextlib.nullcontext() if args.check else locked(directory):
            index, fetched, counts = update(current, directory, write=not args.check, get=get, pause=pause)
            if not args.check:
                # 画像を書いた後に一覧を置き換える。
                icon.write_private(directory, "index.json", index)
                icon.write_private(directory, "fetched.json", fetched)
    except Stop as error:
        print(f"停止: {error}")
        return 1
    except Exception as error:  # 例外の本文には値が入りうるので、種類だけを出す
        print(f"停止: 想定外の失敗（{type(error).__name__}）")
        return 1
    print(("確認だけ（書いていない） " if args.check else "")
          + "今の一覧 画像={images} 別名={aliases} 対象外の名前={ignored}、新しく取得={new} 保存済み={reused} "
            "取得の失敗={failed} 受け付けない画像={rejected}、保存した一覧={stored}（Slack に無いが残している={kept}）".format(**counts))
    # 通信の失敗は次の実行でやり直せる。unit の失敗として残す。
    return 1 if counts["failed"] else 0


if __name__ == "__main__":
    sys.exit(main())
