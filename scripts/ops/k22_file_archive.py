#!/usr/bin/env python3
"""対象の機械のファイルを、暗号化した書庫にして NixOS に写し、照合する。NixOS で実行する。標準ライブラリだけを使う。

範囲（--profile）:
  pc07-config  07PC（本番）の unit・drop-in・root の補助・設定と台本。秘密と判定したものは入れない。
  pc06-data    06PC の、データにあたるファイルを含む作業ディレクトリ。

サブコマンド:
  list      ファイルを開かず、区分ごとの件数と大きさだけを出す。
  snapshot  書庫を作り、復号して中身の SHA-256 を一覧と照合する。
            pc07-config の作り直しは --replace で、成功した後に前の書庫を消す。
  verify    作った書庫を復号して照合し直す。
  keys      pc07-config の書庫に入ったファイルのうち、秘密らしいキーなどがあるものの番号・種類・区分を出す。
            --names の番号は、行数とキーの名前も出す。値とパスは出さない。
            --drop の番号は、そのファイルを除外の一覧に足す。番号を確かめた書庫の指紋を --expect で指定する。
  check     対象の機械の今のファイルを書庫と突き合わせる。削除の直前に実行する。

本番の DB には接続しない。

対象の機械は読み取りだけで、ファイルを作らない。平文は NixOS のディスクに書かない。
秘密のファイルは書庫に入れない（名前と内容で判定し、除いたパスは手元の 0600 のファイルに書く）。
判定は形だけを見る。判定を通った秘密が書庫に残ることがある。
標準出力には件数・大きさ・区分・拡張子・書庫のファイル名と、ID を伏せた上位のディレクトリ名だけを出す。
除いたパスの一覧は会話や画面に出さず、この要約で確かめる。
終了コード: 0 成功 / 1 失敗 / 2 前提が足りない / 3 照合で不一致。
手順は docs/ops/file-archive.md。
"""
from __future__ import annotations

import argparse
import collections
import datetime as dt
import fnmatch
import hashlib
import json
import os
import re
import runpy
import shutil
import subprocess
import sys
import tarfile
import tempfile
import zlib
from pathlib import Path

import k22_key_names

EXIT_OK, EXIT_FAILED, EXIT_USAGE, EXIT_MISMATCH = 0, 1, 2, 3

KEY_DIR = "~/.local/share/slacklogger-backup-key"
RECIPIENT_FILE = KEY_DIR + "/recipient.pub"
IDENTITY_FILE = KEY_DIR + "/slacklogger-backup.agekey"
REMOTE_PROGRAM = "k22_file_archive_remote.py"
MANIFEST_NAME = "__k22_manifest__.json"
HOSTS = {"pc07-config": "slacklogger-wsl", "pc06-data": "slacklogger06-wsl"}
TIMEOUT_S = 3600
# この区分のファイルが 1 つでもあれば、書庫を残さない。
BLOCKING = ("unreadable", "changed_while_reading")
UUID_RE = re.compile(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
# `_` が隣にあっても伏せる。
SLACK_ID_RE = re.compile(r"(?<![A-Z0-9])[CUTWGD](?=[A-Z0-9]*[0-9])[A-Z0-9]{8,}(?![A-Z0-9])")
EXT_RE = re.compile(r"^\.[A-Za-z0-9]{1,8}$")
NOT_DATA_ROWS = 25
# `--replace` で消せる書庫の名前と、書庫と一緒に消すファイル。
PC07_ARCHIVE_NAME = re.compile(r"^pc07-config-\d{8}T\d{6}Z(?:-\d+)?\.tar\.gz\.age$")
SIDE_SUFFIXES = (".sha256", ".summary.json", ".excluded.txt", ".files.tsv", ".files.tsv.tmp")


class Failure(Exception):
    def __init__(self, phase: str, detail: str = "", code: int = EXIT_FAILED):
        super().__init__(phase)
        self.phase, self.detail, self.code = phase, detail, code


def say(message: str) -> None:
    print(message, flush=True)


def expand(path: str) -> Path:
    return Path(os.path.expanduser(path))


def which(name: str) -> str:
    found = shutil.which(name)
    if not found:
        raise Failure(name + "_missing", code=EXIT_USAGE)
    return found


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def write_0600(path: Path, text: str) -> None:
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(text)
        fh.flush()
        os.fsync(fh.fileno())


# ---------------------------------------------------------------- 表示（パスは出さない）

def mask(text: str) -> str:
    text = SLACK_ID_RE.sub("<id>", UUID_RE.sub("<uuid>", text))
    return "".join(c if c.isprintable() and not c.isspace() else "?" for c in text)


def top_of(path: str) -> str:
    """パスの上位のディレクトリ。ファイル名とその下の名前（チャンネル名など）は出さない。"""
    parts = path.strip("/").split("/")
    if parts[:2] == ["home", "slackdev"]:
        rest = parts[2:]
        if not rest:
            return "~"
        if rest[0] in (".config", ".local") and len(rest) > 2:
            return "~/" + mask("/".join(rest[:3] if rest[0] == ".local" else rest[:2]))
        return "~/" + mask(rest[0]) if len(rest) > 1 else "~/(file)"
    if parts[:2] == ["srv", "slacklogger"]:
        return "/" + mask("/".join(parts[:min(4, len(parts) - 1)]))
    return "/" + mask("/".join(parts[:min(3, len(parts) - 1)]))


def ext_of(path: str) -> str:
    ext = os.path.splitext(path.rsplit("/", 1)[-1])[1]
    if not ext:
        return "(none)"
    return ext.lower() if EXT_RE.match(ext) and not SLACK_ID_RE.search(ext) else "(other)"


def kind_of(path: str) -> str:
    name = path.rsplit("/", 1)[-1].lower()
    if any(part.endswith(".d") for part in path.split("/")[:-1]):
        return "dropin"
    for kind, suffixes in (("service", (".service", ".timer", ".socket")), ("conf", (".conf",)),
                           ("script", (".py", ".sh", ".ps1")), ("json", (".json",))):
        if name.endswith(suffixes):
            return kind
    return "other"


def summary_lines(manifest: dict) -> list:
    """一覧の要約。区分・上位のディレクトリ・拡張子と件数だけを出す。"""
    lines = []
    excluded: collections.Counter = collections.Counter()
    data_place: set = set()
    not_data: dict = {}
    links: collections.Counter = collections.Counter()
    kinds: dict = {}
    elsewhere = [0, 0]
    for item in manifest["items"]:
        status, path = item["s"], item["p"]
        if status.startswith("excluded_") or status in BLOCKING:
            key = (status, top_of(path), ext_of(path))
            excluded[key] += 1
            if item.get("d"):
                data_place.add(key)
        elif status == "skipped_not_data":
            row = not_data.setdefault(ext_of(path), [0, 0])
            row[0] += 1
            row[1] += item.get("n", 0)
        elif status == "verified_elsewhere":
            elsewhere[0] += 1
            elsewhere[1] += item.get("n", 0)
        if "outside" in item:
            links[(top_of(path), top_of(item["outside"].rstrip("/") + "/x"))] += 1
        if manifest.get("profile") == "pc07-config":
            row = kinds.setdefault(kind_of(path), [0, 0])
            row[0 if status == "include" else 1] += 1
    for (status, top, ext), count in sorted(excluded.items()):
        mark = " data_place=1" if (status, top, ext) in data_place else ""
        lines.append("excluded status=%s top=%s ext=%s files=%d%s" % (status, top, ext, count, mark))
    ranked = sorted(not_data.items(), key=lambda kv: (-kv[1][0], kv[0]))
    for ext, (count, size) in ranked[:NOT_DATA_ROWS]:
        lines.append("not_data ext=%s files=%d bytes=%d" % (ext, count, size))
    if ranked[NOT_DATA_ROWS:]:
        lines.append("not_data ext=(rest:%d) files=%d bytes=%d"
                     % (len(ranked[NOT_DATA_ROWS:]), sum(v[0] for _, v in ranked[NOT_DATA_ROWS:]),
                        sum(v[1] for _, v in ranked[NOT_DATA_ROWS:])))
    grouped: dict = {}
    data_skipped: set = set()
    for entry in manifest.get("skipped", ()):
        if entry.get("d"):
            data_skipped.add((entry["why"], top_of(entry["p"] + "/x")))
        row = grouped.setdefault((entry["why"], top_of(entry["p"] + "/x")), [0, 0, 0, 0, 0])
        for index, value in enumerate((1, entry["files"], entry["bytes"], entry["data_like"], entry["unreadable"])):
            row[index] += value
    for (why, top), row in sorted(grouped.items()):
        mark = " data_place=1" if (why, top) in data_skipped else ""
        lines.append("skipped why=%s top=%s dirs=%d files=%d bytes=%d data_like=%d unreadable=%d%s"
                     % ((why, top) + tuple(row) + (mark,)))
    for (source, target), count in sorted(links.items()):
        lines.append("link_outside_scope from=%s to=%s links=%d" % (source, target, count))
    for kind, (included, other) in sorted(kinds.items()):
        lines.append("kind=%s included=%d not_included=%d" % (kind, included, other))
    if elsewhere[0]:
        lines.append("verified_elsewhere files=%d bytes=%d" % tuple(elsewhere))
    return lines


def detail_lines(manifest: dict) -> list:
    """手元の 0600 のファイルに書く、パスを含む一覧。データの置き場のものは、最後の列が data_place。"""
    rows = ["%s\t%s%s" % (i["s"], i["p"], "\tdata_place" if i.get("d") else "") for i in manifest["items"]
            if i["s"].startswith("excluded_") or i["s"] in BLOCKING]
    rows += ["skipped_%s\t%s\tfiles=%d bytes=%d data_like=%d unreadable=%d%s"
             % (e["why"], e["p"], e["files"], e["bytes"], e["data_like"], e["unreadable"],
                "\tdata_place" if e.get("d") else "")
             for e in manifest.get("skipped", ())]
    rows += ["link_outside_scope\t%s\t-> %s" % (i["p"], i["outside"]) for i in manifest["items"] if "outside" in i]
    return [row.replace("\r", "?").replace("\n", "?") for row in rows]


# ---------------------------------------------------------------- NixOS にある写し

def copied_hashes(copied_dirs) -> set:
    """NixOS にすでに写しがある内容の SHA-256。書庫に入れない。空のファイルは数えない。"""
    hashes: set = set()
    for name in copied_dirs or ():
        root = Path(name)
        if not root.is_dir():
            raise Failure("copied_dir_missing", code=EXIT_USAGE)
        for path in sorted(root.rglob("*")):
            if path.is_file() and not path.is_symlink() and path.stat().st_size > 0:
                hashes.add(sha256_file(path))
    return hashes


def excluded_data(manifest: dict, accepted=()) -> int:
    """データの置き場で除いて、受け入れていないものの数。0 でないと、データが書庫に無いまま消えることがある。

    拡張子では分けない。圧縮・表計算・ダンプの形も、秘密の名前で除かれる。
    """
    accepted = set(accepted or ())
    return sum(1 for i in manifest["items"]
               if i.get("d") and i["s"].startswith("excluded_") and i["p"] not in accepted)


def skipped_data(manifest: dict) -> int:
    """データの置き場で、中を読まなかったディレクトリの数。"""
    return sum(1 for entry in manifest.get("skipped", ()) if entry.get("d"))


def missing_copies(manifest: dict, expected) -> int:
    """NixOS に写しがあるはずのファイルのうち、写しと一致しなかった数。"""
    status = {i["p"]: i["s"] for i in manifest["items"]}
    return sum(1 for path in expected or () if status.get(path) != "verified_elsewhere")


# ---------------------------------------------------------------- 遠隔の呼び出し

def remote_source(profile: str, mode: str, skip: set, program: Path, exclude=()) -> bytes:
    config = {"profile": profile, "mode": mode, "skip_sha256": sorted(skip), "exclude": sorted(exclude)}
    source = program.read_text(encoding="utf-8")
    # `from __future__` は使っていないので、先頭に設定の行を足せる。
    return ("CONFIG = %r\n" % config).encode() + source.encode()


def ssh_command(args) -> list:
    host = args.ssh_host or HOSTS[args.profile]
    return [which("ssh"), "-o", "BatchMode=yes", "-o", "ConnectTimeout=20", "-o", "ServerAliveInterval=15",
            "-o", "ServerAliveCountMax=8", host, "python3 -I -"]


def program_path(args) -> Path:
    path = Path(args.remote_program) if args.remote_program else Path(__file__).with_name(REMOTE_PROGRAM)
    if not path.is_file():
        raise Failure("remote_program_missing", code=EXIT_USAGE)
    return path


def parse_stderr(text: str) -> dict:
    result = {"counts": {}, "notes": {}, "done": None, "error": None}
    for line in text.splitlines():
        parts = line.split("|")
        try:
            if parts[0] == "CNT" and len(parts) == 4:
                result["counts"][parts[1]] = (int(parts[2]), int(parts[3]))
            elif parts[0] == "NOTE" and len(parts) == 3:
                result["notes"][parts[1]] = int(parts[2])
            elif parts[0] == "DONE" and len(parts) == 2:
                result["done"] = int(parts[1])
            elif parts[0] == "ERR" and len(parts) == 2:
                result["error"] = parts[1] if re.match(r"^[a-z_]{1,40}$", parts[1]) else "unknown"
        except ValueError:
            # 行の中身は出さない。
            raise Failure("remote_bad_output")
    return result


def parse_manifest(payload: bytes, done: int) -> dict:
    try:
        manifest = json.loads(payload)
        count = len(manifest["items"])
    except (ValueError, KeyError, TypeError):
        raise Failure("remote_bad_output")
    if count < done:
        raise Failure("remote_bad_output")
    return manifest


def print_counts(info: dict) -> None:
    for status, (count, size) in sorted(info["counts"].items()):
        say("count status=%s files=%d bytes=%d" % (status, count, size))
    for key, count in sorted(info["notes"].items()):
        say("note kind=%s n=%d" % (key, count))


def check_remote(info: dict, returncode: int) -> None:
    if info["error"]:
        raise Failure("remote_" + info["error"], code=EXIT_USAGE)
    if returncode != 0 or info["done"] is None:
        raise Failure("remote_failed", "rc=%d" % returncode)


def run_remote(args, mode: str, skip: set, exclude=()) -> tuple:
    source = remote_source(args.profile, mode, skip, program_path(args), exclude)
    done = subprocess.run(ssh_command(args), input=source, capture_output=True, timeout=args.timeout_s)
    info = parse_stderr(done.stderr.decode("utf-8", "replace"))
    check_remote(info, done.returncode)
    return done.stdout, info


def cmd_list(args) -> int:
    payload, info = run_remote(args, "list", set())
    manifest = parse_manifest(payload, info["done"])
    print_counts(info)
    for line in summary_lines(manifest):
        say(line)
    say("list result=ok profile=%s files=%d" % (args.profile, info["done"]))
    return EXIT_OK


# ---------------------------------------------------------------- 書庫の照合

def read_archive(archive: Path, identity: Path, contents=None) -> tuple:
    """復号しながら読む。(一覧, {書庫内の名前: ('f', sha256) か ('l', 参照先)})。平文はディスクに書かない。

    contents に辞書を渡すと、ファイルの中身もメモリーに残す。
    """
    if not identity.is_file():
        raise Failure("identity_missing", code=EXIT_USAGE)
    process = subprocess.Popen([which("age"), "-d", "-i", str(identity), str(archive)],
                               stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    members: dict = {}
    manifest = None
    try:
        with tarfile.open(fileobj=process.stdout, mode="r|gz") as tar:
            for member in tar:
                if member.issym():
                    value = ("l", member.linkname)
                elif member.isreg():
                    handle = tar.extractfile(member)
                    if member.name == MANIFEST_NAME:
                        manifest = json.loads(handle.read())
                        continue
                    digest = hashlib.sha256()
                    chunks = []
                    for chunk in iter(lambda: handle.read(1 << 20), b""):
                        digest.update(chunk)
                        if contents is not None:
                            chunks.append(chunk)
                    if contents is not None:
                        contents[member.name] = b"".join(chunks)
                    value = ("f", digest.hexdigest())
                else:
                    raise Failure("archive_unexpected_member", code=EXIT_MISMATCH)
                if member.name in members:
                    raise Failure("archive_duplicate_member", code=EXIT_MISMATCH)
                members[member.name] = value
        # tar の末尾の後まで読み切って、age が最後の認証まで確かめるようにする。
        while process.stdout.read(1 << 20):
            pass
        if process.wait(timeout=600) != 0:
            raise Failure("decrypt_failed", code=EXIT_MISMATCH)
    except (tarfile.TarError, OSError, EOFError, ValueError, zlib.error):
        raise Failure("archive_unreadable", code=EXIT_MISMATCH)
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        process.stdout.close()
    if manifest is None:
        raise Failure("manifest_missing", code=EXIT_MISMATCH)
    return manifest, members


def verify_members(manifest: dict, members: dict) -> int:
    expected = {}
    for item in manifest["items"]:
        if item["s"] == "include":
            expected[item["p"].lstrip("/")] = ("l", item["l"]) if item["t"] == "l" else ("f", item["h"])
    missing = sum(1 for name in expected if name not in members)
    extra = sum(1 for name in members if name not in expected)
    differ = sum(1 for name, value in expected.items() if name in members and members[name] != value)
    if missing or extra or differ:
        raise Failure("archive_mismatch", "missing=%d extra=%d differ=%d" % (missing, extra, differ), EXIT_MISMATCH)
    return len(expected)


def cmd_verify(args) -> int:
    archive = Path(args.archive)
    manifest, members = read_archive(archive, expand(args.identity))
    verified = verify_members(manifest, members)
    say("verify result=pass profile=%s members=%d" % (manifest.get("profile"), verified))
    return EXIT_OK


# ---------------------------------------------------------------- 入ったファイルのキーの名前

def read_exclude_list(path: Path) -> list:
    """1 行 1 パス。`#` で始まる行は読まない。無いファイルを空とみなすと、外したものがまた入る。"""
    try:
        text = path.read_bytes().decode("utf-8", "surrogateescape")
    except OSError:
        raise Failure("exclude_list_unreadable", code=EXIT_USAGE)
    rows = [line for line in text.split("\n") if line and not line.startswith("#")]
    if not all(row.startswith("/") for row in rows):
        raise Failure("exclude_list_bad_line", code=EXIT_USAGE)
    return rows


def replace_0600(path: Path, text: str) -> None:
    temporary = path.with_name(path.name + ".tmp")
    temporary.unlink(missing_ok=True)
    fd = os.open(str(temporary), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8", errors="surrogateescape") as fh:
        fh.write(text)
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(str(temporary), str(path))


def place_of(path: str, roots: list) -> str:
    """範囲の定義にある起点。起点より下の名前は出さない。"""
    parts = path.split("/")
    best = ""
    for root in roots:
        base = root["base"].split("/")
        if len(base) < len(parts) and all(fnmatch.fnmatchcase(p, b) for p, b in zip(parts, base)) \
                and len(root["base"]) > len(best):
            best = root["base"]
    if best == "/home/slackdev" or best.startswith("/home/slackdev/"):
        return "~" + best[len("/home/slackdev"):]
    return best or "?"


def is_identifier(word: str) -> bool:
    return bool(SLACK_ID_RE.search(word) or UUID_RE.search(word))


def drop_files(args, files: list, fingerprint: str) -> int:
    """番号のファイルのパスを、除外の一覧に足す。パスは表示しない。"""
    if not args.exclude_list:
        raise Failure("exclude_list_required", code=EXIT_USAGE)
    numbers = sorted(set(args.drop))
    if not all(1 <= number <= len(files) for number in numbers):
        raise Failure("no_such_number", code=EXIT_USAGE)
    if any("\n" in files[number - 1] for number in numbers):
        raise Failure("path_with_newline", code=EXIT_USAGE)
    target = expand(args.exclude_list)
    listed = read_exclude_list(target) if target.exists() else []
    added = [files[number - 1] for number in numbers if files[number - 1] not in listed]
    replace_0600(target, "".join(row + "\n" for row in listed + added))
    say("keys result=dropped numbers=%s added=%d total=%d fingerprint=%s"
        % (",".join(map(str, numbers)), len(added), len(listed) + len(added), fingerprint))
    return EXIT_OK


def cmd_keys(args) -> int:
    archive = Path(args.archive)
    # データの書庫は本文が入り、大きい。名前と一覧の両方で確かめる。
    if not archive.name.startswith("pc07-config-"):
        raise Failure("keys_only_for_pc07_config", code=EXIT_USAGE)
    # 番号は書庫ごとに変わる。除くときは、番号を確かめた書庫の指紋を指定させる。
    if args.drop and not args.expect:
        raise Failure("expect_required", code=EXIT_USAGE)
    try:
        fingerprint = sha256_file(archive)[:16]
    except OSError:
        raise Failure("archive_unreadable", code=EXIT_MISMATCH)
    if args.expect and args.expect != fingerprint:
        raise Failure("fingerprint_mismatch", code=EXIT_MISMATCH)
    contents: dict = {}
    manifest, members = read_archive(archive, expand(args.identity), contents)
    verify_members(manifest, members)
    if manifest.get("profile") != "pc07-config":
        raise Failure("keys_only_for_pc07_config", code=EXIT_USAGE)
    included = [item for item in manifest["items"] if item["s"] == "include"]
    files = sorted(item["p"] for item in included if item["t"] == "f")
    if args.drop:
        return drop_files(args, files, fingerprint)
    named = set(args.names or ())
    if not all(1 <= number <= len(files) for number in named):
        raise Failure("no_such_number", code=EXIT_USAGE)
    try:
        vocabulary = k22_key_names.repository_vocabulary(
            args.vocabulary_repo or [Path(__file__).resolve().parents[2]])
    except k22_key_names.VocabularyError as error:
        raise Failure(str(error), code=EXIT_USAGE)
    roots = runpy.run_path(str(Path(__file__).with_name(REMOTE_PROGRAM)), run_name="loaded")["PC07_ROOTS"]

    def counts(words: dict) -> str:
        return ",".join("%s:%d" % pair for pair in words.items()) or "-"

    printed = 0
    for number, path in enumerate(files, 1):
        if named and number not in named:
            continue
        row = k22_key_names.describe(path.rsplit("/", 1)[-1], contents[path.lstrip("/")], vocabulary, is_identifier)
        if named:
            # キーの名前は、番号を指定したときだけ出す。
            extra = (" encoding=%s" % row["encoding"] if row["encoding"] else "") + (" nul=1" if row["nul"] else "")
            say("file=%d place=%s kind=%s lines=%d unkeyed=%d hidden=%d hidden_secretish=%s secretish=%s keys=%s%s"
                % (number, place_of(path, roots), kind_of(path), row["lines"], row["unkeyed"], row["hidden"],
                   counts(row["hidden_secretish"]), ",".join(row["secretish"]) or "-",
                   ",".join(row["keys"]) or "-", extra))
        else:
            flags = [label for label, wanted in (
                ("no_keys", row["lines"] and not row["keys"] and not row["hidden"]),
                ("utf16", row["encoding"]), ("nul", row["nul"])) if wanted]
            if not row["secret_words"] and not flags:
                continue
            say("file=%d kind=%s secret_words=%s unnamed=%s flags=%s"
                % (number, kind_of(path), counts(row["secret_words"]), counts(row["hidden_secretish"]),
                   ",".join(flags) or "-"))
        printed += 1
    # 番号とパスの対応は、手元の 0600 のファイルだけ。
    replace_0600(archive.with_name(archive.name + ".files.tsv"),
                 "".join("%d\t%s\n" % (number, path.replace("\n", "?")) for number, path in enumerate(files, 1)))
    say("keys result=ok files=%d links=%d %s=%d fingerprint=%s"
        % (len(files), len(included) - len(files), "shown" if named else "listed", printed, fingerprint))
    return EXIT_OK


def previous_archive(args, identity: Path) -> Path:
    """`--replace` で消す前の書庫。作り始める前に、この道具の pc07-config の書庫だと確かめる。"""
    if args.profile != "pc07-config":
        raise Failure("replace_only_for_pc07_config", code=EXIT_USAGE)
    path = expand(args.replace)
    if not PC07_ARCHIVE_NAME.match(path.name) or path.is_symlink() or not path.is_file():
        raise Failure("replace_not_an_archive", code=EXIT_USAGE)
    manifest, _ = read_archive(path, identity)
    if manifest.get("profile") != "pc07-config":
        raise Failure("replace_not_an_archive", code=EXIT_USAGE)
    return path


def remove_archive(archive: Path) -> tuple:
    """書庫と、書庫の名前の付いたファイルを消す。ほかは消さない。(消した数, 残った数) を返す。

    1 つ消せなくても、ほかは消す。
    """
    targets = [archive] + [archive.with_name(archive.name + suffix) for suffix in SIDE_SUFFIXES]
    removed = 0
    for target in targets:
        if target.is_symlink() or target.is_file():
            try:
                target.unlink()
            except OSError:
                continue
            removed += 1
    return removed, sum(1 for target in targets if os.path.lexists(str(target)))


def other_archives(out_root: Path, profile: str, current: Path) -> int:
    """出力先にある、同じ範囲のほかの書庫と書きかけの数。`--replace` が消すのは、指定した 1 つだけ。"""
    found = [path for suffix in ("", ".partial") for path in out_root.glob(
        "slacklogger-archive-%s-*/%s-*.tar.gz.age%s" % (profile, profile, suffix))]
    return sum(1 for path in found if path != current)


def cmd_snapshot(args) -> int:
    age = which("age")
    recipient = expand(args.recipient)
    identity = expand(args.identity)
    if not recipient.is_file():
        raise Failure("recipient_missing", code=EXIT_USAGE)
    if not identity.is_file():
        raise Failure("identity_missing", code=EXIT_USAGE)
    if args.exclude_list and args.profile != "pc07-config":
        raise Failure("exclude_list_only_for_pc07_config", code=EXIT_USAGE)
    exclude = set(read_exclude_list(expand(args.exclude_list))) if args.exclude_list else set()
    previous = previous_archive(args, identity) if args.replace else None
    skip = copied_hashes(args.skip_copies_under)
    source = remote_source(args.profile, "pack", skip, program_path(args), exclude)

    now = dt.datetime.now(dt.timezone.utc)
    stamp = now.strftime("%Y%m%dT%H%M%SZ")
    out_root = expand(args.out_root)
    out_dir = out_root / ("slacklogger-archive-%s-%s" % (args.profile, now.astimezone().strftime("%Y%m%d")))
    out_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(out_dir, 0o700)
    name = "%s-%s.tar.gz.age" % (args.profile, stamp)
    serial = 1
    while any((out_dir / (name + suffix)).exists() for suffix in ("", ".partial", ".excluded.txt")):
        serial += 1  # 同じ秒の再実行。失敗した回の除外の一覧は残す。
        name = "%s-%s-%d.tar.gz.age" % (args.profile, stamp, serial)
    final, partial = out_dir / name, out_dir / (name + ".partial")

    old_umask = os.umask(0o077)
    try:
        with tempfile.TemporaryFile() as errors, tempfile.TemporaryFile() as program:
            program.write(source)
            program.seek(0)
            ssh = subprocess.Popen(ssh_command(args), stdin=program, stdout=subprocess.PIPE, stderr=errors)
            encrypt = subprocess.Popen([age, "-R", str(recipient), "-o", str(partial)], stdin=ssh.stdout,
                                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            ssh.stdout.close()
            try:
                rc_age = encrypt.wait(timeout=args.timeout_s)
                rc_ssh = ssh.wait(timeout=60)
            except subprocess.TimeoutExpired:
                for process in (ssh, encrypt):
                    process.kill()
                    process.wait()
                raise Failure("timeout")
            errors.seek(0)
            info = parse_stderr(errors.read().decode("utf-8", "replace"))
        check_remote(info, rc_ssh)
        if rc_age != 0:
            raise Failure("encrypt_failed", "age_rc=%d" % rc_age)
        print_counts(info)
        manifest, members = read_archive(partial, identity)
        verified = verify_members(manifest, members)
        # 読めないディレクトリは、数えた後に足すので DONE より多くなることがある。
        if len(manifest["items"]) < info["done"]:
            raise Failure("manifest_count", code=EXIT_MISMATCH)
        lines = summary_lines(manifest)
        for line in lines:
            say(line)
        if args.exclude_list:
            reviewed = {i["p"] for i in manifest["items"] if i["s"] == "excluded_by_review"}
            # unused は、一覧にあって今の機械に無いパス。
            say("exclude_list listed=%d excluded=%d unused=%d"
                % (len(exclude), len(reviewed), len(exclude - reviewed)))
        accepted = set(args.accept_unreadable or ())
        blocked = sum(1 for i in manifest["items"] if i["s"] in BLOCKING
                      and not (i["s"] == "unreadable" and i["p"] in accepted))
        details = detail_lines(manifest)
        if details:
            write_0600(out_dir / (name + ".excluded.txt"), "".join(row + "\n" for row in details))
        if blocked:
            raise Failure("incomplete", "unreadable_or_changed=%d" % blocked)
        hidden = skipped_data(manifest)
        if hidden:
            raise Failure("data_skipped", "dirs=%d" % hidden, EXIT_MISMATCH)
        dropped = excluded_data(manifest, args.accept_excluded)
        if dropped:
            raise Failure("data_excluded", "files=%d" % dropped, EXIT_MISMATCH)
        missing = missing_copies(manifest, args.expect_elsewhere)
        if missing:
            raise Failure("expected_copy_missing", "files=%d" % missing, EXIT_MISMATCH)
        os.chmod(partial, 0o600)
        digest = sha256_file(partial)
        os.replace(str(partial), str(final))
    except BaseException:
        partial.unlink(missing_ok=True)
        raise
    finally:
        os.umask(old_umask)
    write_0600(out_dir / (name + ".sha256"), "%s  %s\n" % (digest, name))
    summary = {"profile": args.profile, "file": name, "bytes": final.stat().st_size, "verified_members": verified,
               "counts": info["counts"], "notes": info["notes"], "copied_hashes": len(skip), "lines": lines}
    write_0600(out_dir / (name + ".summary.json"), json.dumps(summary, indent=2, sort_keys=True) + "\n")
    # 新しい書庫の照合と記録が済んでから、前の書庫を消す。
    removed, remaining = remove_archive(previous) if previous else (0, 0)
    if previous and not remaining:
        say("replaced files=%d" % removed)
    say("other_archives n=%d" % other_archives(out_root, args.profile, final))
    if remaining:
        # 新しい書庫はできている。前の書庫の残りは、手で確かめて消す。
        raise Failure("replace_failed", "removed=%d remaining=%d new_file=%s/%s"
                      % (removed, remaining, out_dir.name, name))
    say("snapshot result=pass file=%s/%s bytes=%d verified_members=%d"
        % (out_dir.name, name, final.stat().st_size, verified))
    return EXIT_OK


# ---------------------------------------------------------------- 削除の直前の突き合わせ

def is_remnant(item: dict, skipped: dict) -> bool:
    """削除が途中で止まって、読まなかったディレクトリの形が崩れた後の、残りのファイルか。"""
    parts = item["p"].split("/")
    for index in range(len(parts) - 1, 1, -1):
        entry = skipped.get("/".join(parts[:index]))
        if entry is None or "mn" not in item:
            continue
        link = item.get("t") == "l"
        value = "%s\0%d\0%d\0%s" % ("/".join(parts[index:]), 0 if link else item.get("n", 0), item["mn"],
                                       "l" if link else "f")
        return hashlib.sha256(value.encode("utf-8", "surrogateescape")).hexdigest()[:16] in entry["fps"]
    return False


def compare(current: dict, archived: dict, accepted=frozenset()) -> dict:
    """今の対象の機械の一覧と、書庫の一覧を比べる。"""
    before = {i["p"]: i for i in archived["items"]}
    before_skipped = {e["p"]: dict(e, fps=set(e["fps"])) for e in archived.get("skipped", ())}
    result = {"same": 0, "verified_elsewhere": 0, "not_data_or_excluded": 0, "new_or_changed": 0,
              "unreadable": 0, "accepted_unreadable": 0, "gone": 0, "skipped_same": 0, "skipped_shrunk": 0,
              "skipped_new_or_changed": 0, "skipped_gone": 0, "remnant": 0, "new_outside_link": 0}
    seen = set()
    for item in current["items"]:
        seen.add(item["p"])
        old = before.get(item["p"])
        status = item["s"]
        if "outside" in item and (old is None or old.get("outside") != item["outside"]):
            result["new_outside_link"] += 1
        if status == "unreadable" and item["p"] in accepted and old and old["s"] == status \
                and old.get("n") == item.get("n"):
            result["accepted_unreadable"] += 1
        elif status in BLOCKING:
            result["unreadable"] += 1
        elif old is None and is_remnant(item, before_skipped):
            result["remnant"] += 1
        elif status == "verified_elsewhere":
            result["verified_elsewhere"] += 1
        elif status == "include":
            key = "l" if item["t"] == "l" else "h"
            if old and old["s"] == "include" and old.get(key) == item.get(key):
                result["same"] += 1
            else:
                result["new_or_changed"] += 1
        elif old and old["s"] == status and old.get("n") == item.get("n") and not (
                # データの置き場で除いたものは中身を比べないので、更新時刻も同じであること。
                item.get("d") and status.startswith("excluded_") and old.get("mn") != item.get("mn")):
            result["not_data_or_excluded"] += 1
        else:
            result["new_or_changed"] += 1
    result["gone"] = sum(1 for path in before if path not in seen)
    seen_skipped = set()
    for entry in current.get("skipped", ()):
        seen_skipped.add(entry["p"])
        old = before_skipped.get(entry["p"])
        if old is None or set(entry["fps"]) - old["fps"] or entry["unreadable"] > old["unreadable"]:
            result["skipped_new_or_changed"] += 1
        elif entry["files"] < old["files"]:
            result["skipped_shrunk"] += 1
        else:
            result["skipped_same"] += 1
    result["skipped_gone"] = sum(1 for path in before_skipped if path not in seen_skipped)
    return result


def cmd_check(args) -> int:
    archive = Path(args.archive)
    manifest, members = read_archive(archive, expand(args.identity))
    verify_members(manifest, members)
    if manifest.get("profile") != args.profile:
        raise Failure("profile_mismatch", code=EXIT_USAGE)
    skip = copied_hashes(args.skip_copies_under)
    # 作ったときに外したものは、書庫の記録から引き継ぐ。
    payload, info = run_remote(args, "hash", skip,
                               [i["p"] for i in manifest["items"] if i["s"] == "excluded_by_review"])
    current = parse_manifest(payload, info["done"])
    result = compare(current, manifest, frozenset(args.accept_unreadable or ()))
    result["expected_copy_missing"] = missing_copies(current, args.expect_elsewhere)
    say("check " + " ".join("%s=%d" % (k, v) for k, v in result.items()))
    if any(result[key] for key in ("new_or_changed", "unreadable", "skipped_new_or_changed", "new_outside_link",
                                   "expected_copy_missing")):
        say("check result=mismatch")
        return EXIT_MISMATCH
    say("check result=pass")
    return EXIT_OK


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="対象の機械のファイルを暗号化して NixOS に写し、照合する")
    sub = parser.add_subparsers(dest="command", required=True)

    def remote_options(p):
        p.add_argument("--profile", required=True, choices=sorted(HOSTS))
        p.add_argument("--ssh-host", help="既定は範囲ごとの本番の別名")
        p.add_argument("--remote-program")
        p.add_argument("--timeout-s", type=int, default=TIMEOUT_S)

    def skip_options(p):
        p.add_argument("--accept-unreadable", action="append",
                       help="読めなくても失敗にしないファイルの絶対パス。書庫には入らない。中身が不要と確かめた物だけ")
        p.add_argument("--skip-copies-under", action="append", help="NixOS のこのディレクトリに同じ内容があるファイルは入れない")
        p.add_argument("--expect-elsewhere", action="append",
                       help="NixOS の写しと一致するはずのファイルの絶対パス。一致しなければ失敗にする")

    p = sub.add_parser("list")
    remote_options(p)
    p.set_defaults(func=cmd_list)
    p = sub.add_parser("snapshot")
    remote_options(p)
    skip_options(p)
    p.add_argument("--accept-excluded", action="append",
                   help="データの置き場で除いてよいと中まで確かめたものの絶対パス。1 件ずつ指定する")
    p.add_argument("--exclude-list", help="pc07-config だけ。keys で外すと決めたパスの一覧")
    p.add_argument("--replace", help="pc07-config だけ。作成と照合に成功したら消す、前の書庫")
    p.add_argument("--recipient", default=RECIPIENT_FILE)
    p.add_argument("--identity", default=IDENTITY_FILE)
    p.add_argument("--out-root", default="~")
    p.set_defaults(func=cmd_snapshot)
    p = sub.add_parser("keys")
    p.add_argument("--archive", required=True)
    p.add_argument("--identity", default=IDENTITY_FILE)
    p.add_argument("--vocabulary-repo", action="append",
                   help="名前を出してよい語を集めるリポジトリ。指定しなければ、この道具のリポジトリ")
    chosen = p.add_mutually_exclusive_group()
    chosen.add_argument("--names", action="append", type=int,
                        help="キーの名前も出すファイルの番号。指定しなければ、番号・種類・区分だけ")
    chosen.add_argument("--drop", action="append", type=int, help="書庫から外すファイルの番号")
    p.add_argument("--exclude-list", help="--drop のパスを足すファイル")
    p.add_argument("--expect", help="keys が出した書庫の指紋。--drop では必須")
    p.set_defaults(func=cmd_keys)
    p = sub.add_parser("verify")
    p.add_argument("--archive", required=True)
    p.add_argument("--identity", default=IDENTITY_FILE)
    p.set_defaults(func=cmd_verify)
    p = sub.add_parser("check")
    remote_options(p)
    skip_options(p)
    p.add_argument("--archive", required=True)
    p.add_argument("--identity", default=IDENTITY_FILE)
    p.set_defaults(func=cmd_check)
    return parser


def main(argv=None) -> int:
    args = build_parser().parse_args(argv)
    try:
        return args.func(args)
    except Failure as failure:
        say("%s result=failed phase=%s %s" % (args.command, failure.phase, failure.detail))
        return failure.code
    except subprocess.TimeoutExpired:
        say("%s result=failed phase=timeout" % args.command)
        return EXIT_FAILED


if __name__ == "__main__":
    sys.exit(main())
