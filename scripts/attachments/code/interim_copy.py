#!/usr/bin/env python3
"""添付の暗号化した写し（暗号化保存の本番までの暫定）を 07PC に足し、照合する。

  plan   : まだ送っていない本体の件数と大きさを出す（07PC につながない）
  send   : blobs/ と quarantine/ のまだ送っていない本体と、manifest.jsonl・logs/attempts.jsonl の新しい世代を送る
  verify : 07PC の一覧を送った記録と照らし、抜き取りを復号して平文の SHA-256 と大きさを確かめる

1 件ずつ age（受取人は DB の暗号化ダンプと同じ）で暗号化しながら ssh へ流す。NixOS に暗号文のファイルを作らず、
07PC に平文を送らない。07PC では一時名に書き、fsync して読み直した SHA-256 が一致した後に、上書きせずに確定する。
取得のロック（control/fetcher.lock）は、写す範囲を決める間だけ持つ。本体は内容の SHA-256 を名前にして
書き換えず、2 つの jsonl は追記だけなので、決めた長さまで読めば内容は変わらない。転送の間も持つと、
重なった日次の取得が終了コード 73（unit では成功扱い）で終わり、取得されない。

標準出力は件数・大きさ・区分だけ。失敗した件の名前は <状態の場所>/failures.jsonl に残す。
終了コード: 0 正常、1 接続などの失敗、2 設定の誤り、4 照合の不一致・失敗した件がある、5 STOP で停止、73 実行中。
"""
import argparse
import base64
import fcntl
import hashlib
import json
import os
import random
import re
import shlex
import shutil
import struct
import subprocess
import sys
import threading
import time
import traceback
import zlib

EXIT_OK, EXIT_FAILED, EXIT_USAGE, EXIT_MISMATCH, EXIT_STOPPED, EXIT_BUSY = 0, 1, 2, 4, 5, 73
CHUNK = 1 << 20
GIB = 1 << 30
KEY_DIR = "~/.local/share/slacklogger-backup-key"
HEX64 = re.compile(r"[0-9a-f]{64}\Z")
RECIPIENT_RE = re.compile(r"age1[a-z0-9]{58}\Z")
META = (("attempts", "logs/attempts.jsonl"), ("manifest", "manifest.jsonl"))
MAX_CONSECUTIVE_FAILURES = 20


class CopyError(Exception):
    def __init__(self, category, code=EXIT_FAILED):
        super().__init__(category)
        self.category, self.code = category, code


class ItemError(Exception):
    """その 1 件だけの失敗。接続は使い続ける。"""


def emit(obj):
    print(json.dumps(obj, ensure_ascii=False), flush=True)


def stamp(t=None):
    return time.strftime("%Y-%m-%dT%H:%M:%S%z", time.localtime(t))


# ---------------------------------------------------------------- 手元の状態

class State:
    """送った記録（sent.jsonl、追記のみ。同じ名前は後の行が正しい）。"""

    def __init__(self, directory):
        self.dir = directory
        os.makedirs(directory, mode=0o700, exist_ok=True)
        os.chmod(directory, 0o700)
        self.path = os.path.join(directory, "sent.jsonl")
        self.records = {}
        self._fh = None
        try:
            with open(self.path, "rb") as fh:
                data = fh.read()
        except FileNotFoundError:
            data = b""
        for line in data.split(b"\n"):
            try:
                rec = json.loads(line)
                self.records[rec["name"]] = rec
            except (ValueError, KeyError, TypeError):
                continue  # 書きかけの行
        self._need_newline = bool(data) and not data.endswith(b"\n")

    def _open(self, name, append=True):
        flags = os.O_WRONLY | os.O_CREAT | (os.O_APPEND if append else os.O_TRUNC)
        return os.open(os.path.join(self.dir, name), flags, 0o600)

    def record(self, rec, sync=False):
        if self._fh is None:
            self._fh = os.fdopen(self._open("sent.jsonl"), "a", encoding="utf-8")
            if self._need_newline:
                self._fh.write("\n")
        self._fh.write(json.dumps(rec, separators=(",", ":")) + "\n")
        self._fh.flush()
        if sync:
            os.fsync(self._fh.fileno())
        self.records[rec["name"]] = rec

    def sync(self):
        if self._fh is not None:
            os.fsync(self._fh.fileno())

    def failure(self, name, category):
        with os.fdopen(self._open("failures.jsonl"), "a", encoding="utf-8") as fh:
            fh.write(json.dumps({"at": stamp(), "name": name, "category": category}) + "\n")

    def write_status(self, filename, obj):
        tmp = filename + ".tmp"
        with os.fdopen(self._open(tmp, append=False), "w", encoding="utf-8") as fh:
            json.dump(obj, fh, ensure_ascii=False, indent=1)
            fh.flush()
            os.fsync(fh.fileno())
        os.replace(os.path.join(self.dir, tmp), os.path.join(self.dir, filename))

    def latest_meta(self, kind):
        names = sorted(n for n, r in self.records.items()
                       if n.startswith("meta/%s." % kind) and r.get("state") == "sent")
        return self.records[names[-1]] if names else None


def try_flock(path):
    fd = os.open(path, os.O_RDWR | os.O_CREAT, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        os.close(fd)
        return None
    return fd


def unit_busy(unit):
    if not unit:
        return False
    try:
        out = subprocess.run(["systemctl", "--user", "is-active", unit], capture_output=True, text=True, timeout=30)
    except (OSError, subprocess.TimeoutExpired):
        raise CopyError("unit_state_unknown")
    return out.stdout.strip() in ("active", "activating", "reloading", "deactivating")


def acquire_fetch_lock(args):
    """日次の取得の unit が動いていない状態で、取得のロックを取る。"""
    path = os.path.join(args.root, "control", "fetcher.lock")
    deadline = time.monotonic() + args.lock_wait
    while True:
        if not unit_busy(args.refresh_unit):
            fd = try_flock(path)
            if fd is not None:
                if not unit_busy(args.refresh_unit):
                    return fd
                os.close(fd)
        if time.monotonic() >= deadline:
            raise CopyError("fetch_busy", EXIT_BUSY)
        time.sleep(min(args.lock_poll, max(0.05, deadline - time.monotonic())))


def local_bodies(root):
    """{写し先の名前: (手元のパス, 平文の SHA-256, 大きさ)} と、想定外の名前の数。"""
    out, unexpected = {}, 0
    for top in ("blobs", "quarantine"):
        for dirpath, _, filenames in os.walk(os.path.join(root, top)):
            rel = os.path.relpath(dirpath, root)
            for fn in filenames:
                expected_dir = os.path.join("blobs", fn[:2]) if top == "blobs" else "quarantine"
                path = os.path.join(dirpath, fn)
                if not HEX64.match(fn) or rel != expected_dir or os.path.islink(path):
                    unexpected += 1
                    continue
                out["%s/%s.age" % (rel, fn)] = (path, fn, os.path.getsize(path))
    return out, unexpected


def prefix_digests(path, lengths):
    """path の先頭 n バイトの SHA-256 を、lengths の各 n について返す（届かない n は None）。"""
    result = {n: None for n in lengths}
    pending = sorted(set(lengths))
    h = hashlib.sha256()
    done = 0
    with open(path, "rb") as fh:
        while pending:
            if pending[0] == done:
                result[pending.pop(0)] = h.hexdigest()
                continue
            chunk = fh.read(min(CHUNK, pending[0] - done))
            if not chunk:
                break
            h.update(chunk)
            done += len(chunk)
    return result


# ---------------------------------------------------------------- 07PC との接続

def remote_command(args):
    if args.receiver_command:
        return json.loads(args.receiver_command) + [args.remote_dir] + ([args.c_path] if args.c_path else [])
    source = os.path.join(os.path.dirname(os.path.abspath(__file__)), "interim_receiver.py")
    with open(source, "rb") as fh:
        payload = base64.b64encode(zlib.compress(fh.read(), 9)).decode()
    boot = ("import base64,zlib;exec(compile(zlib.decompress(base64.b64decode('%s')),'interim_receiver','exec'))"
            % payload)
    remote = "nice -n 10 python3 -I -c %s %s" % (shlex.quote(boot), shlex.quote(args.remote_dir))
    return ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=20", "-o", "ServerAliveInterval=15",
            "-o", "ServerAliveCountMax=8", args.ssh_host, remote]


class Session:
    def __init__(self, args, state):
        log = os.open(os.path.join(state.dir, "ssh-stderr.log"), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        try:
            self.proc = subprocess.Popen(remote_command(args), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                         stderr=log)
        except OSError:
            raise CopyError("transport_start_failed")
        finally:
            os.close(log)

    def write(self, data):
        try:
            self.proc.stdin.write(data)
        except (BrokenPipeError, ValueError):
            raise CopyError("connection_lost")

    def flush(self):
        try:
            self.proc.stdin.flush()
        except (BrokenPipeError, ValueError):
            raise CopyError("connection_lost")

    def send(self, obj):
        self.write((json.dumps(obj, separators=(",", ":")) + "\n").encode())
        self.flush()

    def frame(self, data):
        self.write(struct.pack(">I", len(data)))
        if data:
            self.write(data)

    def recv(self):
        line = self.proc.stdout.readline()
        if not line.endswith(b"\n"):
            raise CopyError("connection_lost")
        try:
            obj = json.loads(line)
        except ValueError:
            raise CopyError("bad_reply")
        if obj.get("fatal"):
            raise CopyError("receiver_" + re.sub(r"[^a-z0-9_]", "", str(obj.get("error")))[:40])
        return obj

    def call(self, obj):
        self.send(obj)
        return self.recv()

    def read_frames(self):
        while True:
            head = self.proc.stdout.read(4)
            if len(head) != 4:
                raise CopyError("connection_lost")
            n = struct.unpack(">I", head)[0]
            if n == 0:
                return
            data = self.proc.stdout.read(n)
            if len(data) != n:
                raise CopyError("connection_lost")
            yield data

    def listing(self, with_hash=False):
        self.send({"cmd": "list", "hash": with_hash})
        files = {}
        while True:
            row = self.recv()
            if row.get("end"):
                return files, row
            files[row["n"]] = row

    def close(self, polite=True):
        try:
            if polite:
                self.call({"cmd": "bye"})
            self.proc.stdin.close()
        except (CopyError, OSError):
            pass
        try:
            self.proc.wait(timeout=60 if polite else 10)
        except subprocess.TimeoutExpired:
            self.proc.kill()
            self.proc.wait()
        self.proc.stdout.close()


class Limiter:
    def __init__(self, mb_per_s):
        self.rate = mb_per_s * 1e6
        self.start = time.monotonic()
        self.bytes = 0

    def add(self, n):
        self.bytes += n
        if self.rate > 0:
            wait = self.bytes / self.rate - (time.monotonic() - self.start)
            if wait > 0:
                time.sleep(wait)


# ---------------------------------------------------------------- 送る

def send_one(session, state, args, limiter, name, path, plain_sha, plain_size):
    """path の先頭 plain_size バイトを暗号化して送り、確定する。戻り値は (暗号文の大きさ, C の空き)。"""
    try:
        source = open(path, "rb")
    except OSError:
        raise ItemError("local_unreadable")
    with source:
        age = subprocess.Popen([args.age, "-R", args.recipient], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL)
        seen = {"hash": hashlib.sha256(), "size": 0, "error": None}

        def feed():
            try:
                left = plain_size
                while left:
                    chunk = source.read(min(CHUNK, left))
                    if not chunk:
                        break
                    seen["hash"].update(chunk)
                    seen["size"] += len(chunk)
                    left -= len(chunk)
                    age.stdin.write(chunk)
                age.stdin.close()
            except (OSError, ValueError) as e:
                seen["error"] = e
                try:
                    age.stdin.close()
                except (OSError, ValueError):
                    pass

        thread = threading.Thread(target=feed, daemon=True)
        cipher = hashlib.sha256()
        size = 0
        try:
            session.send({"cmd": "put", "name": name})
            thread.start()
            while True:
                chunk = age.stdout.read(CHUNK)
                if not chunk:
                    break
                cipher.update(chunk)
                size += len(chunk)
                session.frame(chunk)
                limiter.add(len(chunk))
            thread.join()
            rc = age.wait()
        finally:
            if age.poll() is None:
                age.kill()
                age.wait()
            age.stdout.close()
    problem = None
    if rc != 0 or seen["error"] is not None:
        problem = "encrypt_failed"
    elif seen["size"] != plain_size or seen["hash"].hexdigest() != plain_sha:
        problem = "local_mismatch"
    session.frame(b"")
    if problem:
        session.send({"abort": True})
        session.recv()
        raise ItemError(problem)
    session.send({"size": size, "sha256": cipher.hexdigest()})
    answer = session.recv()
    if not answer.get("ok"):
        raise ItemError("remote_" + str(answer.get("error")))
    if answer.get("sha256") != cipher.hexdigest() or answer.get("size") != size:
        session.call({"cmd": "abort"})
        raise ItemError("remote_digest_mismatch")
    rec = {"name": name, "state": "pending", "plain_sha256": plain_sha, "plain_size": plain_size,
           "cipher_sha256": cipher.hexdigest(), "cipher_size": size, "at": stamp()}
    state.record(rec, sync=True)  # 確定の直後に落ちても、次の回に引き継げるようにする
    done = session.call({"cmd": "commit"})
    if not done.get("ok"):
        raise ItemError("remote_" + str(done.get("error")))
    state.record(dict(rec, state="sent"))
    return size, answer.get("c_free")


def check_c_free(args, value):
    if value is None:
        if not args.allow_unknown_c:
            raise CopyError("c_free_unknown")
    elif value < args.c_floor_gib * GIB:
        raise CopyError("c_free_below_floor")


def run_send(args, state, report):
    check_encrypt_tools(args)
    lock_fd = acquire_fetch_lock(args)
    try:
        meta_sizes = {kind: os.path.getsize(os.path.join(args.root, rel)) for kind, rel in META}
        meta_digests = {}
        for kind, rel in META:
            prev = state.latest_meta(kind)
            lengths = [meta_sizes[kind]] + ([prev["plain_size"]] if prev else [])
            meta_digests[kind] = prefix_digests(os.path.join(args.root, rel), lengths)
        bodies, unexpected = local_bodies(args.root)
    finally:
        os.close(lock_fd)

    counts = report["counts"]
    counts.update(local_bodies=len(bodies), local_unexpected_names=unexpected, adopted=0, remote_missing=0,
                  bodies_to_send=0, bodies_sent=0, bodies_plain_bytes=0, cipher_bytes=0, meta_sent=0,
                  meta_unchanged=0, meta_pruned=0)
    failures = report["failures"]

    def fail(name, category):
        failures[category] = failures.get(category, 0) + 1
        state.failure(name, category)

    session = Session(args, state)
    polite = False
    try:
        hello = session.call({"cmd": "hello"})
        check_c_free(args, hello.get("c_free"))
        report["remote_c_free_gib_before"] = None if hello.get("c_free") is None else round(hello["c_free"] / GIB, 1)
        report["remote_stale_parts"] = hello.get("stale_parts")
        remote, _ = session.listing()

        # 送った記録と 07PC の一覧を合わせる
        for name, rec in list(state.records.items()):
            if rec.get("state") == "pending":
                answer = session.call({"cmd": "stat", "name": name})
                if answer.get("exists") and answer.get("sha256") == rec["cipher_sha256"]:
                    state.record(dict(rec, state="sent"))
                    counts["adopted"] += 1
            elif rec.get("state") == "sent":
                row = remote.get(name)
                if row is None:  # 本体はこの回で送り直す。消えた理由を確かめるので、失敗にも数える
                    counts["remote_missing"] += 1
                    fail(name, "remote_missing")
                    state.record(dict(rec, state="missing"))
                elif row["s"] != rec["cipher_size"]:
                    fail(name, "remote_size_mismatch")

        todo = []
        for name in sorted(bodies):
            if state.records.get(name, {}).get("state") == "sent":
                continue
            if name in remote:
                fail(name, "remote_exists_unrecorded")  # 中身を確かめられないので、上書きも採用もしない
                continue
            todo.append(name)
        counts["bodies_to_send"] = len(todo)

        limiter = Limiter(args.limit_mbps)
        started = last = time.monotonic()
        consecutive = 0
        stop_path = os.path.join(state.dir, "STOP")
        stopped = False
        for name in todo:
            if os.path.exists(stop_path):
                stopped = True
                break
            path, plain_sha, plain_size = bodies[name]
            try:
                size, free = send_one(session, state, args, limiter, name, path, plain_sha, plain_size)
            except ItemError as e:
                fail(name, str(e))
                consecutive += 1
                if consecutive >= MAX_CONSECUTIVE_FAILURES:
                    raise CopyError("too_many_failures")
                continue
            consecutive = 0
            counts["bodies_sent"] += 1
            counts["bodies_plain_bytes"] += plain_size
            counts["cipher_bytes"] += size
            check_c_free(args, free)
            now = time.monotonic()
            if now - last >= args.progress_seconds:
                last = now
                emit({"progress": counts["bodies_sent"], "of": len(todo), "cipher_bytes": counts["cipher_bytes"],
                      "mb_per_s": round(counts["cipher_bytes"] / 1e6 / (now - started), 1)})
        state.sync()

        # 本体の後に jsonl の世代を送る（世代が指す本体が先に写っている状態にする）
        if not stopped:
            for kind, rel in META:
                path = os.path.join(args.root, rel)
                length = meta_sizes[kind]
                digest = meta_digests[kind][length]
                prev = state.latest_meta(kind)
                if digest is None:
                    fail(rel, "meta_shrank")
                    continue
                if prev:
                    if meta_digests[kind].get(prev["plain_size"]) != prev["plain_sha256"] or length < prev["plain_size"]:
                        fail(rel, "meta_not_append_only")  # 前の世代を残すため、送らず、消さない
                        continue
                    if length == prev["plain_size"]:
                        counts["meta_unchanged"] += 1
                        continue
                name = "meta/%s.%s.jsonl.age" % (kind, time.strftime("%Y%m%dT%H%M%SZ", time.gmtime()))
                if name in state.records or name in remote:
                    fail(name, "meta_name_exists")
                    continue
                try:
                    size, free = send_one(session, state, args, limiter, name, path, digest, length)
                except ItemError as e:
                    fail(name, str(e))
                    continue
                counts["meta_sent"] += 1
                counts["cipher_bytes"] += size
                check_c_free(args, free)
                answer = session.call({"cmd": "prune", "kind": kind, "keep": args.keep_generations})
                for old in answer.get("deleted", []):
                    if old in state.records:
                        state.record(dict(state.records[old], state="pruned"))
                    counts["meta_pruned"] += 1

        remote, tail = session.listing()
        report["remote_files"] = len(remote)
        report["remote_bytes"] = sum(r["s"] for r in remote.values())
        report["remote_stale_parts"] = tail.get("stale_parts")
        report["remote_bad_mode"] = sum(r["m"] != 0o600 for r in remote.values())
        free = session.call({"cmd": "hello"}).get("c_free")
        report["remote_c_free_gib_after"] = None if free is None else round(free / GIB, 1)
        counts["bodies_unsent"] = sum(state.records.get(n, {}).get("state") != "sent" for n in bodies)
        polite = True
    finally:
        state.sync()
        session.close(polite)

    if failures or unexpected or report["remote_bad_mode"]:
        return EXIT_MISMATCH
    return EXIT_STOPPED if stopped else EXIT_OK


# ---------------------------------------------------------------- 照合

def manifest_ok_sizes(root):
    sizes = {}
    with open(os.path.join(root, "manifest.jsonl"), "rb") as fh:
        for line in fh:
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if row.get("result") == "ok" and row.get("sha256"):
                sizes[row["sha256"]] = row.get("size_bytes")
    return sizes


def attempt_digests(root):
    found = set()
    with open(os.path.join(root, "logs", "attempts.jsonl"), "rb") as fh:
        for line in fh:
            try:
                value = json.loads(line).get("sha256")
            except (ValueError, AttributeError):
                continue
            if value:
                found.add(value)
    return found


def decrypt_one(session, args, name):
    """07PC の 1 件を受け取りながら復号する。平文はどこにも書かない。"""
    answer = session.call({"cmd": "get", "name": name})
    if not answer.get("ok"):
        raise ItemError("remote_" + str(answer.get("error")))
    age = subprocess.Popen([args.age, "-d", "-i", args.identity], stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                           stderr=subprocess.DEVNULL)
    plain = {"hash": hashlib.sha256(), "size": 0}

    def drain():
        for chunk in iter(lambda: age.stdout.read(CHUNK), b""):
            plain["hash"].update(chunk)
            plain["size"] += len(chunk)

    thread = threading.Thread(target=drain, daemon=True)
    thread.start()
    cipher = hashlib.sha256()
    size = 0
    broken = False
    try:
        for chunk in session.read_frames():
            cipher.update(chunk)
            size += len(chunk)
            if not broken:
                try:
                    age.stdin.write(chunk)
                except (BrokenPipeError, ValueError):
                    broken = True  # age が先に終わった。残りは読み捨てて接続を保つ
        try:
            age.stdin.close()
        except (BrokenPipeError, ValueError):
            broken = True
        rc = age.wait()
        thread.join()
    finally:
        if age.poll() is None:
            age.kill()
            age.wait()
        thread.join(timeout=10)
        age.stdout.close()
    return {"cipher_sha256": cipher.hexdigest(), "cipher_size": size, "age_rc": rc,
            "plain_sha256": plain["hash"].hexdigest(), "plain_size": plain["size"]}


def run_verify(args, state, report):
    if not shutil.which(args.age):
        raise CopyError("age_missing", EXIT_USAGE)
    if not os.path.isfile(args.identity):
        raise CopyError("identity_missing", EXIT_USAGE)
    sent = {n: r for n, r in state.records.items() if r.get("state") == "sent"}
    if not sent:
        raise CopyError("nothing_sent", EXIT_MISMATCH)
    ok_sizes = manifest_ok_sizes(args.root)
    in_attempts = attempt_digests(args.root)
    bodies = sorted(n for n in sent if not n.startswith("meta/"))
    rng = random.Random(args.seed) if args.seed is not None else random.SystemRandom()
    largest = sorted(bodies, key=lambda n: (-sent[n]["plain_size"], n))[:args.largest]
    others = [n for n in bodies if n not in set(largest)]
    sample = rng.sample(others, min(args.random, len(others)))
    metas = [r["name"] for r in (state.latest_meta(k) for k, _ in META) if r]

    failures = report["failures"]

    def fail(name, category):
        failures[category] = failures.get(category, 0) + 1
        state.failure(name, category)

    counts = report["counts"]
    counts.update(records=len(sent), listed=0, hashed=0, decrypted_ok=0, decrypted_bytes=0,
                  sample_random=len(sample), sample_largest=len(largest), sample_meta=len(metas),
                  blob_matches_manifest=0, blob_not_in_manifest=0, quarantine_in_attempts=0,
                  quarantine_not_in_attempts=0, meta_matches_local_prefix=0)
    session = Session(args, state)
    polite = False
    try:
        session.call({"cmd": "hello"})
        remote, tail = session.listing(with_hash=args.full_hash)
        report["remote_files"] = len(remote)
        report["remote_bytes"] = sum(r["s"] for r in remote.values())
        report["remote_stale_parts"] = tail.get("stale_parts")
        counts["remote_unrecorded"] = len(set(remote) - set(sent))
        if counts["remote_unrecorded"]:
            for name in sorted(set(remote) - set(sent)):
                fail(name, "remote_unrecorded")
        for name, rec in sorted(sent.items()):
            row = remote.get(name)
            if row is None:
                fail(name, "remote_missing")
                continue
            counts["listed"] += 1
            if row["s"] != rec["cipher_size"]:
                fail(name, "remote_size_mismatch")
            if row["m"] != 0o600:
                fail(name, "remote_bad_mode")
            if args.full_hash:
                if row["h"] == rec["cipher_sha256"]:
                    counts["hashed"] += 1
                else:
                    fail(name, "remote_sha_mismatch")
        for name in largest + sample + metas:
            if name not in remote:
                continue
            rec = sent[name]
            try:
                got = decrypt_one(session, args, name)
            except ItemError as e:
                fail(name, str(e))
                continue
            if got["cipher_sha256"] != rec["cipher_sha256"] or got["cipher_size"] != rec["cipher_size"]:
                fail(name, "cipher_mismatch")
                continue
            if got["age_rc"] != 0:
                fail(name, "decrypt_failed")
                continue
            if got["plain_sha256"] != rec["plain_sha256"] or got["plain_size"] != rec["plain_size"]:
                fail(name, "plain_mismatch")
                continue
            leaf = name.rsplit("/", 1)[1][:-4]
            if name.startswith("blobs/"):
                if got["plain_sha256"] != leaf:
                    fail(name, "plain_mismatch")
                    continue
                if leaf not in ok_sizes:
                    counts["blob_not_in_manifest"] += 1
                elif ok_sizes[leaf] != got["plain_size"]:
                    fail(name, "manifest_mismatch")
                    continue
                else:
                    counts["blob_matches_manifest"] += 1
            elif name.startswith("quarantine/"):
                if got["plain_sha256"] != leaf:
                    fail(name, "plain_mismatch")
                    continue
                counts["quarantine_in_attempts" if leaf in in_attempts else "quarantine_not_in_attempts"] += 1
            else:
                kind = leaf.split(".", 1)[0]
                local = os.path.join(args.root, dict(META)[kind])
                if prefix_digests(local, [got["plain_size"]])[got["plain_size"]] != got["plain_sha256"]:
                    fail(name, "meta_differs_from_local")
                    continue
                counts["meta_matches_local_prefix"] += 1
            counts["decrypted_ok"] += 1
            counts["decrypted_bytes"] += got["plain_size"]
        polite = True
    finally:
        session.close(polite)
    return EXIT_MISMATCH if failures else EXIT_OK


# ---------------------------------------------------------------- 入口

def check_encrypt_tools(args):
    if not shutil.which(args.age):
        raise CopyError("age_missing", EXIT_USAGE)
    try:
        with open(args.recipient, encoding="utf-8") as fh:
            lines = [ln.strip() for ln in fh]
    except OSError:
        raise CopyError("recipient_unreadable", EXIT_USAGE)
    found = [ln for ln in lines if ln and not ln.startswith("#")]
    if not found or not all(RECIPIENT_RE.match(ln) for ln in found):
        raise CopyError("recipient_invalid", EXIT_USAGE)


def parse(argv):
    p = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    p.add_argument("command", choices=("plan", "send", "verify"))
    p.add_argument("--root", default="~/slack-attachments")
    p.add_argument("--state-dir", help="既定は <root>/interim-copy")
    p.add_argument("--ssh-host", default="slacklogger-wsl")
    p.add_argument("--remote-dir", default="/home/slackdev/attachment-copy-interim")
    p.add_argument("--recipient", default=KEY_DIR + "/recipient.pub")
    p.add_argument("--identity", default=KEY_DIR + "/slacklogger-backup.agekey", help="verify だけが使う")
    p.add_argument("--age", default="age")
    p.add_argument("--keep-generations", type=int, default=7)
    p.add_argument("--c-floor-gib", type=float, default=50.0, help="07PC の C の空きがこれを切ったら止める")
    p.add_argument("--limit-mbps", type=float, default=30.0, help="転送の上限（MB/s）。0 で無制限")
    p.add_argument("--refresh-unit", default="slack-attachment-db-refresh.service")
    p.add_argument("--lock-wait", type=float, default=7200.0)
    p.add_argument("--lock-poll", type=float, default=30.0)
    p.add_argument("--progress-seconds", type=float, default=60.0)
    p.add_argument("--random", type=int, default=20)
    p.add_argument("--largest", type=int, default=3)
    p.add_argument("--full-hash", action="store_true", help="07PC の全件の SHA-256 を取り直して照らす")
    p.add_argument("--seed", type=int, help=argparse.SUPPRESS)
    p.add_argument("--receiver-command", help=argparse.SUPPRESS)  # 試験用
    p.add_argument("--c-path", help=argparse.SUPPRESS)  # 試験用
    p.add_argument("--allow-unknown-c", action="store_true", help=argparse.SUPPRESS)  # 試験用
    args = p.parse_args(argv)
    for key in ("root", "recipient", "identity"):
        setattr(args, key, os.path.abspath(os.path.expanduser(getattr(args, key))))
    args.state_dir = os.path.abspath(os.path.expanduser(args.state_dir or os.path.join(args.root, "interim-copy")))
    if args.keep_generations < 2:
        p.error("--keep-generations は 2 以上")
    return args


def main(argv=None):
    args = parse(sys.argv[1:] if argv is None else argv)
    os.umask(0o077)
    if not os.path.isfile(os.path.join(args.root, "manifest.jsonl")):
        emit({"result": "failed", "category": "root_invalid"})
        return EXIT_USAGE
    state = State(args.state_dir)
    if args.command == "plan":
        bodies, unexpected = local_bodies(args.root)
        todo = [v for n, v in bodies.items() if state.records.get(n, {}).get("state") != "sent"]
        emit({"result": "plan", "local_bodies": len(bodies), "unexpected_names": unexpected,
              "to_send": len(todo), "to_send_bytes": sum(v[2] for v in todo),
              "meta_bytes": sum(os.path.getsize(os.path.join(args.root, rel)) for _, rel in META)})
        return EXIT_OK
    own = try_flock(os.path.join(state.dir, "lock"))
    if own is None:
        emit({"result": "failed", "category": "already_running"})
        return EXIT_BUSY
    filename = "status.json" if args.command == "send" else "verify-status.json"
    report = {"command": args.command, "result": "running", "started_at": stamp(), "counts": {}, "failures": {}}
    state.write_status(filename, report)
    started = time.monotonic()
    category = None
    try:
        code = (run_send if args.command == "send" else run_verify)(args, state, report)
    except CopyError as e:
        code, category = e.code, e.category
    except Exception as e:  # 生の内容は出さず、状態の場所（0600）に残す
        code, category = EXIT_FAILED, "unexpected_" + type(e).__name__
        with os.fdopen(os.open(os.path.join(state.dir, "error.log"), os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600),
                       "a", encoding="utf-8") as fh:
            fh.write(stamp() + "\n" + traceback.format_exc())
    finally:
        os.close(own)
    report.update(result={EXIT_OK: "ok", EXIT_MISMATCH: "mismatch", EXIT_STOPPED: "stopped"}.get(code, "failed"),
                  category=category, exit_code=code, finished_at=stamp(),
                  elapsed_s=round(time.monotonic() - started, 1))
    state.write_status(filename, report)
    emit(report)
    return code


if __name__ == "__main__":
    sys.exit(main())
