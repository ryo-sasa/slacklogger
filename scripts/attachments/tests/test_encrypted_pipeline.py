"""Tests for scripts/attachments/encrypted with synthetic data and keys.

Needs `age`, `age-keygen` and `rsync` in PATH. A missing tool is an error, not
a skip.
"""

import contextlib
import fcntl
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time
import unittest
import uuid

HERE = Path(__file__).resolve().parents[1] / "encrypted"
ROOT = Path(__file__).resolve().parents[3]
UNITS = ROOT / "deploy" / "nixos"


def load(name):
    spec = importlib.util.spec_from_file_location(name, HERE / (name + ".py"))
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


ENCRYPT = load("encrypt_for_import")
VERIFY = load("verify_copy")
# A local stand-in for ssh: drop the options and the host, run the rest.
# A stand-in for slacklogger-attachments on 07PC. `import` stores the listed
# ciphertexts that arrived, and like the real one only reads the stored file of
# an object already in the ledger. `list` prints that ledger.
IMPORTER = """#!/usr/bin/env python3
import hashlib, json, os, pathlib, shutil, sys
base = pathlib.Path(os.environ["FAKE_07PC"])
ledger_path = base / "ledger.json"
ledger = json.loads(ledger_path.read_text()) if ledger_path.exists() else {}
command = sys.argv[1]
if command == "list":
    if os.environ.get("LIST_EXIT"):
        print("synthetic-host: list failed", file=sys.stderr)
        raise SystemExit(int(os.environ["LIST_EXIT"]))
    print(json.dumps({"schema": "slacklogger-attachment-list/1", "objects": len(ledger)}))
    for row in ledger.values():
        print(json.dumps(row))
elif command == "prune-access-log":
    with open(os.environ["PRUNE_LOG"], "a") as handle:
        handle.write("prune\\n")
    raise SystemExit(int(pathlib.Path(os.environ["PRUNE_CODE"]).read_text()))
elif command == "import" and sys.argv[2] == "--source":
    source = pathlib.Path(sys.argv[3])
    with open(os.environ["LOG"], "a") as handle:
        handle.write("%d\\n" % len(list((source / "objects").rglob("*.age"))))
    print("attachments_database_unavailable", file=sys.stderr)
    print("synthetic-host: %s failed" % source, file=sys.stderr)
    code = int(pathlib.Path(os.environ["CODE"]).read_text())
    if code:
        raise SystemExit(code)
    failed = 0
    for line in (source / "import.jsonl").read_text().splitlines()[1:]:
        row = json.loads(line)
        if row.get("type") != "object":
            continue
        name = "%s/%s.age" % (row["object_ref"][:2], row["object_ref"])
        path = "%s/%s" % (os.environ["WORKSPACE"], name)
        stored = base / "store" / path
        if name not in ledger:
            arrived = source / "objects" / name
            if not arrived.is_file():
                failed += 1
                continue
            stored.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(arrived, stored)
        data = stored.read_bytes() if stored.is_file() else b""
        if hashlib.sha256(data).hexdigest() != row["object_sha256"]:
            failed += 1
            continue
        ledger[name] = {"path": path, "origin": row["origin"],
                        "slack_file_id": row["slack_file_id"], **{
                            key: row[key] for key in (
                                "content_bytes", "content_sha256",
                                "object_bytes", "object_sha256")}}
    ledger_path.write_text(json.dumps(ledger))
    raise SystemExit(3 if failed else 0)
else:
    raise SystemExit(9)
"""
LOCAL_SSH = (
    "#!/bin/sh\n"
    'while [ $# -gt 0 ]; do case $1 in -n) shift ;; -o) shift 2 ;; *) break ;; esac; done\n'
    'shift\n'
)


def sha(data):
    return hashlib.sha256(data).hexdigest()


def ciphertexts(root):
    """The ciphertext files below a directory, as {name: inode}."""
    return {path.name: path.stat().st_ino for path in root.rglob("*.age")}


def tree(root):
    return sorted(
        (path.relative_to(root).as_posix(), sha(path.read_bytes()), path.stat().st_mtime_ns)
        for path in root.rglob("*") if path.is_file()
    )


class SyntheticFetch:
    """A fetch directory in the shape fetcher.py leaves it."""

    def __init__(self, root):
        self.root = root
        for name in ("blobs", "quarantine", "logs"):
            (root / name).mkdir(parents=True)

    def blob(self, data):
        relative = "blobs/%s/%s" % (sha(data)[:2], sha(data))
        path = self.root / relative
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_bytes(data)
        return relative

    def append(self, name, row):
        path = self.root / name
        if path.exists():
            # The fetcher drops an incomplete last line before it appends.
            path.write_bytes(ENCRYPT.complete_lines(path.read_bytes()))
        with open(path, "a") as handle:
            handle.write(json.dumps(row) + "\n")

    def ok(self, file_id, data):
        self.append("manifest.jsonl", {
            "file_id": file_id, "result": "ok", "error_kind": None,
            "sha256": sha(data), "blob_path": self.blob(data),
        })

    def other(self, file_id, result, kind):
        self.append("manifest.jsonl", {
            "file_id": file_id, "result": result, "error_kind": kind,
            "sha256": None, "blob_path": None,
        })

    def quarantine(self, data, file_id=None):
        (self.root / "quarantine" / sha(data)).write_bytes(data)
        if file_id is not None:
            self.append("logs/attempts.jsonl", {
                "file_id": file_id, "sha256": sha(data),
                "body": {"store": "quarantine", "reason": "stored"},
            })


class Pipeline(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        for tool in ("age", "age-keygen", "rsync"):
            if shutil.which(tool) is None:
                raise RuntimeError("required tool is missing: " + tool)

    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        self.base = Path(self.temporary.name).resolve()
        self.source = self.base / "fetch"
        self.fetch = SyntheticFetch(self.source)
        self.out = self.base / "encrypted"
        self.keys = {name: self.keypair(name) for name in ("service", "recovery", "other")}
        self.contents = {
            "old": b"synthetic old version", "new": b"synthetic new version",
            "single": os.urandom(200_000), "page": b"<html>synthetic</html>",
            "loose": b"synthetic loose body", "orphan": b"synthetic orphan blob",
        }
        c = self.contents
        self.fetch.ok("F1", c["old"])
        self.fetch.ok("F1", c["new"])
        self.fetch.ok("F2", c["single"])
        for file_id, result, kind in [
            ("F3", "failed", "http_404"), ("F4", "failed", "network_error:synthetic"),
            ("F5", "quarantined", "html_page"), ("F6", "skipped", "no_url"),
            ("F7", "failed", "too_large_declared"), ("F8", "failed", "non_slack_host"),
            ("F9", "failed", "http_403"), ("F10", "failed", "http_429"),
            ("F11", "failed", "http_401"), ("F12", "quarantined", "size_mismatch"),
            ("F13", "failed", "empty_body"),
        ]:
            self.fetch.other(file_id, result, kind)
        self.fetch.quarantine(c["page"], "F5")
        self.fetch.quarantine(c["loose"])
        self.fetch.blob(c["orphan"])
        (self.source / "blobs" / "partial.part").write_bytes(b"partial")
        self.fetch.append("failures.jsonl", {"file_id": "F3"})
        # The fetcher may be appending while this runs.
        with open(self.source / "manifest.jsonl", "a") as handle:
            handle.write('{"file_id": "F99", "resu')

    def keypair(self, name):
        identity = self.base / (name + ".identity")
        subprocess.run(["age-keygen", "-o", str(identity)], check=True,
                       stderr=subprocess.DEVNULL)
        public = subprocess.run(["age-keygen", "-y", str(identity)], check=True,
                                capture_output=True).stdout
        recipient = self.base / (name + ".recipient")
        recipient.write_bytes(public)
        return {"identity": identity, "recipient": recipient}

    def encrypt(self, **changes):
        options = {
            "source": self.source, "out": self.out,
            "service-recipient": self.keys["service"]["recipient"],
            "recovery-recipient": self.keys["recovery"]["recipient"],
            "key-version": "k22-attach-v1",
        }
        options.update({key.replace("_", "-"): value for key, value in changes.items()})
        arguments = [part for key, value in options.items() for part in ("--" + key, str(value))]
        output, errors = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(output), contextlib.redirect_stderr(errors):
            code = ENCRYPT.main(arguments)
        return code, output.getvalue() + errors.getvalue()

    def tool(self, name, text):
        directory = self.base / "tools"
        directory.mkdir(exist_ok=True)
        (directory / name).write_text(text)
        (directory / name).chmod(0o700)
        return directory / name

    def listing(self):
        header, *lines = [
            json.loads(line) for line in (self.out / "import.jsonl").read_text().splitlines()
        ]
        objects = [line for line in lines if line["type"] == "object"]
        unavailable = {
            line["slack_file_id"]: line["reason"]
            for line in lines if line["type"] == "unavailable"
        }
        return header, objects, unavailable

    def object_path(self, row):
        return self.out / "objects" / row["object_ref"][:2] / (row["object_ref"] + ".age")

    def decrypted(self, row, key):
        return subprocess.run(
            ["age", "-d", "-i", str(self.keys[key]["identity"]), str(self.object_path(row))],
            capture_output=True,
        )

    def test_everything_is_encrypted_for_both_keys_and_listed(self):
        before = tree(self.source)
        code, output = self.encrypt()
        self.assertEqual(code, 0, output)
        self.assertEqual(
            output,
            "encrypt: current=2 superseded=1 quarantine=3 quarantine_files=2 "
            "quarantine_unmapped=1 records=3 records_age_days=0 new=9 reused=0 "
            "unavailable=8 pending=3 errors=0 result=pass\n",
        )
        # Counts only: no file ID or digest.
        self.assertNotIn(sha(self.contents["new"]), output)
        self.assertEqual(tree(self.source), before, "the fetch directory is read only")
        header, objects, unavailable = self.listing()
        self.assertEqual(
            header,
            {"schema": "slacklogger-attachment-import/1", "key_version": "k22-attach-v1",
             "ok_file_ids": 2, "objects": 9, "unavailable": 8},
        )
        self.assertEqual(unavailable, {
            "F3": "not_found", "F5": "html_page", "F6": "no_url", "F7": "too_large",
            "F8": "non_slack_host", "F9": "other", "F12": "size_mismatch",
            "F13": "empty_body",
        })
        found = sorted((row["origin"], row["slack_file_id"] or "") for row in objects)
        self.assertEqual(found, [
            ("fetched", "F1"), ("fetched", "F2"), ("manifest", ""), ("manifest", ""),
            ("manifest", ""), ("quarantine", ""), ("quarantine", ""), ("quarantine", "F5"),
            ("superseded", "F1"),
        ])
        contents = set()
        for row in objects:
            for key in ("service", "recovery"):
                result = self.decrypted(row, key)
                self.assertEqual(result.returncode, 0)
                self.assertEqual(sha(result.stdout), row["content_sha256"])
                self.assertEqual(len(result.stdout), row["content_bytes"])
            contents.add(result.stdout)
            data = self.object_path(row).read_bytes()
            self.assertEqual((sha(data), len(data)), (row["object_sha256"], row["object_bytes"]))
            self.assertNotEqual(self.decrypted(row, "other").returncode, 0)
            self.assertEqual(self.object_path(row).stat().st_mode & 0o777, 0o600)
        self.assertTrue(set(self.contents.values()) <= contents)
        self.assertEqual((self.out / "import.jsonl").stat().st_mode & 0o777, 0o600)
        self.assertEqual((self.out / "receipts.jsonl").stat().st_mode & 0o777, 0o600)

        # Running again keeps names and ciphertext.
        first = (self.out / "import.jsonl").read_bytes()
        code, output = self.encrypt()
        self.assertEqual(code, 0, output)
        self.assertIn("new=0 reused=9 ", output)
        self.assertEqual((self.out / "import.jsonl").read_bytes(), first)

        # Only new content is encrypted. The record files changed too, but
        # their last copies stay listed until they are a week old.
        self.fetch.ok("F14", b"synthetic later file")
        code, output = self.encrypt()
        self.assertEqual(code, 0, output)
        self.assertIn("new=1 reused=9 ", output)

    def test_the_record_files_are_stored_weekly_or_on_request(self):
        def records():
            return {row["content_sha256"] for row in self.listing()[1]
                    if row["origin"] == "manifest"}

        def current_manifest():
            return sha(ENCRYPT.complete_lines((self.source / "manifest.jsonl").read_bytes()))

        def age_stored(days):
            path = self.out / "records-stored.json"
            state = json.loads(path.read_text())
            state["stored_at"] = time.time() - days * 86400
            path.write_text(json.dumps(state))

        def run(expected, **changes):
            code, output = self.encrypt(**changes)
            self.assertEqual(code, 0, output)
            self.assertIn(expected, output)

        run(" records=3 records_age_days=0 new=9 reused=0 ")
        first = records()
        self.assertEqual((self.out / "records-stored.json").stat().st_mode & 0o777, 0o600)
        self.fetch.ok("F60", b"synthetic next day")
        age_stored(6)
        run(" records=3 records_age_days=6 new=1 reused=9 ")
        self.assertEqual(records(), first)
        self.assertNotIn(current_manifest(), records())
        # A week later only the changed record file adds a ciphertext.
        age_stored(6.6)
        run(" records=3 records_age_days=0 new=1 reused=9 ")
        self.assertIn(current_manifest(), records())
        self.assertEqual(len(records() - first), 1)
        self.fetch.ok("F61", b"synthetic before a deletion")
        run(" records=3 records_age_days=0 new=1 reused=10 ")
        self.assertNotIn(current_manifest(), records())
        run(" records=3 records_age_days=0 new=1 reused=10 ", records="now")
        self.assertIn(current_manifest(), records())
        # An unreadable state makes them due; a damaged earlier copy stops.
        (self.out / "records-stored.json").write_text("{")
        self.fetch.ok("F62", b"synthetic after a damaged state")
        run(" records_age_days=0 new=2 reused=10 ")
        row = next(row for row in self.listing()[1] if row["origin"] == "manifest")
        with open(self.object_path(row), "ab") as handle:
            handle.write(b"x")
        code, output = self.encrypt()
        self.assertEqual(code, 3, output)
        self.assertIn("ciphertext_damaged=1", output)
        self.assertFalse((self.out / "import.jsonl").exists())

    def test_a_later_result_never_drops_a_kept_body(self):
        # A refetch of a quarantined file can end in 404. The latest row no
        # longer says quarantined, but the body is still here.
        kept = b"synthetic body kept before a refetch"
        self.fetch.other("F40", "quarantined", "size_mismatch")
        self.fetch.quarantine(kept, "F40")
        self.fetch.other("F40", "failed", "http_404")
        # A file skipped without a URL can be fetched by a later run.
        self.fetch.ok("F6", b"synthetic fetched after a skip")
        code, output = self.encrypt()
        self.assertEqual(code, 0, output)
        self.assertIn(" quarantine_files=3 quarantine_unmapped=1 ", output)
        _, objects, unavailable = self.listing()
        stored = {
            (row["slack_file_id"], row["origin"], row["content_sha256"]) for row in objects
        }
        self.assertIn(("F40", "quarantine", sha(kept)), stored)
        self.assertEqual(unavailable["F40"], "not_found")
        self.assertIn(("F6", "fetched", sha(b"synthetic fetched after a skip")), stored)
        self.assertNotIn("F6", unavailable)

    def test_a_version_replaced_after_the_plaintext_deletion_does_not_stop_the_run(self):
        old, new = b"synthetic before the deletion", b"synthetic after the change"
        self.fetch.ok("F60", old)
        copy = self.base / "copy"
        self.assertEqual(self.encrypt(copy=copy)[0], 0)
        first = next(row for row in self.listing()[1] if row["content_sha256"] == sha(old))
        # The plaintext is deleted, and the daily fetch later stores a changed version.
        shutil.rmtree(self.source / "blobs")
        shutil.rmtree(self.source / "quarantine")
        self.fetch.ok("F60", new)
        # While the ciphertext is only in the output, nothing says that 07PC has it.
        code, output = self.encrypt(copy=copy)
        self.assertEqual(code, 3, output)
        self.assertIn("encrypt: source_missing=1\n", output)
        # It reaches the local copy only after 07PC has stored it.
        moved = (copy / "11111111-1111-4111-8111-111111111111" / first["object_ref"][:2]
                 / (first["object_ref"] + ".age"))
        moved.parent.mkdir(parents=True)
        os.rename(self.object_path(first), moved)
        # The new version was encrypted by the failed run. Every later run passes.
        for _ in range(2):
            code, output = self.encrypt(copy=copy)
            self.assertEqual(code, 0, output)
            self.assertIn(" new=0 ", output)
            self.assertIn("encrypt: replaced_after_deletion=1\n", output)
            listed = [(row["origin"], row["content_sha256"]) for row in self.listing()[1]
                      if row["slack_file_id"] == "F60"]
            self.assertEqual(listed, [("fetched", sha(new))])
        # A damaged copy is not trusted.
        moved.write_bytes(b"synthetic damaged copy")
        code, output = self.encrypt(copy=copy)
        self.assertEqual(code, 3, output)
        self.assertIn("encrypt: source_missing=1\n", output)

    def test_missing_or_changed_content_writes_no_list(self):
        self.assertEqual(self.encrypt()[0], 0)
        self.fetch.ok("F20", b"synthetic broken")
        broken = self.source / "blobs" / sha(b"synthetic broken")[:2] / sha(b"synthetic broken")
        broken.write_bytes(b"synthetic broken, then changed")
        self.fetch.ok("F21", b"synthetic gone")
        (self.source / "blobs" / sha(b"synthetic gone")[:2] / sha(b"synthetic gone")).unlink()
        code, output = self.encrypt()
        self.assertEqual(code, 3, output)
        self.assertIn("errors=2 result=fail\n", output)
        self.assertIn("encrypt: source_mismatch=1 source_missing=1\n", output)
        self.assertFalse((self.out / "import.jsonl").exists())
        self.assertEqual(list(self.out.rglob("*.part")), [])

    def test_damaged_staging_and_changed_recipients_stop(self):
        self.assertEqual(self.encrypt()[0], 0)
        row = self.listing()[1][0]
        with open(self.object_path(row), "ab") as handle:
            handle.write(b"x")
        code, output = self.encrypt()
        self.assertEqual(code, 3, output)
        self.assertIn("ciphertext_damaged=1", output)
        code, output = self.encrypt(recovery_recipient=self.keys["other"]["recipient"])
        self.assertEqual((code, output), (2, "encrypt: error=recipients_changed\n"))

    def test_unsafe_options_are_refused(self):
        service = self.keys["service"]["recipient"]
        for changes, code in [
            ({"recovery_recipient": service}, "recipients_identical"),
            ({"recovery_recipient": self.keys["recovery"]["identity"]}, "recipient_invalid"),
            ({"out": self.source / "encrypted"}, "output_overlaps_source"),
            ({"out": self.base}, "output_overlaps_source"),
            ({"key_version": "Bad Label"}, "key_version_invalid"),
        ]:
            self.assertEqual(self.encrypt(**changes), (2, "encrypt: error=%s\n" % code))
        self.assertFalse((self.source / "encrypted").exists())

    def test_send_transfers_only_new_objects_and_clears_incoming_only_after_success(self):
        tools = self.base / "tools"
        tools.mkdir()
        # A local stand-in for ssh: drop the options and the host, run the rest.
        (tools / "ssh").write_text(
            "#!/bin/sh\n"
            'while [ $# -gt 0 ]; do case $1 in -n) shift ;; -o) shift 2 ;; *) break ;; esac; done\n'
            'shift\nexec sh -c "$*"\n'
        )
        (tools / "importer").write_text(IMPORTER)
        for name in ("ssh", "importer"):
            (tools / name).chmod(0o700)
        incoming, log, code = self.base / "incoming", self.base / "log", self.base / "code"
        incoming.mkdir()
        remote, copy = self.base / "07pc", self.base / "copy"
        remote.mkdir()
        prune_log, prune_code = self.base / "prune-log", self.base / "prune-code"
        prune_code.write_text("0")
        environment = dict(
            os.environ, PATH=str(tools) + os.pathsep + os.environ["PATH"],
            RSYNC_RSH=str(tools / "ssh"), LOG=str(log), CODE=str(code),
            PRUNE_LOG=str(prune_log), PRUNE_CODE=str(prune_code),
            SERVICE_RECIPIENT=str(self.keys["service"]["recipient"]),
            RECOVERY_RECIPIENT=str(self.keys["recovery"]["recipient"]),
            KEY_VERSION="k22-attach-v1", SLACK_ATTACH_ROOT=str(self.source),
            SLACK_ATTACH_ENCRYPTED=str(self.out), SLACK_ATTACH_INCOMING=str(incoming),
            SLACK_ATTACH_COPY=str(copy), HOME=str(self.base / "home"),
            FAKE_07PC=str(remote), WORKSPACE=str(uuid.uuid4()),
            SLACK_ATTACH_REMOTE_HOST="synthetic-host",
            SLACK_ATTACH_REMOTE_COMMAND=str(tools / "importer"),
        )

        def send(exit_code, **changes):
            code.write_text(str(exit_code))
            return subprocess.run(
                ["sh", str(HERE / "send_and_import.sh")], env=dict(environment, **changes),
                capture_output=True, text=True,
            )

        def arrived():
            return len(list((incoming / "objects").rglob("*.age")))

        result = send(3)
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn("send: objects=9 new=9\n", result.stdout)
        self.assertIn("send: import_exit=3 incoming=kept\n", result.stdout)
        self.assertEqual(arrived(), 9, "a failed import keeps what was sent")
        self.assertTrue((incoming / "import.jsonl").exists())
        self.assertEqual((self.out / "sent.list").read_text(), "")
        # Only the importer's fixed category reaches the journal.
        self.assertEqual(result.stderr, "attachments_database_unavailable\n")
        self.assertFalse(prune_log.exists())
        # Nothing moves before 07PC has stored it.
        self.assertNotIn("move: ", result.stdout)
        staged = ciphertexts(self.out / "objects")
        self.assertEqual((len(staged), ciphertexts(copy)), (9, {}))

        result = send(0)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("send: import_exit=0 incoming=cleared\n", result.stdout)
        self.assertEqual(arrived(), 0)
        self.assertFalse((incoming / "import.jsonl").exists(), "IDs and digests are removed")
        self.assertEqual(len((self.out / "sent.list").read_text().splitlines()), 9)
        self.assertEqual(prune_log.read_text(), "prune\n")
        # The same files now are the local copy: NixOS holds one ciphertext.
        self.assertIn(
            "move: staged=9 moved=9 already_in_copy=0 unlisted=0 staged_mismatch=0 "
            "copy_mismatch=0 result=pass\n", result.stdout)
        self.assertEqual((ciphertexts(self.out / "objects"), ciphertexts(copy)), ({}, staged))

        # Only content added since the last success is sent again. A failed
        # prune is reported after the import's cleanup.
        self.fetch.ok("F30", b"synthetic added later")
        prune_code.write_text("7")
        result = send(0)
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("send: import_exit=0 incoming=cleared\nmove: staged=1 moved=1 ", result.stdout)
        self.assertTrue(result.stdout.endswith("result=pass\nsend: prune_exit=7\n"))
        self.assertEqual(len((self.out / "sent.list").read_text().splitlines()), 10)
        self.assertFalse((incoming / "import.jsonl").exists())
        prune_code.write_text("0")
        self.assertIn("send: objects=10 new=1\n", result.stdout)
        self.assertEqual(log.read_text().split(), ["9", "9", "1"])
        self.assertEqual(arrived(), 0)
        self.assertEqual((len(ciphertexts(self.out / "objects")), len(ciphertexts(copy))),
                         (0, 10))

        # Records stored by a run whose import failed stay listed the next day,
        # and a ciphertext that no list names is never marked as sent.
        self.fetch.ok("F33", b"synthetic with new records")
        result = send(3, SLACK_ATTACH_RECORDS="now")
        self.assertEqual(result.returncode, 3, result.stderr)
        self.assertIn("send: objects=11 new=2\n", result.stdout)
        (self.out / "objects" / "00").mkdir(exist_ok=True)
        unlisted = self.out / "objects" / "00" / ("00000000-%s.age" % str(uuid.uuid4())[9:])
        unlisted.write_bytes(b"synthetic ciphertext no list names")
        result = send(0)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("send: objects=11 new=2\n", result.stdout)
        sent = (self.out / "sent.list").read_text().splitlines()
        self.assertEqual(len(sent), 12)
        self.assertNotIn(unlisted.relative_to(self.out / "objects").as_posix(), sent)
        # A ciphertext that 07PC does not list is never moved.
        self.assertIn("move: staged=3 moved=2 already_in_copy=0 unlisted=1 ", result.stdout)
        self.assertEqual(list(ciphertexts(self.out / "objects")), [unlisted.name])
        unlisted.unlink()
        shutil.rmtree(incoming / "objects")
        (incoming / "objects").mkdir()

        # A failed move is reported after the import's cleanup, and the next
        # run moves what stayed. Nothing is sent twice.
        self.fetch.ok("F34", b"synthetic with a failed move")
        result = send(0, LIST_EXIT="5")
        self.assertEqual(result.returncode, 1, result.stderr)
        self.assertIn("send: import_exit=0 incoming=cleared\n", result.stdout)
        self.assertIn("send: move_exit=1\n", result.stdout)
        self.assertIn("move: error=list_command_failed\n", result.stderr)
        self.assertNotIn("synthetic-host", result.stdout + result.stderr)
        self.assertEqual(len(ciphertexts(self.out / "objects")), 1)
        result = send(0)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("send: objects=12 new=0\n", result.stdout)
        self.assertIn("move: staged=1 moved=1 ", result.stdout)

        # A list that was never imported keeps moved objects marked as stored,
        # so losing sent.list does not try to send files that have moved.
        (self.out / "sent.list").unlink()
        result = send(0)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("send: objects=12 new=0\n", result.stdout)
        self.assertEqual(len((self.out / "sent.list").read_text().splitlines()), 12)

        # While the fetcher holds its lock, nothing is encrypted or sent.
        (self.source / "control").mkdir()
        lock = self.source / "control" / "fetcher.lock"
        lock.write_bytes(b"")
        before = tree(self.out)
        with open(lock, "rb") as handle:
            fcntl.flock(handle, fcntl.LOCK_EX)
            result = send(0, SLACK_ATTACH_FETCH_WAIT="1")
        self.assertEqual((result.returncode, result.stdout, result.stderr),
                         (1, "", "send: error=fetch_running\n"))
        self.assertEqual(tree(self.out), before)
        result = send(0, SLACK_ATTACH_FETCH_WAIT="1")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("send: objects=12 new=0\n", result.stdout)

        # A failed transfer shows no path or host, only the step and exit code.
        self.fetch.ok("F32", b"synthetic transfer failure")
        failing = tools / "failing-rsh"
        failing.write_text('#!/bin/sh\necho "synthetic-host: refused" >&2\nexit 255\n')
        failing.chmod(0o700)
        result = send(0, RSYNC_RSH=str(failing))
        self.assertEqual(result.returncode, 1)
        self.assertRegex(result.stderr, r"\Asend: error=rsync_objects exit=\d+\n\Z")

        # A failed encryption sends nothing, and an unsafe path is refused.
        (self.source / "blobs" / sha(self.contents["new"])[:2] / sha(self.contents["new"])).unlink()
        self.fetch.ok("F31", b"synthetic")
        os.remove(self.source / "blobs" / sha(b"synthetic")[:2] / sha(b"synthetic"))
        sends = len(log.read_text().split())
        self.assertEqual(send(0).returncode, 3)
        self.assertEqual(len(log.read_text().split()), sends)
        for unsafe in ("relative", "/tmp/a b", "/tmp/x'y", "/tmp/../x"):
            self.assertEqual(send(0, SLACK_ATTACH_INCOMING=unsafe).returncode, 2, unsafe)

    def copy_and_list(self):
        """A store laid out like 07PC's and the ledger list describing it."""
        self.assertEqual(self.encrypt()[0], 0)
        store, workspace = self.base / "store", str(uuid.uuid4())
        rows = []
        for row in self.listing()[1]:
            relative = "%s/%s/%s.age" % (workspace, row["object_ref"][:2], row["object_ref"])
            (store / relative).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(self.object_path(row), store / relative)
            rows.append({"path": relative, **{
                key: row[key] for key in
                ("origin", "slack_file_id", "content_bytes", "content_sha256",
                 "object_bytes", "object_sha256")
            }})
        return store, rows, self.as_list(rows)

    def as_list(self, rows):
        lines = [{"schema": "slacklogger-attachment-list/1", "objects": len(rows)}] + rows
        return "".join(json.dumps(line) + "\n" for line in lines).encode()

    def verify(self, root, listing, *extra):
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            code = VERIFY.main(["--root", str(root), *extra], io.BytesIO(listing))
        return code, output.getvalue()

    def test_the_copy_is_pulled_without_overwrite_or_delete_and_verified(self):
        store, rows, listing = self.copy_and_list()
        (store / rows[0]["path"]).with_name(".in-progress.tmp").write_bytes(b"temporary")
        copy, nas = self.base / "copy", self.base / "nas"
        nas.mkdir()
        environment = dict(
            os.environ, SLACK_ATTACH_REMOTE=str(store) + "/", SLACK_ATTACH_COPY=str(copy),
            SLACK_ATTACH_NAS=str(nas), HOME=str(self.base / "home"),
            SLACK_ATTACH_ENCRYPTED=str(self.base / "no-output"),
        )

        def pull():
            return subprocess.run(
                ["sh", str(HERE / "pull_copy.sh")], env=environment,
                capture_output=True, text=True,
            )

        # A failed copy shows no path, only the target and rsync's exit code.
        failing = subprocess.run(
            ["sh", str(HERE / "pull_copy.sh")], capture_output=True, text=True,
            env=dict(environment, SLACK_ATTACH_REMOTE=str(self.base / "no-such-store") + "/"),
        )
        self.assertEqual(failing.returncode, 1)
        self.assertRegex(failing.stderr, r"\Acopy: target=local error=rsync exit=\d+\n\Z")
        result = pull()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout,
            "move: staged=0 result=pass\ncopy: target=local objects=9\n"
            "copy: target=nas objects=9\n")
        self.assertEqual(list(copy.rglob(".*")), [])
        recovery = str(self.keys["recovery"]["identity"])
        for root in (copy, nas):
            self.assertEqual(
                self.verify(root, listing, "--identity", recovery),
                (0, "verify-copy: mode=decrypt objects=9 present=9 missing=0 ciphertext_mismatch=0 "
                    "decrypted=9 content_mismatch=0 unlisted_files=0 result=pass\n"),
            )

        # Damage and deletion at the origin do not reach the copy.
        (store / rows[0]["path"]).write_bytes(b"damaged at origin")
        (store / rows[1]["path"]).unlink()
        self.assertEqual(pull().returncode, 0)
        self.assertEqual(self.verify(copy, listing, "--identity", recovery)[0], 0)
        only = "--ciphertext-only"
        self.assertEqual(self.verify(store, listing, only)[0], 3)
        self.assertIn("mode=ciphertext_only objects=9 present=9 ",
                      self.verify(copy, listing, only)[1])
        # Without a key and without saying so, nothing passes.
        self.assertEqual(
            self.verify(copy, listing),
            (2, "verify-copy: error=recovery_identity_missing result=fail\n"))

        code, output = self.verify(
            copy, listing, "--identity", str(self.keys["other"]["identity"]))
        self.assertEqual(code, 3)
        self.assertIn("decrypted=0 content_mismatch=9 ", output)
        code, output = self.verify(copy, listing, "--identity", recovery, "--sample", "3")
        self.assertEqual(code, 0)
        self.assertIn("decrypted=3 ", output)
        # A damaged copy is renamed, never deleted, and the next pull replaces it.
        (store / rows[0]["path"]).write_bytes((nas / rows[0]["path"]).read_bytes())
        shutil.copy(nas / rows[1]["path"], store / rows[1]["path"])
        (copy / rows[3]["path"]).write_bytes(b"damaged copy")
        code, output = self.verify(copy, listing, "--identity", recovery)
        self.assertEqual(code, 3)
        self.assertNotIn("set_aside", output)
        self.assertEqual((copy / rows[3]["path"]).read_bytes(), b"damaged copy")
        code, output = self.verify(copy, listing, "--identity", recovery, "--set-aside-damaged")
        self.assertEqual(code, 3)
        self.assertIn(" ciphertext_mismatch=1 ", output)
        self.assertIn(" set_aside=1 result=fail\n", output)
        kept = list((copy / rows[3]["path"]).parent.glob("*.damaged-*"))
        self.assertEqual([path.read_bytes() for path in kept], [b"damaged copy"])
        self.assertFalse((copy / rows[3]["path"]).exists())
        self.assertEqual(pull().returncode, 0)
        self.assertEqual(list(nas.rglob("*.damaged-*")), [])
        code, output = self.verify(copy, listing, "--identity", recovery, "--set-aside-damaged")
        self.assertEqual(code, 0, output)
        self.assertIn(" unlisted_files=0 set_aside=0 result=pass\n", output)

        (copy / rows[2]["path"]).unlink()
        self.assertIn("missing=1 ", self.verify(copy, listing, only)[1])
        # A cut-off list or an empty one never passes.
        for broken in (listing[:-1], listing.rsplit(b"\n", 2)[0] + b"\n", b""):
            self.assertEqual(self.verify(copy, broken, only)[0], 3)
        empty = json.dumps({"schema": "slacklogger-attachment-list/1", "objects": 0}) + "\n"
        self.assertEqual(self.verify(copy, empty.encode(), only)[0], 3)
        missing = dict(environment, SLACK_ATTACH_NAS=str(self.base / "unmounted"))
        result = subprocess.run(
            ["sh", str(HERE / "pull_copy.sh")], env=missing, capture_output=True, text=True)
        self.assertEqual(result.returncode, 1)
        self.assertFalse((self.base / "unmounted").exists())

    def test_stored_output_is_moved_without_a_second_ciphertext(self):
        store, rows, _ = self.copy_and_list()
        named = {Path(row["path"]).name: row for row in rows}
        original = ciphertexts(self.out / "objects")
        names = sorted(original)
        # 07PC has stored seven of the nine.
        ledger, waiting = names[:7], names[7:]
        for name in waiting:
            (store / named[name]["path"]).unlink()
        (self.base / "list").write_bytes(self.as_list([named[name] for name in ledger]))
        self.tool("ssh", '#!/bin/sh\ncat "$LIST"\nexit "${LIST_EXIT:-0}"\n')
        copy = self.base / "copy"

        def staged(name):
            return self.out / "objects" / name[:2] / name

        def held(name):
            return copy / named[name]["path"]

        # An earlier pull wrote one of them and a damaged version of another.
        pulled, spoiled, broken = ledger[0], ledger[1], ledger[2]
        for name, data in ((pulled, staged(pulled).read_bytes()), (spoiled, b"damaged copy")):
            held(name).parent.mkdir(parents=True, exist_ok=True)
            held(name).write_bytes(data)
        pulled_inode = held(pulled).stat().st_ino
        good = staged(broken).read_bytes()
        staged(broken).write_bytes(b"damaged output")
        environment = dict(
            os.environ, PATH=str(self.base / "tools") + os.pathsep + os.environ["PATH"],
            HOME=str(self.base / "home"), LIST=str(self.base / "list"),
            SLACK_ATTACH_ENCRYPTED=str(self.out), SLACK_ATTACH_COPY=str(copy),
            SLACK_ATTACH_REMOTE_COMMAND="synthetic-command",
            SLACK_ATTACH_REMOTE=str(store) + "/",
        )

        def run(script, *arguments, **changes):
            return subprocess.run(
                ["sh", str(HERE / script), *arguments], env=dict(environment, **changes),
                capture_output=True, text=True)

        # A failed or cut-off list moves nothing, and nothing is pulled.
        (self.base / "cut").write_bytes((self.base / "list").read_bytes()[:-20])
        before = (ciphertexts(self.out / "objects"), ciphertexts(copy))
        for changes, error in (({"LIST_EXIT": "255"}, "move: error=list_command_failed"),
                               ({"LIST": str(self.base / "cut")}, "error=list_truncated")):
            result = run("pull_copy.sh", **changes)
            self.assertEqual(result.returncode, 1, result.stdout)
            self.assertIn(error, result.stdout + result.stderr)
            self.assertIn("copy: error=move_failed\n", result.stderr)
            self.assertNotIn("copy: target=", result.stdout)
        self.assertEqual(run("move_staged.sh", LIST_EXIT="255").returncode, 1)
        # With a cut-off list nothing moved; a complete one from a failed
        # command may have moved verified files, so start from that state.
        self.assertEqual(
            set(ciphertexts(self.out / "objects")) | set(ciphertexts(copy)),
            set(before[0]) | set(before[1]))

        result = run("move_staged.sh")
        self.assertEqual(result.returncode, 3, result.stdout + result.stderr)
        self.assertIn(" unlisted=2 staged_mismatch=1 copy_mismatch=1 result=fail\n",
                      result.stdout)
        # Moved files are the same files, not new copies.
        for name in ledger[3:]:
            self.assertFalse(staged(name).exists())
            self.assertEqual(held(name).stat().st_ino, original[name])
        # An identical file that was already there stays; the second one goes.
        self.assertFalse(staged(pulled).exists())
        self.assertEqual(held(pulled).stat().st_ino, pulled_inode)
        # Where either side differs, both are left as they are.
        self.assertEqual(staged(spoiled).stat().st_ino, original[spoiled])
        self.assertEqual(held(spoiled).read_bytes(), b"damaged copy")
        self.assertEqual(staged(broken).read_bytes(), b"damaged output")
        self.assertFalse(held(broken).exists())
        for name in waiting:
            self.assertEqual(staged(name).stat().st_ino, original[name])
        # No name is held twice.
        self.assertEqual(
            len(list(copy.rglob("*.age"))) + len(list((self.out / "objects").rglob("*.age"))),
            len(set(ciphertexts(copy)) | set(ciphertexts(self.out / "objects"))) + 1,
            "only the damaged copy has a second file under its name")

        # The pull continues past a mismatch, takes only what NixOS lacks, and
        # still fails.
        moved = tree(copy)
        result = run("pull_copy.sh")
        self.assertEqual(result.returncode, 1, result.stdout + result.stderr)
        self.assertIn("copy: target=local objects=7\n", result.stdout)
        self.assertEqual(result.stderr, "copy: error=move_mismatch\n")
        self.assertEqual([row for row in tree(copy) if row[0] != named[broken]["path"]], moved,
                         "nothing in the copy was written again")
        self.assertEqual(held(broken).read_bytes(), good)

        # The damaged output is set aside and kept; the damaged copy is set
        # aside by the check, and then the good output moves in.
        result = run("move_staged.sh", "--set-aside-damaged")
        self.assertEqual(result.returncode, 3, result.stdout)
        self.assertIn("staged_mismatch=1 copy_mismatch=1 set_aside=1 result=fail\n",
                      result.stdout)
        self.assertEqual(
            [path.read_bytes() for path in self.out.rglob("*.damaged-*")], [b"damaged output"])
        listed = (self.base / "list").read_bytes()
        code, output = self.verify(copy, listed, "--ciphertext-only", "--set-aside-damaged")
        self.assertIn(" set_aside=1 result=fail\n", output)
        result = run("move_staged.sh")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("move: staged=3 moved=1 already_in_copy=0 unlisted=2 ", result.stdout)
        self.assertEqual(held(spoiled).stat().st_ino, original[spoiled])
        recovery = str(self.keys["recovery"]["identity"])
        code, output = self.verify(copy, listed, "--identity", recovery)
        self.assertEqual(code, 0, output)
        self.assertIn(" present=7 missing=0 ciphertext_mismatch=0 decrypted=7 ", output)

        # The daily encryption reads moved ciphertext in the copy.
        code, output = self.encrypt(copy=copy)
        self.assertEqual(code, 0, output)
        self.assertIn(" new=0 reused=9 ", output)
        code, output = self.encrypt()
        self.assertEqual(code, 3, output)
        self.assertIn("ciphertext_damaged=7", output)
        # A moved ciphertext that is lost or changed stops the list.
        kept = held(ledger[3]).read_bytes()
        held(ledger[3]).write_bytes(b"changed in the copy")
        code, output = self.encrypt(copy=copy)
        self.assertEqual(code, 3, output)
        self.assertIn("ciphertext_damaged=1", output)
        self.assertFalse((self.out / "import.jsonl").exists())
        held(ledger[3]).unlink()
        self.assertIn("ciphertext_damaged=1", self.encrypt(copy=copy)[1])
        held(ledger[3]).write_bytes(kept)
        self.assertEqual(self.encrypt(copy=copy)[0], 0)

        # The move and the pull never run at the same time, and neither reads
        # anything while the other holds the lock.
        with open(str(copy) + ".lock", "a") as handle:
            fcntl.flock(handle, fcntl.LOCK_EX)
            result = run("move_staged.sh", SLACK_ATTACH_LOCK_WAIT="1")
            self.assertEqual((result.returncode, result.stderr), (1, "move: error=copy_busy\n"))
            for name in waiting:
                staged(name).unlink()
            result = run("pull_copy.sh", SLACK_ATTACH_LOCK_WAIT="1")
            self.assertEqual((result.returncode, result.stderr), (1, "copy: error=copy_busy\n"))
        # With nothing left to move, the ledger is not read.
        result = run("move_staged.sh", LIST_EXIT="255")
        self.assertEqual((result.returncode, result.stdout),
                         (0, "move: staged=0 result=pass\n"))

    def test_the_weekly_script_needs_the_recovery_key(self):
        store, _, listing = self.copy_and_list()
        tools = self.base / "tools"
        tools.mkdir()
        (self.base / "list").write_bytes(listing)
        (tools / "ssh").write_text(
            "#!/bin/sh\n"
            'echo called >> "$CALLS"\n'
            'cat "$LIST"\n'
        )
        (tools / "ssh").chmod(0o700)
        calls = self.base / "calls"
        environment = dict(
            os.environ, PATH=str(tools) + os.pathsep + os.environ["PATH"],
            CALLS=str(calls), LIST=str(self.base / "list"), SLACK_ATTACH_COPY=str(store),
            SLACK_ATTACH_REMOTE_COMMAND="synthetic-command",
        )
        environment.pop("RECOVERY_IDENTITY", None)

        def run(*arguments, **changes):
            return subprocess.run(
                ["sh", str(HERE / "verify_copy.sh"), *arguments],
                env=dict(environment, **changes), capture_output=True, text=True,
            )

        for changes in ({}, {"RECOVERY_IDENTITY": ""}):
            result = run(**changes)
            self.assertEqual(
                (result.returncode, result.stdout),
                (2, "verify-copy: error=recovery_identity_missing result=fail\n"))
        self.assertFalse(calls.exists(), "nothing is read without the key")
        result = run(RECOVERY_IDENTITY=str(self.keys["recovery"]["identity"]))
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("mode=decrypt objects=9 ", result.stdout)
        result = run("--ciphertext-only")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertIn("mode=ciphertext_only objects=9 ", result.stdout)

    def test_a_fetch_directory_is_fully_listed_before_it_is_deleted(self):
        store, rows, listing = self.copy_and_list()
        source = ["--source", str(self.source),
                  "--identity", str(self.keys["recovery"]["identity"])]

        def counts(listing):
            code, output = self.verify(store, listing, *source)
            found = dict(part.split("=") for part in output.split()[1:])
            return code, {key: int(value) for key, value in found.items()
                          if key.startswith(("source_", "records"))}

        complete = {
            "source_files": 6, "source_files_missing": 0, "source_pairs": 4,
            "source_pairs_missing": 0, "records": 3, "records_missing": 0,
        }
        self.assertEqual(counts(listing), (0, complete))
        # A quarantined body that lost its file ID in the ledger is missing.
        unnamed = [dict(row, slack_file_id=None) if row["slack_file_id"] == "F5" else row
                   for row in rows]
        self.assertEqual(counts(self.as_list(unnamed)),
                         (3, dict(complete, source_pairs_missing=1)))
        # So is an attempt record that was stored only in an older state.
        attempts = self.source / "logs" / "attempts.jsonl"
        before = attempts.read_bytes()
        self.fetch.quarantine(b"synthetic quarantined after the last run", "F41")
        self.assertEqual(counts(listing), (3, dict(
            complete, source_files=7, source_files_missing=1, source_pairs=5,
            source_pairs_missing=1, records_missing=1)))
        (self.source / "quarantine" / sha(b"synthetic quarantined after the last run")).unlink()
        self.assertEqual(counts(listing), (3, dict(
            complete, source_pairs=5, source_pairs_missing=1, records_missing=1)))
        attempts.write_bytes(before)
        # A file whose content changed under its name is read, not trusted.
        blob = self.source / "blobs" / sha(self.contents["single"])[:2] / sha(self.contents["single"])
        blob.write_bytes(b"synthetic replacement")
        self.assertEqual(counts(listing), (3, dict(complete, source_files_missing=1)))
        blob.write_bytes(self.contents["single"])
        self.assertEqual(counts(listing), (0, complete))

        # Only the bodies are deleted. The daily run keeps working from the
        # records and receipts, and the check can be repeated.
        shutil.rmtree(self.source / "blobs")
        shutil.rmtree(self.source / "quarantine")
        code, output = self.encrypt()
        self.assertEqual(code, 0, output)
        self.assertIn(" new=0 reused=6 ", output)
        self.assertEqual(counts(listing), (0, dict(complete, source_files=0)))
        self.fetch.ok("F50", b"synthetic fetched after the deletion")
        code, output = self.encrypt()
        self.assertEqual(code, 0, output)
        self.assertIn(" new=1 reused=6 ", output)
        code, output = self.encrypt(records="now")
        self.assertEqual(code, 0, output)
        self.assertIn(" new=1 reused=6 ", output)

    def test_the_weekly_check_reads_the_store_and_the_copy(self):
        store, _, listing = self.copy_and_list()
        (self.base / "list").write_bytes(listing)
        self.tool("ssh", "#!/bin/sh\n"
                  'for last; do :; done\n'
                  'echo "$last" >> "$CALLS"\n'
                  'case $last in\n'
                  '*" verify") echo "verify: rows=9 ok=9 result=pass"\n'
                  '  echo "synthetic-host: detail" >&2; exit "$STORE_EXIT" ;;\n'
                  '*" list") cat "$LIST" ;;\n'
                  'esac\n')
        calls = self.base / "calls"
        environment = dict(
            os.environ, PATH=str(self.base / "tools") + os.pathsep + os.environ["PATH"],
            CALLS=str(calls), LIST=str(self.base / "list"), SLACK_ATTACH_COPY=str(store),
            SLACK_ATTACH_REMOTE_COMMAND="synthetic-command",
            RECOVERY_IDENTITY=str(self.keys["recovery"]["identity"]),
        )

        def run(store_exit, **changes):
            if calls.exists():
                calls.unlink()
            result = subprocess.run(
                ["sh", str(HERE / "weekly_verify.sh")], capture_output=True, text=True,
                env=dict(environment, STORE_EXIT=str(store_exit), **changes),
            )
            self.assertNotIn("synthetic-host", result.stdout + result.stderr)
            return result, calls.read_text().splitlines()

        result, called = run(0)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(called, ["synthetic-command verify", "synthetic-command list"])
        self.assertIn("verify: rows=9 ok=9 result=pass\n", result.stdout)
        self.assertIn("verify-copy: mode=decrypt objects=9 ", result.stdout)
        # A failure on one side does not skip the other.
        result, called = run(3)
        self.assertEqual((result.returncode, len(called)), (1, 2))
        self.assertIn("weekly: store_verify_exit=3\n", result.stdout)
        self.assertIn(" result=pass\n", result.stdout.split("weekly: ")[1])
        result, called = run(0, RECOVERY_IDENTITY="")
        self.assertEqual((result.returncode, called), (1, ["synthetic-command verify"]))
        self.assertIn("weekly: copy_verify_exit=2\n", result.stdout)

    def test_the_units_run_a_pinned_copy_of_one_commit(self):
        repository = self.base / "repository"
        scripts = repository / "scripts" / "attachments" / "encrypted"
        shutil.copytree(HERE, scripts, ignore=shutil.ignore_patterns("__pycache__"))

        def git(*arguments):
            return subprocess.run(
                ["git", "-C", str(repository), "-c", "user.name=synthetic",
                 "-c", "user.email=synthetic@example.invalid", "-c", "commit.gpgsign=false",
                 *arguments], check=True, capture_output=True, text=True).stdout.strip()

        git("init", "-q")
        git("add", "-A")
        git("commit", "-qm", "first")
        first = git("rev-parse", "HEAD")
        home = self.base / "home"
        runtime = home / ".local" / "share" / "slacklogger-attachments"
        self.addCleanup(subprocess.run, ["chmod", "-R", "u+w", str(home)], check=False)

        def install(commit):
            return subprocess.run(
                ["sh", str(HERE / "install_runtime.sh"), commit], capture_output=True,
                text=True, env=dict(os.environ, SLACK_ATTACH_REPO=str(repository),
                                    SLACK_ATTACH_RUNTIME=str(runtime)),
            )

        units = sorted(UNITS.glob("slacklogger-attachments-*.service"))
        self.assertEqual(len(units), 3)
        started = []
        for unit in units:
            lines = dict(line.split("=", 1) for line in unit.read_text().splitlines()
                         if line.startswith(("ExecStart=", "ExecStartPre=", "WorkingDirectory=")))
            self.assertNotIn("src/slacklogger", unit.read_text())
            self.assertEqual(lines["WorkingDirectory"], "%h")
            match = re.fullmatch(
                r"/bin/sh %h/\.local/share/slacklogger-attachments/current/(\S+)",
                lines["ExecStart"])
            started.append(match.group(1))
            check = re.fullmatch(r"/bin/sh -c '(.+)'", lines["ExecStartPre"]).group(1)
        self.assertEqual(sorted(started),
                         ["pull_copy.sh", "send_and_import.sh", "weekly_verify.sh"])

        def start_check():
            return subprocess.run(
                ["sh", "-c", check.replace("%h", str(home))], capture_output=True).returncode

        self.assertEqual(install("0" * 40).stderr, "install: error=commit_not_found\n")
        result = install(first)
        self.assertEqual(result.returncode, 0, result.stderr)
        current = runtime / "current"
        self.assertEqual(os.readlink(current), first)
        self.assertEqual((current / "COMMIT").read_text(), first + "\n")
        for name in started:
            self.assertEqual((current / name).read_bytes(), (scripts / name).read_bytes())
        self.assertEqual({path.stat().st_mode & 0o777 for path in (runtime / first).iterdir()},
                         {0o400})
        self.assertEqual((runtime / first).stat().st_mode & 0o777, 0o500)
        self.assertEqual(start_check(), 0)
        self.assertEqual([path.name for path in runtime.glob(".*")], [])

        # The working tree changes nothing until another commit is installed.
        with open(scripts / "pull_copy.sh", "a") as handle:
            handle.write("# uncommitted\n")
        self.assertNotIn("uncommitted", (current / "pull_copy.sh").read_text())
        git("commit", "-qam", "second")
        second = git("rev-parse", "HEAD")
        self.assertEqual(install(second).returncode, 0)
        self.assertEqual(os.readlink(current), second)
        self.assertIn("uncommitted", (current / "pull_copy.sh").read_text())
        self.assertEqual(install(first).returncode, 0)
        self.assertEqual(os.readlink(current), first)

        # The installed scripts run from the read-only copy.
        store, _, listing = self.copy_and_list()
        (self.base / "list").write_bytes(listing)
        self.tool("ssh", '#!/bin/sh\ncat "$LIST"\n')
        result = subprocess.run(
            ["sh", str(current / "verify_copy.sh")], capture_output=True, text=True,
            env=dict(os.environ, PATH=str(self.base / "tools") + os.pathsep + os.environ["PATH"],
                     LIST=str(self.base / "list"), SLACK_ATTACH_COPY=str(store),
                     SLACK_ATTACH_REMOTE_COMMAND="synthetic-command",
                     RECOVERY_IDENTITY=str(self.keys["recovery"]["identity"])),
        )
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(start_check(), 0, "running adds nothing to the copy")

        # A changed copy neither starts nor installs.
        target = runtime / first / "pull_copy.sh"
        target.chmod(0o600)
        target.write_text("# changed in place\n")
        self.assertNotEqual(start_check(), 0)
        self.assertEqual(install(first).stderr, "install: error=runtime_modified\n")

    def test_the_refetch_list_holds_current_urls_of_the_targets_only(self):
        remote = self.base / "remote"
        (remote / "attachment-worklist-db").mkdir(parents=True)
        # The collector's database as the remote worklist script sees it.
        rows = [{"file_id": name, "url": url, "priority": number, "declared_size": 8,
                 "worklist_row_id": "db:" + name}
                for number, (name, url) in enumerate([
                    ("F1", "https://files.slack.com/synthetic/1"),
                    ("F2", "https://files.slack.com/synthetic/2"),
                    ("F5", None), ("FNEW", "https://files.slack.com/synthetic/new")])]
        (remote / "rows.json").write_text(json.dumps(rows))
        (remote / "attachment-worklist-db" / "make_worklist.py").write_text(
            "import json, sys\n"
            "options = dict(zip(sys.argv[1::2], sys.argv[2::2]))\n"
            "skip = set(open(options['--skip-ids']).read().split())\n"
            "open('seen-skip', 'w').write(' '.join(sorted(skip)))\n"
            "assert options['--since'] == '2026-08-01'\n"
            "with open(options['--out'], 'x') as out:\n"
            "    for row in json.load(open('rows.json')):\n"
            "        if row['file_id'] not in skip:\n"
            "            out.write(json.dumps(row) + '\\n')\n"
        )
        self.tool("ssh", LOCAL_SSH + 'cd "$REMOTE_HOME" && exec sh -c "$*"\n')
        importer = self.tool(
            "importer", '#!/bin/sh\n[ "$1" = refetch-ids ] || exit 9\n'
            'cat "$REMOTE_HOME/targets"\nexit "${TARGETS_EXIT:-0}"\n')
        (self.source / "input").mkdir()
        (self.source / "control").mkdir()
        (self.source / "control" / "canary.json").write_text('{"canary_file_id": "F9"}')
        (self.source / "input" / "worklist.jsonl").write_text(json.dumps(
            {"file_id": "F9", "url": "https://files.slack.com/synthetic/check",
             "priority": 40}) + "\n")

        def make(targets, label, **changes):
            (remote / "targets").write_text(targets)
            environment = dict(
                os.environ, PATH=str(self.base / "tools") + os.pathsep + os.environ["PATH"],
                REMOTE_HOME=str(remote), SLACK_ATTACH_REMOTE_COMMAND=str(importer), **changes)
            return subprocess.run(
                ["python3", "-I", "-B", str(HERE / "make_refetch_list.py"),
                 "--root", str(self.source), "--label", label],
                env=environment, capture_output=True, text=True)

        result = make("F1\nF5\nF1\n", "one")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(
            result.stdout,
            "refetch-list: targets=2 listed=1 without_url=1 check_row=yes result=pass\n"
            "refetch-list: worklist=input/worklist.refetch-one.jsonl "
            "ids=input/refetch-ids.refetch-one.txt\n")
        worklist = self.source / "input" / "worklist.refetch-one.jsonl"
        ids = self.source / "input" / "refetch-ids.refetch-one.txt"
        for path in (worklist, ids):
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
        self.assertEqual(ids.read_text(), "F1\n")
        # The fetcher's own reader takes the list.
        attlib = importlib.util.spec_from_file_location(
            "attlib", ROOT / "scripts" / "attachments" / "code" / "attlib.py")
        module = importlib.util.module_from_spec(attlib)
        attlib.loader.exec_module(module)
        items = module.load_worklist(str(worklist))[0]
        self.assertEqual([(item["file_id"], item["priority"]) for item in items],
                         [("F1", 0), ("F9", 1)])
        # Every other known file is skipped, and the remote files are removed.
        skipped = (remote / "seen-skip").read_text().split()
        self.assertIn("F2", skipped)
        self.assertFalse({"F1", "F5"} & set(skipped))
        self.assertEqual(os.listdir(remote / "attachment-worklist-db"), ["make_worklist.py"])

        # A failed command is never read as an empty list.
        result = make("", "failed", TARGETS_EXIT="7")
        self.assertEqual((result.returncode, result.stdout, result.stderr),
                         (2, "", "refetch-list: error=remote_targets exit=7\n"))

        before = tree(self.source)
        self.assertEqual(make("F1\n", "one").stderr, "refetch-list: error=output_exists\n")
        self.assertEqual(make("F5\n", "two").returncode, 3)
        self.assertEqual(make("", "three").stdout,
                         "refetch-list: targets=0 result=nothing_to_fetch\n")
        self.assertEqual(make("F1;x\n", "four").stderr,
                         "refetch-list: error=target_list_invalid\n")
        (remote / "attachment-worklist-db" / "make_worklist.py").write_text(
            "import sys\nprint('synthetic-host detail', file=sys.stderr)\nraise SystemExit(5)\n")
        result = make("F1\n", "five")
        self.assertEqual((result.returncode, result.stderr),
                         (2, "refetch-list: error=remote_worklist exit=5\n"))
        self.assertEqual(tree(self.source), before)
        self.assertEqual(os.listdir(remote / "attachment-worklist-db"), ["make_worklist.py"])


if __name__ == "__main__":
    unittest.main()
