"""07PC 側の受け取り。interim_copy.py が ssh の引数で渡して実行する（07PC にはプログラムを置かない）。

引数: <写し先のディレクトリ> [C の空きを見るパス（既定 /mnt/c）]
標準入力で命令（JSON の 1 行）と本体（4 バイトの長さ + データ。長さ 0 で終わり）を受け、標準出力に返事を返す。
扱うのは暗号文だけ。確定した名前は上書きしない。消すのは、この実行で作って確定しなかった一時ファイルと、
指定の数を超えた meta/ の古い世代だけ。
"""
import hashlib
import json
import os
import re
import secrets
import signal
import stat
import struct
import sys

NAME_RE = re.compile(
    r"(?:blobs/([0-9a-f]{2})/\1[0-9a-f]{62}\.age|quarantine/[0-9a-f]{64}\.age"
    r"|meta/(?:manifest|attempts)\.[0-9]{8}T[0-9]{6}Z\.jsonl\.age)\Z")
PART_RE = re.compile(r"\..*\.part\Z")
TOP_DIRS = ("blobs", "quarantine", "meta")
CHUNK = 1 << 20
MAX_FRAME = 4 << 20


class Fail(Exception):
    pass


def reply(obj, flush=True):
    sys.stdout.buffer.write((json.dumps(obj, separators=(",", ":")) + "\n").encode())
    if flush:
        sys.stdout.buffer.flush()


def read_exact(n):
    data = sys.stdin.buffer.read(n)
    if len(data) != n:
        raise EOFError
    return data


def read_message():
    line = sys.stdin.buffer.readline(65536)
    if not line.endswith(b"\n"):
        raise EOFError
    return json.loads(line)


def frames():
    while True:
        n = struct.unpack(">I", read_exact(4))[0]
        if n == 0:
            return
        if n > MAX_FRAME:
            raise Fail("frame_too_large")
        yield read_exact(n)


def check_private_dir(path):
    st = os.lstat(path)
    if not stat.S_ISDIR(st.st_mode) or st.st_uid != os.geteuid() or st.st_mode & 0o077:
        raise Fail("dir_not_private")


def fsync_dir(path):
    fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def ensure_dir(path):
    try:
        os.mkdir(path, 0o700)
        fsync_dir(os.path.dirname(path))
    except FileExistsError:
        pass
    check_private_dir(path)


def target(root, name):
    if not isinstance(name, str) or not NAME_RE.match(name):
        raise Fail("bad_name")
    return os.path.join(root, name)


def ensure_parents(root, name):
    path = root
    for part in name.split("/")[:-1]:
        path = os.path.join(path, part)
        ensure_dir(path)


def c_free(c_path):
    if not os.path.ismount(c_path):
        return None
    v = os.statvfs(c_path)
    return v.f_bavail * v.f_frsize


def file_digest(path):
    """ページキャッシュを外してから読み直し、(sha256, 大きさ, 権限) を返す。"""
    h = hashlib.sha256()
    size = 0
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    try:
        mode = stat.S_IMODE(os.fstat(fd).st_mode)
        os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
        while True:
            chunk = os.read(fd, CHUNK)
            if not chunk:
                break
            h.update(chunk)
            size += len(chunk)
        os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
    finally:
        os.close(fd)
    return h.hexdigest(), size, mode


def walk(root):
    """(名前, パス) の一覧と、残っている一時ファイルの数、想定外の名前の数を返す。"""
    files, parts, unexpected = [], 0, 0
    for top in TOP_DIRS:
        for dirpath, dirnames, filenames in os.walk(os.path.join(root, top)):
            dirnames.sort()
            for fn in sorted(filenames):
                path = os.path.join(dirpath, fn)
                name = os.path.relpath(path, root)
                if PART_RE.match(fn):
                    parts += 1
                elif NAME_RE.match(name) and stat.S_ISREG(os.lstat(path).st_mode):
                    files.append((name, path))
                else:
                    unexpected += 1
    return files, parts, unexpected


def remove_quietly(path):
    try:
        os.unlink(path)
    except FileNotFoundError:
        pass


def put(root, msg, c_path):
    """本体を一時名に受け取る。照合できたら (一時パス, 確定パス) を返し、できなければ None。"""
    final = target(root, msg.get("name"))
    exists = os.path.lexists(final)
    tmp = fd = None
    keep = False
    try:
        if not exists:
            ensure_parents(root, msg["name"])
            tmp = os.path.join(os.path.dirname(final), ".%s.%s.part" % (os.path.basename(final), secrets.token_hex(8)))
            fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        h = hashlib.sha256()
        size = 0
        for chunk in frames():
            h.update(chunk)
            size += len(chunk)
            if fd is not None:
                view = memoryview(chunk)
                while view:
                    view = view[os.write(fd, view):]
        trailer = read_message()
        if exists:
            reply({"ok": False, "error": "exists"})
            return None
        if trailer.get("abort"):
            reply({"ok": False, "error": "aborted"})
            return None
        os.fsync(fd)
        os.close(fd)
        fd = None
        if h.hexdigest() != trailer.get("sha256") or size != trailer.get("size"):
            reply({"ok": False, "error": "transfer_mismatch"})
            return None
        digest, on_disk, _ = file_digest(tmp)
        if digest != trailer["sha256"] or on_disk != size:
            reply({"ok": False, "error": "disk_mismatch"})
            return None
        reply({"ok": True, "sha256": digest, "size": on_disk, "c_free": c_free(c_path)})
        keep = True
        return tmp, final
    finally:
        if fd is not None:
            os.close(fd)
        if tmp is not None and not keep:
            remove_quietly(tmp)


def serve(root, c_path, state):
    while True:
        try:
            msg = read_message()
        except EOFError:
            return
        cmd = msg.get("cmd")
        if state["pending"] and cmd not in ("commit", "abort"):
            raise Fail("pending_not_resolved")
        if cmd == "hello":
            ensure_dir(root)
            for top in TOP_DIRS:
                ensure_dir(os.path.join(root, top))
            _, parts, unexpected = walk(root)
            reply({"ok": True, "c_free": c_free(c_path), "stale_parts": parts, "unexpected": unexpected})
        elif cmd == "stat":
            path = target(root, msg.get("name"))
            if os.path.lexists(path):
                digest, size, mode = file_digest(path)
                reply({"ok": True, "exists": True, "sha256": digest, "size": size, "mode": mode})
            else:
                reply({"ok": True, "exists": False})
        elif cmd == "list":
            files, parts, unexpected = walk(root)
            for name, path in files:
                if msg.get("hash"):
                    digest, size, mode = file_digest(path)
                    reply({"n": name, "s": size, "m": mode, "h": digest})
                else:
                    st = os.lstat(path)
                    reply({"n": name, "s": st.st_size, "m": stat.S_IMODE(st.st_mode)}, flush=False)
            reply({"end": True, "stale_parts": parts, "unexpected": unexpected})
        elif cmd == "put":
            state["pending"] = put(root, msg, c_path)
        elif cmd == "commit":
            if not state["pending"]:
                raise Fail("nothing_pending")
            tmp, final = state["pending"]
            try:
                os.link(tmp, final)
                result = {"ok": True}
            except FileExistsError:
                result = {"ok": False, "error": "exists"}
            os.unlink(tmp)
            state["pending"] = None
            fsync_dir(os.path.dirname(final))
            reply(result)
        elif cmd == "abort":
            if state["pending"]:
                remove_quietly(state["pending"][0])
                state["pending"] = None
            reply({"ok": True})
        elif cmd == "get":
            path = target(root, msg.get("name"))
            if not os.path.lexists(path):
                reply({"ok": False, "error": "missing"})
                continue
            fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
            try:
                reply({"ok": True, "size": os.fstat(fd).st_size})
                while True:
                    chunk = os.read(fd, CHUNK)
                    if not chunk:
                        break
                    sys.stdout.buffer.write(struct.pack(">I", len(chunk)) + chunk)
                sys.stdout.buffer.write(struct.pack(">I", 0))
                sys.stdout.buffer.flush()
                os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
            finally:
                os.close(fd)
        elif cmd == "prune":
            kind, keep = msg.get("kind"), msg.get("keep")
            if kind not in ("manifest", "attempts") or not isinstance(keep, int) or keep < 1:
                raise Fail("bad_prune")
            meta = os.path.join(root, "meta")
            pattern = re.compile(kind + r"\.[0-9]{8}T[0-9]{6}Z\.jsonl\.age\Z")
            names = sorted(n for n in os.listdir(meta) if pattern.match(n))
            deleted = names[:-keep]
            for n in deleted:
                os.unlink(os.path.join(meta, n))
            if deleted:
                fsync_dir(meta)
            reply({"ok": True, "deleted": ["meta/" + n for n in deleted], "remaining": len(names) - len(deleted)})
        elif cmd == "bye":
            reply({"ok": True})
            return
        else:
            raise Fail("unknown_command")


def main(argv):
    if len(argv) < 2:
        return 2
    root = argv[1]
    c_path = argv[2] if len(argv) > 2 else "/mnt/c"
    os.umask(0o077)
    for number in (signal.SIGHUP, signal.SIGTERM):
        signal.signal(number, lambda n, _f: sys.exit(128 + n))
    state = {"pending": None}
    try:
        if not os.path.isabs(root) or os.path.normpath(root) != root or (root + "/").startswith("/srv/"):
            raise Fail("root_not_allowed")
        serve(root, c_path, state)
        return 0
    except EOFError:
        return 1
    except Fail as e:
        reply({"ok": False, "error": str(e), "fatal": True})
        return 1
    except OSError as e:
        try:
            reply({"ok": False, "error": "os_error_%s" % e.errno, "fatal": True})
        except OSError:
            pass
        return 1
    finally:
        if state["pending"]:
            remove_quietly(state["pending"][0])


if __name__ == "__main__":
    sys.exit(main(sys.argv))
