#!/usr/bin/env python3
"""interim_copy.py と interim_receiver.py の試験。合成データだけを使い、07PC には接続しない。

ssh の代わりに受け取り側を手元で直接起動し、age は偽物に差し替える（鍵は作らない）。
実行: python3 scripts/attachments/tests/test_interim_copy.py
"""
import fcntl
import hashlib
import json
import os
import re
import stat
import struct
import subprocess
import sys
import tempfile
import textwrap
import time
import unittest

HERE = os.path.dirname(os.path.abspath(__file__))
CODE = os.path.abspath(os.path.join(HERE, "..", "code"))
CLIENT = os.path.join(CODE, "interim_copy.py")
RECEIVER = os.path.join(CODE, "interim_receiver.py")
PY = sys.executable
sys.path.insert(0, CODE)
sys.dont_write_bytecode = True

import interim_copy as IC  # noqa: E402

# 認証つきの暗号の代わり: 反転した本文の後に平文の SHA-256 を付け、復号で照らす
FAKE_AGE = """\
#!%s
import fcntl, hashlib, os, sys
table = bytes(b ^ 0x5A for b in range(256))
src, dst = sys.stdin.buffer, sys.stdout.buffer
lock = os.environ.get("FAKE_LOCK_PROBE")
if lock:
    fd = os.open(lock, os.O_RDWR | os.O_CREAT)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB); state = "free"
    except BlockingIOError:
        state = "held"
    open(lock + ".probe", "a").write(state + "\\n")
    os.close(fd)
h = hashlib.sha256()
if "-d" in sys.argv:
    if src.read(8) != b"FAKEAGE1":
        sys.exit(1)
    tail = b""
    for chunk in iter(lambda: src.read(1 << 20), b""):
        data = tail + chunk
        body, tail = data[:-32], data[-32:]
        plain = body.translate(table); h.update(plain); dst.write(plain)
    sys.exit(0 if h.digest() == tail else 1)
dst.write(b"FAKEAGE1")
for chunk in iter(lambda: src.read(1 << 20), b""):
    h.update(chunk); dst.write(chunk.translate(table))
    if os.environ.get("FAKE_AGE_FAIL"):
        dst.flush(); sys.exit(1)
dst.write(h.digest())
""" % PY

# ssh の代わりの中継: 指定のバイト数で切る（cut）、受け取り側を強制終了する（kill）、1 バイトを壊す（flip）
RELAY = """\
import os, subprocess, sys, time
mode, limit = os.environ["RELAY_MODE"], int(os.environ["RELAY_AT"])
p = subprocess.Popen([sys.executable, "-I", %r, *sys.argv[1:]], stdin=subprocess.PIPE)
seen = 0
while True:
    data = os.read(0, 65536)
    if not data:
        break
    if mode == "flip" and seen <= limit < seen + len(data):
        b = bytearray(data); b[limit - seen] ^= 1; data = bytes(b)
    if mode in ("cut", "kill") and seen + len(data) >= limit:
        p.stdin.write(data[:limit - seen]); p.stdin.flush()
        if mode == "kill":
            time.sleep(0.5); p.kill()
        break
    p.stdin.write(data); p.stdin.flush()
    seen += len(data)
try:
    p.stdin.close()
except OSError:
    pass
p.wait()
sys.exit(0 if mode == "flip" else 1)
""" % RECEIVER


def sha(data):
    return hashlib.sha256(data).hexdigest()


class Base(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="interim-copy-test-")
        self.addCleanup(self.tmp.cleanup)
        t = self.tmp.name
        self.root = os.path.join(t, "attachments")
        self.remote = os.path.join(t, "attachment-copy-interim")
        self.state = os.path.join(self.root, "interim-copy")
        for d in ("blobs", "quarantine", "logs", "control"):
            os.makedirs(os.path.join(self.root, d))
        self.age = os.path.join(t, "fake-age")
        with open(self.age, "w") as fh:
            fh.write(FAKE_AGE)
        os.chmod(self.age, 0o700)
        self.relay = os.path.join(t, "relay.py")
        with open(self.relay, "w") as fh:
            fh.write(RELAY)
        self.recipient = os.path.join(t, "recipient.pub")
        with open(self.recipient, "w") as fh:
            fh.write("age1" + "q" * 58 + "\n")
        self.identity = os.path.join(t, "identity")
        with open(self.identity, "w") as fh:
            fh.write("not-a-key\n")
        open(os.path.join(self.root, "manifest.jsonl"), "w").close()
        open(os.path.join(self.root, "logs", "attempts.jsonl"), "w").close()

    # ---- 合成データ
    def add_blob(self, data):
        digest = sha(data)
        path = os.path.join(self.root, "blobs", digest[:2], digest)
        os.makedirs(os.path.dirname(path), exist_ok=True)
        with open(path, "wb") as fh:
            fh.write(data)
        self.append("manifest.jsonl", {"result": "ok", "sha256": digest, "size_bytes": len(data)})
        return "blobs/%s/%s.age" % (digest[:2], digest)

    def add_quarantine(self, data):
        digest = sha(data)
        with open(os.path.join(self.root, "quarantine", digest), "wb") as fh:
            fh.write(data)
        self.append("logs/attempts.jsonl", {"outcome": "quarantined", "sha256": digest})
        return "quarantine/%s.age" % digest

    def append(self, rel, row):
        with open(os.path.join(self.root, rel), "a") as fh:
            fh.write(json.dumps(row) + "\n")

    def dataset(self):
        return [self.add_blob(os.urandom(3 * (1 << 20) + 17)), self.add_blob(b"synthetic text\n"),
                self.add_blob(b""), self.add_quarantine(os.urandom(5000))]

    # ---- 実行
    def run_tool(self, command, *extra, env=None, relay=None, c_path="/", allow_unknown=False):
        receiver = [PY, "-I", self.relay if relay else RECEIVER]
        argv = [PY, "-B", CLIENT, command, "--root", self.root, "--remote-dir", self.remote, "--age", self.age,
                "--recipient", self.recipient, "--identity", self.identity, "--refresh-unit", "",
                "--lock-wait", "0.5", "--lock-poll", "0.1", "--limit-mbps", "0", "--c-floor-gib", "0",
                "--receiver-command", json.dumps(receiver), "--c-path", c_path, *extra]
        if allow_unknown:
            argv.append("--allow-unknown-c")
        environ = dict(os.environ, **(env or {}))
        if relay:
            environ.update(RELAY_MODE=relay[0], RELAY_AT=str(relay[1]))
        r = subprocess.run(argv, capture_output=True, text=True, env=environ, timeout=120)
        self.assertNotRegex(r.stdout, r"[0-9a-f]{40}", "標準出力に名前が出ている")
        self.assertEqual(r.stderr, "")
        return r.returncode, json.loads(r.stdout.strip().splitlines()[-1])

    def remote_files(self):
        found = {}
        for dirpath, _, files in os.walk(self.remote):
            for fn in files:
                p = os.path.join(dirpath, fn)
                found[os.path.relpath(p, self.remote)] = p
        return found

    def published(self):
        return {n for n in self.remote_files() if not n.endswith(".part")}

    def parts(self):
        return {n for n in self.remote_files() if n.endswith(".part")}

    def identity_of(self, name):
        st = os.stat(os.path.join(self.remote, name))
        return st.st_ino, st.st_mtime_ns, st.st_size

    def records(self):
        return IC.State(self.state).records

    def rewrite_records(self, keep):
        path = os.path.join(self.state, "sent.jsonl")
        with open(path) as fh:
            rows = [json.loads(x) for x in fh]
        with open(path, "w") as fh:
            for row in rows:
                row = keep(row)
                if row:
                    fh.write(json.dumps(row) + "\n")

    def flip(self, path, offset=20):
        with open(path, "r+b") as fh:
            fh.seek(offset)
            byte = fh.read(1)
            fh.seek(offset)
            fh.write(bytes([byte[0] ^ 1]))


class Send(Base):
    def test_send_encrypts_and_publishes_with_private_modes(self):
        names = self.dataset()
        before = {os.path.join(d, f) for d, _, fs in os.walk(self.root) for f in fs}
        code, rep = self.run_tool("send")
        self.assertEqual((code, rep["result"]), (0, "ok"), rep)
        self.assertEqual((rep["counts"]["bodies_sent"], rep["counts"]["meta_sent"], rep["counts"]["bodies_unsent"]), (4, 2, 0))
        published = self.published()
        self.assertTrue(set(names) <= published)
        self.assertEqual(len(published), 6)
        for name, path in self.remote_files().items():
            self.assertEqual(stat.S_IMODE(os.stat(path).st_mode), 0o600, name)
        for d, _, _ in os.walk(self.remote):
            self.assertEqual(stat.S_IMODE(os.stat(d).st_mode), 0o700)
        with open(os.path.join(self.remote, names[1]), "rb") as fh:
            self.assertNotIn(b"synthetic text", fh.read())
        # 手元に暗号文のファイルを作らない
        added = {os.path.join(d, f) for d, _, fs in os.walk(self.root) for f in fs} - before
        self.assertEqual(sorted(os.path.relpath(p, self.root) for p in added),
                         ["control/fetcher.lock", "interim-copy/lock", "interim-copy/sent.jsonl",
                          "interim-copy/ssh-stderr.log", "interim-copy/status.json"])

    def test_rerun_does_not_overwrite_and_sends_only_new(self):
        self.dataset()
        self.assertEqual(self.run_tool("send")[0], 0)
        first = {n: self.identity_of(n) for n in self.published()}
        code, rep = self.run_tool("send")
        self.assertEqual(code, 0)
        self.assertEqual((rep["counts"]["bodies_sent"], rep["counts"]["meta_sent"], rep["counts"]["meta_unchanged"]), (0, 0, 2))
        self.assertEqual({n: self.identity_of(n) for n in self.published()}, first)
        time.sleep(1.1)  # 世代の名前は秒まで
        new = self.add_blob(b"new body")
        code, rep = self.run_tool("send")
        self.assertEqual((code, rep["counts"]["bodies_sent"], rep["counts"]["meta_sent"]), (0, 1, 1), rep)
        self.assertIn(new, self.published())
        self.assertEqual({n: self.identity_of(n) for n in first}, first)

    def test_unrecorded_remote_file_is_not_overwritten(self):
        name = self.add_blob(b"body")
        path = os.path.join(self.remote, name)
        for d in (self.remote, os.path.join(self.remote, "blobs"), os.path.dirname(path)):
            os.mkdir(d, 0o700)
        with open(path, "wb") as fh:
            fh.write(b"someone else")
        os.chmod(path, 0o600)
        code, rep = self.run_tool("send")
        self.assertEqual((code, rep["failures"]), (4, {"remote_exists_unrecorded": 1}), rep)
        with open(path, "rb") as fh:
            self.assertEqual(fh.read(), b"someone else")

    def test_truncated_transfer_publishes_nothing_and_next_run_completes(self):
        name = self.add_blob(os.urandom(4 << 20))
        code, rep = self.run_tool("send", relay=("cut", 2 << 20))
        self.assertEqual((code, rep["result"], rep["category"]), (1, "failed", "connection_lost"), rep)
        self.assertNotIn(name, self.published())
        self.assertEqual(self.parts(), set(), "切れた接続の一時ファイルは受け取り側が消す")
        self.assertNotIn(name, self.records())
        code, rep = self.run_tool("send")
        self.assertEqual(code, 0, rep)
        self.assertIn(name, self.published())

    def test_leftover_part_from_killed_receiver_is_ignored(self):
        name = self.add_blob(os.urandom(4 << 20))
        code, rep = self.run_tool("send", relay=("kill", 2 << 20))
        self.assertEqual(code, 1, rep)
        self.assertNotIn(name, self.published())
        stale = self.parts()
        self.assertEqual(len(stale), 1)
        code, rep = self.run_tool("send")
        self.assertEqual((code, rep["remote_stale_parts"]), (0, 1), rep)
        self.assertIn(name, self.published())
        self.assertEqual(self.parts(), stale, "前の回の一時ファイルは消さず、確定もしない")
        code, rep = self.run_tool("verify")
        self.assertEqual((code, rep["remote_stale_parts"]), (0, 1), rep)

    def test_corrupted_transfer_is_rejected(self):
        name = self.add_blob(os.urandom(4 << 20))
        code, rep = self.run_tool("send", relay=("flip", 2 << 20))
        self.assertEqual((code, rep["failures"]), (4, {"remote_transfer_mismatch": 1}), rep)
        self.assertNotIn(name, self.published())
        self.assertEqual(self.parts(), set())

    def test_local_corruption_fails_that_item_only(self):
        names = self.dataset()
        leaf = names[1].rsplit("/", 1)[1][:-4]
        with open(os.path.join(self.root, "blobs", leaf[:2], leaf), "wb") as fh:
            fh.write(b"synthetic TEXT\n")
        code, rep = self.run_tool("send")
        self.assertEqual((code, rep["failures"], rep["counts"]["bodies_sent"], rep["counts"]["bodies_unsent"]),
                         (4, {"local_mismatch": 1}, 3, 1), rep)
        self.assertNotIn(names[1], self.published())
        self.assertEqual(self.parts(), set())

    def test_age_failure_publishes_nothing(self):
        self.add_blob(os.urandom(2 << 20))
        code, rep = self.run_tool("send", env={"FAKE_AGE_FAIL": "1"})
        self.assertEqual(code, 4, rep)
        self.assertEqual(rep["failures"], {"encrypt_failed": 2})  # 本体と manifest（attempts は 0 バイト）
        self.assertEqual([n for n in self.published() if n.startswith("blobs/")], [])
        self.assertEqual(self.parts(), set())

    def test_crash_after_commit_is_adopted_without_resend(self):
        name = self.add_blob(b"body")
        self.assertEqual(self.run_tool("send")[0], 0)
        before = self.identity_of(name)
        self.rewrite_records(lambda r: None if r["name"] == name and r["state"] == "sent" else r)
        code, rep = self.run_tool("send")
        self.assertEqual((code, rep["counts"]["adopted"], rep["counts"]["bodies_sent"]), (0, 1, 0), rep)
        self.assertEqual(self.identity_of(name), before)

    def test_crash_before_commit_is_resent(self):
        name = self.add_blob(b"body")
        self.assertEqual(self.run_tool("send")[0], 0)
        self.rewrite_records(lambda r: None if r["name"] == name and r["state"] == "sent" else r)
        os.unlink(os.path.join(self.remote, name))
        code, rep = self.run_tool("send")
        self.assertEqual((code, rep["counts"]["adopted"], rep["counts"]["bodies_sent"]), (0, 0, 1), rep)

    def test_torn_state_line_is_ignored(self):
        self.add_blob(b"body")
        self.assertEqual(self.run_tool("send")[0], 0)
        with open(os.path.join(self.state, "sent.jsonl"), "a") as fh:
            fh.write('{"name": "blobs/')
        time.sleep(1.1)
        self.add_blob(b"more")
        self.assertEqual(self.run_tool("send")[0], 0)
        self.assertEqual(self.run_tool("verify")[0], 0)

    def test_remote_missing_is_resent_and_reported(self):
        name = self.add_blob(b"body")
        self.assertEqual(self.run_tool("send")[0], 0)
        os.unlink(os.path.join(self.remote, name))
        code, rep = self.run_tool("verify")
        self.assertEqual((code, rep["failures"]), (4, {"remote_missing": 1}), rep)
        code, rep = self.run_tool("send")
        self.assertEqual((code, rep["failures"], rep["counts"]["bodies_sent"]), (4, {"remote_missing": 1}, 1), rep)
        self.assertIn(name, self.published())
        self.assertEqual(self.run_tool("send")[0], 0)
        self.assertEqual(self.run_tool("verify")[0], 0)

    def test_remote_size_change_fails_and_is_left_alone(self):
        name = self.add_blob(b"body body body")
        self.assertEqual(self.run_tool("send")[0], 0)
        os.truncate(os.path.join(self.remote, name), 5)
        code, rep = self.run_tool("send")
        self.assertEqual((code, rep["failures"]), (4, {"remote_size_mismatch": 1}), rep)
        self.assertEqual(os.path.getsize(os.path.join(self.remote, name)), 5)

    def test_meta_generations_are_limited_and_only_meta_is_pruned(self):
        body = self.add_blob(b"body")
        seen = []
        for i in range(5):
            self.append("manifest.jsonl", {"n": i})
            code, rep = self.run_tool("send", "--keep-generations", "3")
            self.assertEqual(code, 0, rep)
            seen += sorted(n for n in self.published() if n.startswith("meta/manifest.") and n not in seen)
            time.sleep(1.1)
        kept = sorted(n for n in self.published() if n.startswith("meta/manifest."))
        self.assertEqual(kept, seen[-3:])
        self.assertEqual(len([n for n in self.published() if n.startswith("meta/attempts.")]), 1)
        self.assertIn(body, self.published())
        self.assertEqual(self.run_tool("verify")[0], 0)

    def test_rewritten_manifest_is_not_sent_and_old_generations_stay(self):
        self.add_blob(b"body")
        self.assertEqual(self.run_tool("send")[0], 0)
        old = {n for n in self.published() if n.startswith("meta/")}
        time.sleep(1.1)
        self.flip(os.path.join(self.root, "manifest.jsonl"), 3)
        self.append("manifest.jsonl", {"n": 1})
        code, rep = self.run_tool("send", "--keep-generations", "2")
        self.assertEqual((code, rep["failures"]), (4, {"meta_not_append_only": 1}), rep)
        self.assertEqual({n for n in self.published() if n.startswith("meta/")}, old)
        os.truncate(os.path.join(self.root, "manifest.jsonl"), 4)
        self.assertEqual(self.run_tool("send")[1]["failures"], {"meta_not_append_only": 1})

    def test_fetch_lock_held_means_busy(self):
        self.add_blob(b"body")
        with open(os.path.join(self.root, "control", "fetcher.lock"), "a+") as fh:
            fcntl.flock(fh, fcntl.LOCK_EX)
            code, rep = self.run_tool("send")
        self.assertEqual((code, rep["category"]), (73, "fetch_busy"), rep)
        self.assertEqual(self.remote_files(), {})

    def test_fetch_lock_is_free_during_transfer(self):
        self.dataset()
        lock = os.path.join(self.root, "control", "fetcher.lock")
        self.assertEqual(self.run_tool("send", env={"FAKE_LOCK_PROBE": lock})[0], 0)
        with open(lock + ".probe") as fh:
            self.assertEqual(set(fh.read().split()), {"free"})

    def test_own_lock_prevents_two_runs(self):
        os.makedirs(self.state)
        with open(os.path.join(self.state, "lock"), "a+") as fh:
            fcntl.flock(fh, fcntl.LOCK_EX)
            code, rep = self.run_tool("send")
        self.assertEqual((code, rep["category"]), (73, "already_running"), rep)

    def test_stop_file_stops_between_items(self):
        self.dataset()
        os.makedirs(self.state)
        open(os.path.join(self.state, "STOP"), "w").close()
        code, rep = self.run_tool("send")
        self.assertEqual((code, rep["result"], rep["counts"]["bodies_sent"], rep["counts"]["meta_sent"]),
                         (5, "stopped", 0, 0), rep)

    def test_c_drive_floor_and_unknown(self):
        self.add_blob(b"body")
        code, rep = self.run_tool("send", "--c-floor-gib", "100000000")
        self.assertEqual((code, rep["category"]), (1, "c_free_below_floor"), rep)
        code, rep = self.run_tool("send", c_path=self.tmp.name)
        self.assertEqual((code, rep["category"]), (1, "c_free_unknown"), rep)
        self.assertEqual(self.published(), set())

    def test_open_remote_directory_is_refused(self):
        self.add_blob(b"body")
        os.mkdir(self.remote)
        os.chmod(self.remote, 0o755)
        code, rep = self.run_tool("send")
        self.assertEqual((code, rep["category"]), (1, "receiver_dir_not_private"), rep)
        self.assertEqual(self.remote_files(), {})

    def test_unexpected_local_name_is_reported(self):
        self.add_blob(b"body")
        open(os.path.join(self.root, "quarantine", "note.txt"), "w").close()
        code, rep = self.run_tool("send")
        self.assertEqual((code, rep["counts"]["local_unexpected_names"], rep["counts"]["bodies_sent"]), (4, 1, 1), rep)

    def test_bad_recipient_stops_before_connecting(self):
        self.add_blob(b"body")
        with open(self.recipient, "w") as fh:
            fh.write("AGE-SECRET-KEY-SYNTHETIC\n")
        code, rep = self.run_tool("send")
        self.assertEqual((code, rep["category"]), (2, "recipient_invalid"), rep)
        self.assertEqual(self.remote_files(), {})


class Verify(Base):
    def sent(self):
        names = self.dataset()
        self.assertEqual(self.run_tool("send")[0], 0)
        return names

    def test_all_samples_match(self):
        self.sent()
        code, rep = self.run_tool("verify", "--full-hash")
        self.assertEqual((code, rep["result"], rep["failures"]), (0, "ok", {}), rep)
        c = rep["counts"]
        self.assertEqual((c["records"], c["listed"], c["hashed"], c["decrypted_ok"], c["blob_matches_manifest"],
                          c["quarantine_in_attempts"], c["meta_matches_local_prefix"]), (6, 6, 6, 6, 3, 1, 2), c)

    def test_sample_size(self):
        self.sent()
        code, rep = self.run_tool("verify", "--random", "1", "--largest", "1")
        self.assertEqual((code, rep["counts"]["decrypted_ok"]), (0, 4), rep)

    def test_broken_ciphertext_is_detected_by_digest(self):
        names = self.sent()
        self.flip(os.path.join(self.remote, names[0]), 1000)
        code, rep = self.run_tool("verify")
        self.assertEqual((code, rep["failures"]), (4, {"cipher_mismatch": 1}), rep)
        code, rep = self.run_tool("verify", "--full-hash", "--random", "0", "--largest", "0")
        self.assertEqual((code, rep["failures"]), (4, {"remote_sha_mismatch": 1}), rep)

    def test_broken_ciphertext_fails_decryption_even_if_record_agrees(self):
        names = self.sent()
        path = os.path.join(self.remote, names[0])
        self.flip(path, 1000)
        with open(path, "rb") as fh:
            digest = sha(fh.read())
        self.rewrite_records(lambda r: dict(r, cipher_sha256=digest) if r["name"] == names[0] else r)
        code, rep = self.run_tool("verify")
        self.assertEqual((code, rep["failures"]), (4, {"decrypt_failed": 1}), rep)

    def test_early_decrypt_exit_keeps_the_session_usable(self):
        names = self.sent()
        path = os.path.join(self.remote, names[0])
        self.flip(path, 0)  # 偽の age は先頭が違うと読み切らずに終わる
        with open(path, "rb") as fh:
            digest = sha(fh.read())
        self.rewrite_records(lambda r: dict(r, cipher_sha256=digest) if r["name"] == names[0] else r)
        code, rep = self.run_tool("verify")
        self.assertEqual((code, rep["failures"], rep["counts"]["decrypted_ok"]), (4, {"decrypt_failed": 1}, 5), rep)

    def test_plain_digest_mismatch_fails(self):
        names = self.sent()
        self.rewrite_records(lambda r: dict(r, plain_sha256="0" * 64) if r["name"] == names[1] else r)
        code, rep = self.run_tool("verify")
        self.assertEqual((code, rep["failures"]), (4, {"plain_mismatch": 1}), rep)

    def test_manifest_size_mismatch_fails(self):
        names = self.sent()
        leaf = names[1].rsplit("/", 1)[1][:-4]
        self.append("manifest.jsonl", {"result": "ok", "sha256": leaf, "size_bytes": 1})
        code, rep = self.run_tool("verify")
        self.assertEqual((code, rep["failures"]), (4, {"manifest_mismatch": 1}), rep)

    def test_unrecorded_remote_file_fails(self):
        self.sent()
        extra = os.path.join(self.remote, "quarantine", "f" * 64 + ".age")
        with open(extra, "wb") as fh:
            fh.write(b"x")
        os.chmod(extra, 0o600)
        code, rep = self.run_tool("verify")
        self.assertEqual((code, rep["failures"]), (4, {"remote_unrecorded": 1}), rep)


class Receiver(Base):
    def talk(self, root, *messages):
        data = b"".join((json.dumps(m) + "\n").encode() for m in messages)
        r = subprocess.run([PY, "-I", RECEIVER, root, "/"], input=data, capture_output=True, timeout=60)
        return r.returncode, [json.loads(x) for x in r.stdout.splitlines()]

    def test_names_outside_the_layout_are_refused(self):
        for bad in ("../x", "/etc/passwd", "blobs/aa/" + "b" * 64 + ".age", "meta/other.20260101T000000Z.jsonl.age",
                    "quarantine/" + "a" * 64, "blobs/aa/../../x"):
            for cmd in ("stat", "get", "put"):
                code, out = self.talk(self.remote, {"cmd": "hello"}, {"cmd": cmd, "name": bad})
                self.assertEqual((code, out[-1]["error"]), (1, "bad_name"), (bad, cmd))

    def test_root_under_srv_and_relative_root_are_refused(self):
        for root in ("/srv/slacklogger/x", "relative", self.remote + "/"):
            code, out = self.talk(root, {"cmd": "hello"})
            self.assertEqual((code, out[-1]["error"]), (1, "root_not_allowed"), root)

    def test_pending_temp_is_removed_when_input_ends_before_commit(self):
        name = "quarantine/" + "a" * 64 + ".age"
        body = b"ciphertext"
        data = ((json.dumps({"cmd": "hello"}) + "\n" + json.dumps({"cmd": "put", "name": name}) + "\n").encode()
                + struct.pack(">I", len(body)) + body + struct.pack(">I", 0)
                + (json.dumps({"size": len(body), "sha256": sha(body)}) + "\n").encode())
        r = subprocess.run([PY, "-I", RECEIVER, self.remote, "/"], input=data, capture_output=True, timeout=60)
        self.assertTrue(json.loads(r.stdout.splitlines()[-1])["ok"])
        self.assertEqual(self.remote_files(), {})

    def test_receiver_never_replaces_a_published_name(self):
        name = "quarantine/" + "a" * 64 + ".age"
        path = os.path.join(self.remote, name)
        p = subprocess.Popen([PY, "-I", RECEIVER, self.remote, "/"], stdin=subprocess.PIPE, stdout=subprocess.PIPE)
        self.addCleanup(p.stdout.close)

        def say(obj):
            p.stdin.write((json.dumps(obj) + "\n").encode())
            p.stdin.flush()

        def ask(obj):
            say(obj)
            return json.loads(p.stdout.readline())

        def put(body):
            say({"cmd": "put", "name": name})
            p.stdin.write(struct.pack(">I", len(body)) + body + struct.pack(">I", 0))
            return ask({"size": len(body), "sha256": sha(body)})

        self.assertTrue(ask({"cmd": "hello"})["ok"])
        self.assertTrue(put(b"mine")["ok"])
        with open(path, "wb") as fh:  # 受け取りと確定の間に同じ名前ができた
            fh.write(b"first")
        self.assertEqual(ask({"cmd": "commit"}), {"ok": False, "error": "exists"})
        self.assertEqual(self.parts(), set())
        self.assertEqual(put(b"second"), {"ok": False, "error": "exists"})
        with open(path, "rb") as fh:
            self.assertEqual(fh.read(), b"first")
        self.assertTrue(ask({"cmd": "bye"})["ok"])
        p.stdin.close()
        self.assertEqual(p.wait(timeout=30), 0)

    def test_ssh_command_bootstraps_the_receiver_through_a_shell(self):
        args = IC.parse(["send", "--root", self.root, "--remote-dir", self.remote])
        cmd = IC.remote_command(args)
        self.assertEqual(cmd[0], "ssh")
        self.assertEqual(cmd[-2], "slacklogger-wsl")
        line = cmd[-1].replace("nice -n 10 python3", "exec " + PY, 1)
        data = (json.dumps({"cmd": "hello"}) + "\n" + json.dumps({"cmd": "bye"}) + "\n").encode()
        r = subprocess.run(["sh", "-c", line], input=data, capture_output=True, timeout=60)
        out = [json.loads(x) for x in r.stdout.splitlines()]
        self.assertEqual((r.returncode, [o["ok"] for o in out]), (0, [True, True]), r.stderr)
        self.assertTrue(os.path.isdir(os.path.join(self.remote, "meta")))


if __name__ == "__main__":
    unittest.main()
