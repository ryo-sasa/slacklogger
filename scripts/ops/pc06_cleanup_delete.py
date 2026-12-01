#!/usr/bin/env python3
"""06PC の片付けで、一覧に書いたパスを調べてから消す。NixOS で実行する。標準ライブラリだけを使う。

  check          一覧を調べる。何も消さない。合格すると一覧の指紋を出す。
  delete         check の指紋が同じ一覧だけを消す。1 つでも条件に外れたら、何も消さない。
  cluster-check  開発用の PostgreSQL のクラスタが、消すものに間違いないかを調べる。
  cluster-export 停止中の開発用のクラスタのデータを tar で受け取り、暗号化して NixOS に置いて照合する。
  cluster-drop   cluster-check の指紋が同じで、照合した写しがデータと合うときだけ pg_dropcluster を実行する。

一覧は 1 行 1 パス。`#` で始まる行は読まない。消した行には `# 済 <時刻>` を付ける。
消してよい範囲と残すものは pc06_cleanup_delete_remote.py の先頭にある。
標準出力には行番号・区切り・件数・理由だけを出し、パスは出さない。
終了コード: 0 成功 / 1 途中で止まった / 2 前提が足りない / 3 条件に外れた（何も消していない）。
手順は docs/ops/pc06-cleanup.md。
"""
from __future__ import annotations

import argparse
import base64
import collections
import contextlib
import datetime as dt
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

EXIT_OK, EXIT_STOPPED, EXIT_USAGE, EXIT_REJECTED = 0, 1, 2, 3
REMOTE_PROGRAM = "pc06_cleanup_delete_remote.py"
USER_HOST, USER_COMMAND = "slacklogger06-wsl", "python3 -I -"
ROOT_HOST, ROOT_COMMAND = "slacklogger06-win", "wsl -d Ubuntu-24.04 -u root -- python3 -I -"
DONE_MARK = "# 済 "
KEY_DIR = "~/.local/share/slacklogger-backup-key"
RECIPIENT_FILE = KEY_DIR + "/recipient.pub"
IDENTITY_FILE = KEY_DIR + "/slacklogger-backup.agekey"
# これを超えるときは写さず、先に報告する。
EXPORT_MAX_BYTES = 2 * 1024 ** 3
# 書庫の中の最上位の名前。データと設定。
EXPORT_TREES = ("pgdata", "slacklogger_dev")


class Failure(Exception):
    def __init__(self, phase: str, code: int = EXIT_USAGE):
        super().__init__(phase)
        self.phase, self.code = phase, code


def say(message: str) -> None:
    print(message, flush=True)


def read_list(path: Path) -> tuple:
    """(全部の行, [(行番号, パス)])。"""
    try:
        text = path.read_bytes().decode("utf-8")
    except (OSError, UnicodeDecodeError):
        raise Failure("list_unreadable")
    lines = text.split("\n")
    if lines and lines[-1] == "":
        lines.pop()
    entries = [(number, line) for number, line in enumerate(lines, 1) if line.strip() and not line.startswith("#")]
    return lines, entries


def list_fingerprint(args, entries: list) -> str:
    value = [bool(args.root), [path for _, path in entries], sorted(args.release or ()), sorted(args.keep or ())]
    return hashlib.sha256(json.dumps(value).encode()).hexdigest()[:16]


def mark_done(path: Path, lines: list, number: int) -> None:
    now = dt.datetime.now().astimezone().strftime("%Y-%m-%dT%H:%M:%S%z")
    lines[number - 1] = "%s%s %s" % (DONE_MARK, now, lines[number - 1])
    temporary = path.with_name(path.name + ".tmp")
    fd = os.open(str(temporary), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write("".join(line + "\n" for line in lines))
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(str(temporary), str(path))


@contextlib.contextmanager
def remote(args, config: dict):
    """遠隔の処理。どの経路で抜けても、出力を読み切って終了を待つ。"""
    process = start_remote(args, config)
    try:
        yield process
    finally:
        if not process.stdout.closed:
            for _ in iter(lambda: process.stdout.read(1 << 16), b""):
                pass
        try:
            process.wait(timeout=60)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
        process.stdout.close()


def wrapped_program(config: dict) -> bytes:
    program = Path(__file__).with_name(REMOTE_PROGRAM)
    source = "CONFIG = %s\n%s" % (ascii(config), program.read_text(encoding="utf-8"))
    # root は Windows の ssh を通るので、ASCII だけにして渡す。
    return ("import base64\nexec(compile(base64.b64decode(%r), 'remote', 'exec'))\n"
            % base64.b64encode(source.encode()).decode()).encode()


def ssh_command(args, root: bool) -> list:
    ssh = shutil.which("ssh")
    if not ssh:
        raise Failure("ssh_missing")
    host = args.ssh_host or (ROOT_HOST if root else USER_HOST)
    return [ssh, "-o", "BatchMode=yes", "-o", "ConnectTimeout=20", "-o", "ServerAliveInterval=15",
            "-o", "ServerAliveCountMax=8", host, ROOT_COMMAND if root else USER_COMMAND]


def start_remote(args, config: dict):
    program = wrapped_program(config)
    process = subprocess.Popen(ssh_command(args, config["root"]), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL)
    try:
        process.stdin.write(program)
        process.stdin.close()
    except BrokenPipeError:
        pass
    return process


def remote_lines(process):
    for raw in process.stdout:
        parts = raw.decode("utf-8", "replace").strip("\r\n").split("|")
        if parts[0] in ("REJECT", "ENTRY", "DEL", "FAIL", "ERR", "CLUSTER", "DONE"):
            yield parts
    process.wait()


def config_for(args, mode: str, entries: list) -> dict:
    return {"mode": mode, "root": bool(args.root), "entries": [list(e) for e in entries],
            "release": list(args.release or ()), "keep": list(args.keep or ())}


def cmd_check(args) -> int:
    _, entries = read_list(Path(args.list))
    if not entries:
        raise Failure("list_empty")
    totals: dict = collections.defaultdict(lambda: [0, 0, 0])
    rejected, done = 0, None
    try:
        with remote(args, config_for(args, "check", entries)) as process:
            for parts in remote_lines(process):
                if parts[0] == "ENTRY":
                    row = totals[parts[2]]
                    row[0] += 1
                    row[1] += int(parts[3])
                    row[2] += int(parts[4])
                elif parts[0] == "REJECT":
                    rejected += 1
                    say("reject line=%s reason=%s area=%s" % (parts[1], parts[2], parts[3]))
                elif parts[0] == "ERR":
                    raise Failure("remote_" + parts[1], EXIT_REJECTED)
                elif parts[0] == "DONE":
                    done = parts[1]
    except (ValueError, IndexError):
        raise Failure("remote_bad_output", EXIT_STOPPED)
    for label, (count, files, size) in sorted(totals.items()):
        say("area=%s entries=%d files=%d bytes=%d" % (label, count, files, size))
    accounted = sum(row[0] for row in totals.values())
    if rejected or done == "rejected":
        say("check result=rejected rejects=%d" % rejected)
        return EXIT_REJECTED
    if done != "checked" or process.returncode != 0 or accounted != len(entries):
        raise Failure("remote_failed", EXIT_STOPPED)
    say("check result=pass entries=%d fingerprint=%s" % (len(entries), list_fingerprint(args, entries)))
    return EXIT_OK


def cmd_delete(args) -> int:
    path = Path(args.list)
    lines, entries = read_list(path)
    if not entries:
        raise Failure("list_empty")
    if args.expect != list_fingerprint(args, entries):
        raise Failure("list_changed", EXIT_REJECTED)
    waiting = {number for number, _ in entries}
    deleted, rejected, done, stopped = 0, 0, None, None
    try:
        with remote(args, config_for(args, "delete", entries)) as process:
            for parts in remote_lines(process):
                if parts[0] == "DEL":
                    number = int(parts[1])
                    if number not in waiting:
                        raise Failure("remote_bad_output", EXIT_STOPPED)
                    waiting.discard(number)
                    mark_done(path, lines, number)
                    deleted += 1
                elif parts[0] == "REJECT":
                    rejected += 1
                    say("reject line=%s reason=%s area=%s" % (parts[1], parts[2], parts[3]))
                elif parts[0] == "FAIL":
                    stopped = "line=%s reason=%s" % (parts[1], parts[2])
                elif parts[0] == "ERR":
                    raise Failure("remote_" + parts[1], EXIT_REJECTED)
                elif parts[0] == "DONE":
                    done = parts[1]
    except (ValueError, IndexError):
        raise Failure("remote_bad_output", EXIT_STOPPED)
    if done == "rejected":
        say("delete result=rejected rejects=%d deleted=0" % rejected)
        return EXIT_REJECTED
    if done == "deleted" and process.returncode == 0 and not waiting:
        say("delete result=pass deleted=%d" % deleted)
        return EXIT_OK
    say("delete result=%s deleted=%d remaining=%d %s"
        % ("stopped" if stopped else "interrupted", deleted, len(waiting), stopped or ""))
    return EXIT_STOPPED


def age_binary() -> str:
    found = shutil.which("age")
    if not found:
        raise Failure("age_missing")
    return found


def key_file(path: str, name: str) -> Path:
    expanded = Path(os.path.expanduser(path))
    if not expanded.is_file():
        raise Failure(name + "_missing")
    return expanded


def file_sha256(path: Path) -> str:
    digest = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


class Hashing:
    """読んだ分の指紋と大きさを数える。"""

    def __init__(self, source):
        self.source, self.digest, self.size = source, hashlib.sha256(), 0

    def read(self, size=-1):
        chunk = self.source.read(size)
        self.digest.update(chunk)
        self.size += len(chunk)
        return chunk


def decrypted_tar(path: Path, identity: Path) -> tuple:
    """復号しながら読み、(tar の SHA-256, 大きさ, {最上位の名前: [通常のファイルの数, 大きさの合計]})。

    平文はディスクに書かず、中は表示しない。
    """
    process = subprocess.Popen([age_binary(), "-d", "-i", str(identity), str(path)],
                               stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    reader = Hashing(process.stdout)
    try:
        trees: dict = {}
        sizes: dict = {}
        with tarfile.open(fileobj=reader, mode="r|") as tar:
            for member in tar:
                if member.isreg():
                    sizes[member.name] = member.size
                elif member.islnk() and member.linkname in sizes:
                    # 同じ内容を指すハードリンクも、元ではファイルの 1 つで、大きさも数える。
                    sizes[member.name] = sizes[member.linkname]
                elif member.islnk():
                    raise Failure("export_unreadable", EXIT_STOPPED)
                else:
                    continue
                row = trees.setdefault(member.name.split("/", 1)[0], [0, 0])
                row[0] += 1
                row[1] += sizes[member.name]
        while reader.read(1 << 20):
            pass
        if process.wait(timeout=600) != 0:
            raise Failure("export_decrypt_failed", EXIT_STOPPED)
    except (tarfile.TarError, OSError, EOFError):
        raise Failure("export_unreadable", EXIT_STOPPED)
    finally:
        if process.poll() is None:
            process.kill()
            process.wait()
        process.stdout.close()
    return reader.digest.hexdigest(), reader.size, trees


def tree_counts(trees: dict) -> dict:
    """記録の {名前: {files, bytes, ...}} を、書庫を数えた形にする。0 件の名前は書庫に現れない。"""
    return {name: [row["files"], row["bytes"]] for name, row in trees.items() if row["files"]}


def write_0600(path: Path, text: str) -> None:
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(text)
        fh.flush()
        os.fsync(fh.fileno())


def cmd_export(args) -> int:
    age = age_binary()
    recipient = key_file(args.recipient, "recipient")
    identity = key_file(args.identity, "identity")
    now = dt.datetime.now(dt.timezone.utc)
    out_dir = Path(os.path.expanduser(args.out_root)) \
        / ("slacklogger-archive-pc06-devdb-%s" % now.astimezone().strftime("%Y%m%d"))
    out_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    os.chmod(out_dir, 0o700)
    name = "pc06-devdb-%s.tar.age" % now.strftime("%Y%m%dT%H%M%S%fZ")
    final, partial = out_dir / name, out_dir / (name + ".partial")
    config = {"mode": "cluster-export", "root": True, "max_bytes": args.max_bytes}
    old_umask = os.umask(0o077)
    try:
        with tempfile.TemporaryFile() as program, tempfile.TemporaryFile() as errors:
            program.write(wrapped_program(config))
            program.seek(0)
            # tar の中身は、ディスクに置かずに age へ渡す。
            ssh = subprocess.Popen(ssh_command(args, True), stdin=program, stdout=subprocess.PIPE, stderr=errors)
            encrypt = subprocess.Popen([age, "-R", str(recipient), "-o", str(partial)], stdin=ssh.stdout,
                                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            ssh.stdout.close()
            try:
                age_rc = encrypt.wait(timeout=args.timeout_s)
                ssh_rc = ssh.wait(timeout=60)
            except subprocess.TimeoutExpired:
                for process in (ssh, encrypt):
                    process.kill()
                    process.wait()
                raise Failure("timeout", EXIT_STOPPED)
            errors.seek(0)
            rows = {}
            tree_rows = []
            for line in errors.read().decode("utf-8", "replace").splitlines():
                parts = line.strip("\r").split("|")
                if parts[0] == "TREE":
                    tree_rows.append(parts[1:])
                elif parts[0] in ("ERR", "STREAM", "DONE"):
                    rows[parts[0]] = parts[1:]
        if "ERR" in rows:
            reason = rows["ERR"][0] if re.match(r"^[a-z0-9_]{1,60}$", rows["ERR"][0]) else "unknown"
            raise Failure("remote_" + reason, EXIT_REJECTED)
        if ssh_rc != 0 or rows.get("DONE") != ["exported"]:
            raise Failure("remote_failed", EXIT_STOPPED)
        if age_rc != 0:
            raise Failure("encrypt_failed", EXIT_STOPPED)
        try:
            trees = {name: {"files": int(files), "bytes": int(size), "fingerprint": state}
                     for name, files, size, state in tree_rows}
            stream, stream_bytes = rows["STREAM"][0], int(rows["STREAM"][1])
        except (KeyError, IndexError, ValueError):
            raise Failure("remote_bad_output", EXIT_STOPPED)
        if len(tree_rows) != len(EXPORT_TREES) or sorted(trees) != sorted(EXPORT_TREES):
            raise Failure("remote_bad_output", EXIT_STOPPED)
        # 送った tar が届いたことと、元のデータと設定の、ファイルの数と大きさの合計。
        if decrypted_tar(partial, identity) != (stream, stream_bytes, tree_counts(trees)):
            raise Failure("export_mismatch", EXIT_STOPPED)
        os.chmod(partial, 0o600)
        digest = file_sha256(partial)
        os.replace(str(partial), str(final))
    except BaseException:
        partial.unlink(missing_ok=True)
        raise
    finally:
        os.umask(old_umask)
    record = {"file": name, "file_sha256": digest, "stream_sha256": stream, "stream_bytes": stream_bytes,
              "trees": trees}
    write_0600(out_dir / (name + ".sha256"), "%s  %s\n" % (digest, name))
    write_0600(out_dir / (name + ".json"), json.dumps(record, indent=2, sort_keys=True) + "\n")
    say("cluster-export result=pass file=%s/%s bytes=%d %s"
        % (out_dir.name, name, final.stat().st_size,
           " ".join("%s_files=%d %s_bytes=%d" % (n, trees[n]["files"], n, trees[n]["bytes"]) for n in EXPORT_TREES)))
    return EXIT_OK


def verified_export(path: Path, identity: Path) -> dict:
    """写しを復号して記録と照合し、写した時点の {最上位の名前: 指紋} を返す。"""
    try:
        record = json.loads(path.with_name(path.name + ".json").read_text(encoding="utf-8"))
        trees = record["trees"]
        if sorted(trees) != sorted(EXPORT_TREES):
            raise KeyError("trees")
        expected = (record["stream_sha256"], record["stream_bytes"], tree_counts(trees))
        whole = record["file_sha256"]
        states = {name: trees[name]["fingerprint"] for name in EXPORT_TREES}
        actual = file_sha256(path)
    except (OSError, ValueError, KeyError, TypeError, AttributeError):
        raise Failure("export_not_verified", EXIT_REJECTED)
    if actual != whole or decrypted_tar(path, identity) != expected:
        raise Failure("export_not_verified", EXIT_REJECTED)
    return states


def cmd_cluster(args) -> int:
    config = {"mode": args.command, "root": True, "expect": getattr(args, "expect", None)}
    if args.command == "cluster-drop":
        config["expect_trees"] = verified_export(Path(args.export), key_file(args.identity, "identity"))
    value, done = None, None
    with remote(args, config) as process:
        for parts in remote_lines(process):
            if parts[0] == "CLUSTER" and len(parts) == 2:
                value = parts[1]
            elif parts[0] == "ERR" and len(parts) == 2:
                say("%s result=failed phase=%s" % (args.command, parts[1]))
                return EXIT_STOPPED if parts[1].startswith("drop_failed") else EXIT_REJECTED
            elif parts[0] == "DONE" and len(parts) == 2:
                done = parts[1]
    if process.returncode != 0 or done not in ("checked", "dropped"):
        raise Failure("remote_failed", EXIT_STOPPED)
    say("%s result=pass fingerprint=%s" % (args.command, value))
    return EXIT_OK


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="06PC の片付けの削除を、条件を調べてから行う")
    sub = parser.add_subparsers(dest="command", required=True)
    for name, func in (("check", cmd_check), ("delete", cmd_delete)):
        p = sub.add_parser(name)
        p.add_argument("--list", required=True)
        p.add_argument("--root", action="store_true", help="root で消す区切りの一覧")
        p.add_argument("--release", action="append", help="残す扱いを外すパス。一覧にある、そのパスだけ")
        p.add_argument("--keep", action="append", help="進行中の作業が使うので消さないパス")
        p.add_argument("--ssh-host")
        if name == "delete":
            p.add_argument("--expect", required=True, help="check が出した指紋")
        p.set_defaults(func=func)
    for name in ("cluster-check", "cluster-drop"):
        p = sub.add_parser(name)
        p.add_argument("--ssh-host")
        if name == "cluster-drop":
            p.add_argument("--expect", required=True)
            p.add_argument("--export", required=True, help="cluster-export が作った .tar.age")
            p.add_argument("--identity", default=IDENTITY_FILE)
        p.set_defaults(func=cmd_cluster)
    p = sub.add_parser("cluster-export")
    p.add_argument("--ssh-host")
    p.add_argument("--recipient", default=RECIPIENT_FILE)
    p.add_argument("--identity", default=IDENTITY_FILE)
    p.add_argument("--out-root", default="~")
    p.add_argument("--max-bytes", type=int, default=EXPORT_MAX_BYTES, help="超えるときは写さない。先に報告する")
    p.add_argument("--timeout-s", type=int, default=3600)
    p.set_defaults(func=cmd_export)
    return parser


def main(argv=None) -> int:
    args = build_parser().parse_args(argv)
    try:
        return args.func(args)
    except Failure as failure:
        say("%s result=failed phase=%s" % (args.command, failure.phase))
        return failure.code


if __name__ == "__main__":
    sys.exit(main())
