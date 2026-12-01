#!/usr/bin/env python3
"""Encrypt fetched attachments for import on 07PC (runs on NixOS).

Reads the fetch directory without changing it and writes to a separate 0700
directory:

  objects/<2 hex>/<uuid>.age  one ciphertext per stored content, encrypted
                              with the age CLI to the service and recovery
                              recipients. After 07PC has stored it,
                              move_staged.sh moves it into the local copy
  receipts.jsonl              which source content each ciphertext holds
  records-stored.json         which record copies were stored last, and when
  import.jsonl                the list read by `slacklogger-attachments import`

Nothing in the fetch directory is skipped: current versions, replaced
versions, quarantined bodies, files in blobs/ that no row names, and the
manifest, failure and attempt records. Running again encrypts only new content
and keeps earlier object names. An earlier ciphertext is read again, in the
output or, with --copy, in the local copy it moved to. Any missing or
mismatching content stops the list from being written. The output is counts
only.

The record files change every day and each stored copy is kept for good, so
they are stored when the last stored copies are a week old. Until then the list
keeps naming the last stored copies. `--records now` stores the current ones,
which a check before deleting plaintext needs.

Every file in quarantine/ is stored, whatever the latest result of its file is.
Its file ID comes from every line of logs/attempts.jsonl: a quarantine row in
the manifest has no digest, so the manifest cannot tell which body is whose.

After the plaintext is deleted, a changed version can be fetched. The version
it replaces then has no plaintext to encrypt again as a replaced one. It is
left off the list when the local copy holds the ciphertext it was stored under
as the current version: ciphertext gets there only after 07PC has stored it.
Otherwise the missing plaintext stops the list like any other.

import.jsonl and receipts.jsonl hold file IDs and plaintext digests.
receipts.jsonl is still needed after the plaintext bodies are deleted: it says
which contents are already encrypted.
"""

import argparse
import collections
import fcntl
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import time
import uuid

SCHEMA = "slacklogger-attachment-import/1"
MANIFEST = "manifest.jsonl"
RECORDS = (MANIFEST, "failures.jsonl", "logs/attempts.jsonl")
CHUNK = 1 << 20
HEX64 = re.compile(r"^[0-9a-f]{64}$")
FILE_ID = re.compile(r"^[A-Za-z0-9_-]{1,64}$")
KEY_VERSION = re.compile(r"^[a-z0-9][a-z0-9._-]{0,63}$")
RECIPIENT = re.compile(r"^age1[02-9ac-hj-np-z]{58}$")
ORIGINS = ("fetched", "superseded", "quarantine", "manifest")
# Half a day short of a week, so that a daily run stores them every seventh day.
RECORD_INTERVAL_SECONDS = 6.5 * 86400
STORED_RECORDS = "records-stored.json"
RECEIPT_FIELDS = {
    "origin", "file_id", "content_sha256", "content_bytes", "object_ref",
    "object_sha256", "object_bytes", "recipients_sha256",
}


class Stop(Exception):
    """A fixed category that ends the run before the list is written."""


Item = collections.namedtuple("Item", "origin file_id sha256 path data")


def read_recipient(path):
    lines = [line.strip() for line in Path(path).read_text("utf-8").splitlines()]
    keys = [line for line in lines if line and not line.startswith("#")]
    if len(keys) != 1 or not RECIPIENT.match(keys[0]):
        raise Stop("recipient_invalid")
    return keys[0]


def complete_lines(data):
    """The complete lines of an append-only file that may still be growing."""
    return data[: data.rfind(b"\n") + 1]


def parse_rows(data):
    try:
        return [json.loads(line) for line in data.splitlines()]
    except ValueError as error:
        raise Stop("record_line_invalid") from error


def is_permanent(kind):
    """The same rule as attlib.is_permanent in the fetcher."""
    if kind.startswith("http_") and kind[5:].isdigit():
        code = int(kind[5:])
        return 300 <= code < 400 or (400 <= code < 500 and code not in (401, 408, 425, 429))
    return kind == "redirect_limit"


def unavailable_reason(row):
    """Why a file without stored content cannot be had, or None while the
    fetcher may still get it."""
    result = row.get("result")
    kind = row.get("error_kind") or ""
    if result == "quarantined":
        if kind == "size_mismatch":
            return "size_mismatch"
        return "html_page" if kind.startswith("html") else "other"
    if result == "skipped":
        return "no_url" if kind == "no_url" else "other"
    if result != "failed":
        return None
    named = {
        "too_large": "too_large", "too_large_declared": "too_large",
        "empty_body": "empty_body", "empty_sha": "empty_body",
        "http_404": "not_found", "http_410": "not_found",
        "non_slack_host": "non_slack_host", "no_url": "no_url",
    }
    if kind in named:
        return named[kind]
    return "other" if is_permanent(kind) else None


def inside(root, relative):
    parts = Path(relative).parts
    if not parts or Path(relative).is_absolute() or ".." in parts:
        raise Stop("record_path_invalid")
    return root.joinpath(*parts)


def regular_files(directory):
    """Every regular file below a directory, except the fetcher's partial ones."""
    if not directory.is_dir():
        return []
    found = []
    for base, directories, names in os.walk(directory):
        directories.sort()
        for name in sorted(names):
            if not name.endswith(".part"):
                found.append(Path(base) / name)
    return found


def file_sha256(path):
    digest = hashlib.sha256()
    size = 0
    descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(descriptor, "rb") as handle:
        for chunk in iter(lambda: handle.read(CHUNK), b""):
            digest.update(chunk)
            size += len(chunk)
    return digest.hexdigest(), size


def read_records(source):
    """The complete lines of each record file, the manifest first."""
    snapshots = {}
    for name in RECORDS:
        path = source / name
        if path.is_file():
            snapshots[name] = complete_lines(path.read_bytes())
    if MANIFEST not in snapshots:
        raise Stop("manifest_missing")
    return snapshots


def quarantine_owners(snapshots):
    """The file IDs of each quarantined body. Bodies are named by digest, and
    only the attempt record says which file each belongs to."""
    owners = collections.defaultdict(set)
    for row in parse_rows(snapshots.get("logs/attempts.jsonl", b"")):
        body = row.get("body") or {}
        if body.get("store") == "quarantine" and row.get("sha256") and row.get("file_id"):
            owners[row["sha256"]].add(row["file_id"])
    return owners


def plan(source):
    """Everything to store, the files that cannot be had, the count of files
    still pending, and the counts of quarantine/. Records are read once, the
    manifest first, so every blob it names already exists."""
    snapshots = read_records(source)
    by_id = collections.OrderedDict()
    for row in parse_rows(snapshots[MANIFEST]):
        file_id = row.get("file_id")
        if not isinstance(file_id, str) or not FILE_ID.match(file_id):
            raise Stop("record_file_id_invalid")
        by_id.setdefault(file_id, []).append(row)

    items, unavailable, pending, covered = [], [], 0, set()
    for file_id, rows in by_id.items():
        stored = [row for row in rows if row.get("result") == "ok"]
        if not stored:
            reason = unavailable_reason(rows[-1])
            if reason is None:
                pending += 1
            else:
                unavailable.append((file_id, reason))
            continue
        versions = collections.OrderedDict()
        for row in stored:
            sha = row.get("sha256")
            if not isinstance(sha, str) or not HEX64.match(sha) or not row.get("blob_path"):
                raise Stop("record_ok_row_invalid")
            versions[sha] = row["blob_path"]
        current = stored[-1]["sha256"]
        for sha, relative in versions.items():
            path = inside(source, relative)
            covered.add(path)
            origin = "fetched" if sha == current else "superseded"
            items.append(Item(origin, file_id, sha, path, None))

    owners = quarantine_owners(snapshots)
    bodies = regular_files(source / "quarantine")
    quarantine = (len(bodies), sum(path.name not in owners for path in bodies))
    loose = [(path, owners.get(path.name)) for path in bodies]
    loose += [(path, None) for path in regular_files(source / "blobs") if path not in covered]
    for path, ids in loose:
        sha = path.name if HEX64.match(path.name) else file_sha256(path)[0]
        for file_id in sorted(ids) if ids else [None]:
            if file_id is not None and not FILE_ID.match(file_id):
                raise Stop("record_file_id_invalid")
            items.append(Item("quarantine", file_id, sha, path, None))

    for name in RECORDS:
        if name in snapshots:
            data = snapshots[name]
            items.append(Item("manifest", None, hashlib.sha256(data).hexdigest(), None, data))
    items.sort(key=lambda item: ORIGINS.index(item.origin))
    return items, unavailable, pending, quarantine


def item_key(origin, file_id, sha):
    return (origin, file_id or "", sha)


class Staging:
    def __init__(self, out, recipients, age, copy=None):
        self.out = out
        self.copy = copy
        self.recipients = recipients
        self.age = age
        self.recipients_sha256 = hashlib.sha256("\n".join(recipients).encode()).hexdigest()
        self.receipts_path = out / "receipts.jsonl"
        self.receipts = self._load_receipts()

    def _load_receipts(self):
        if not self.receipts_path.exists():
            return {}
        data = self.receipts_path.read_bytes()
        kept = complete_lines(data)
        if len(kept) != len(data):
            # An interrupted append. Its ciphertext is never listed.
            with open(self.receipts_path, "rb+") as handle:
                handle.truncate(len(kept))
        receipts = {}
        for row in parse_rows(kept):
            if set(row) != RECEIPT_FIELDS:
                raise Stop("receipt_invalid")
            if row["recipients_sha256"] != self.recipients_sha256:
                raise Stop("recipients_changed")
            receipts[item_key(row["origin"], row["file_id"], row["content_sha256"])] = row
        return receipts

    def object_path(self, object_ref):
        return self.out / "objects" / object_ref[:2] / (object_ref + ".age")

    def stored_records(self):
        """When the record copies were last stored, and their receipts. None if
        nothing usable is recorded, which makes the records due."""
        try:
            state = json.loads((self.out / STORED_RECORDS).read_text("utf-8"))
            stored_at = float(state["stored_at"])
            by_ref = {row["object_ref"]: row for row in self.receipts.values()
                      if row["origin"] == "manifest"}
            receipts = [by_ref[object_ref] for object_ref in state["object_refs"]]
        except (OSError, ValueError, KeyError, TypeError):
            return None
        return (stored_at, receipts) if receipts else None

    def keep_stored_records(self, receipts, now):
        write_private(self.out / STORED_RECORDS, json.dumps(
            {"stored_at": now, "object_refs": [row["object_ref"] for row in receipts]}) + "\n")

    def held_paths(self, object_ref):
        """Where NixOS may hold a ciphertext: the output, then the local copy,
        as <workspace>/<2 hex>/<uuid>.age. A move links the new name before it
        removes the old one, so this order finds a file that is being moved."""
        yield self.object_path(object_ref)
        if self.copy is not None:
            yield from self.copy.glob("*/%s/%s.age" % (object_ref[:2], object_ref))

    def holds(self, receipt):
        """Whether the ciphertext of a receipt is still intact on NixOS. The
        first file found decides."""
        for path in self.held_paths(receipt["object_ref"]):
            try:
                measured = file_sha256(path)
            except FileNotFoundError:
                continue
            except OSError:
                return False
            return measured == (receipt["object_sha256"], receipt["object_bytes"])
        return False

    def stored_as_current(self, item):
        """Whether 07PC already stores the content of a replaced version, as the
        current version it was before. Only the local copy proves that."""
        if item.origin != "superseded" or self.copy is None or os.path.lexists(item.path):
            return False
        receipt = self.receipts.get(item_key("fetched", item.file_id, item.sha256))
        if receipt is None:
            return False
        for path in list(self.held_paths(receipt["object_ref"]))[1:]:
            try:
                return file_sha256(path) == (receipt["object_sha256"], receipt["object_bytes"])
            except OSError:
                return False
        return False

    def encrypt(self, item):
        """Encrypt one content while hashing it. Returns a receipt, or the
        category of the failure."""
        object_ref = str(uuid.uuid4())
        destination = self.object_path(object_ref)
        for directory in (destination.parent.parent, destination.parent):
            directory.mkdir(mode=0o700, exist_ok=True)
        temporary = destination.with_name(destination.name + ".part")
        digest, size = hashlib.sha256(), 0
        handle = None
        if item.path is not None:
            try:
                handle = os.fdopen(os.open(item.path, os.O_RDONLY | os.O_NOFOLLOW), "rb")
            except OSError:
                return None, "source_missing"
        command = [self.age]
        for recipient in self.recipients:
            command += ["-r", recipient]
        process = subprocess.Popen(
            command + ["-o", str(temporary)], stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
        )
        try:
            try:
                if handle is None:
                    chunks = [item.data]
                else:
                    chunks = iter(lambda: handle.read(CHUNK), b"")
                for chunk in chunks:
                    digest.update(chunk)
                    size += len(chunk)
                    process.stdin.write(chunk)
                process.stdin.close()
            except BrokenPipeError:
                pass
            finally:
                if handle is not None:
                    handle.close()
            if process.wait() != 0:
                return None, "encrypt_failed"
            if digest.hexdigest() != item.sha256:
                return None, "source_mismatch"
            object_sha256, object_bytes = file_sha256(temporary)
            os.chmod(temporary, 0o600)
            sync(temporary)
            # A hard link never replaces an existing object.
            os.link(temporary, destination)
            sync(destination.parent)
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            temporary.unlink(missing_ok=True)
        receipt = {
            "origin": item.origin, "file_id": item.file_id, "content_sha256": item.sha256,
            "content_bytes": size, "object_ref": object_ref,
            "object_sha256": object_sha256, "object_bytes": object_bytes,
            "recipients_sha256": self.recipients_sha256,
        }
        self._append(receipt)
        return receipt, None

    def _append(self, receipt):
        line = (json.dumps(receipt, sort_keys=True, separators=(",", ":")) + "\n").encode()
        descriptor = os.open(self.receipts_path, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
        try:
            view = memoryview(line)
            while view:
                view = view[os.write(descriptor, view):]
            os.fsync(descriptor)
        finally:
            os.close(descriptor)


def sync(path):
    descriptor = os.open(path, os.O_RDONLY)
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def write_private(path, text):
    """Replace an owner-only file as a whole."""
    temporary = path.with_name(path.name + ".part")
    descriptor = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
        handle.write(text)
        handle.flush()
        os.fsync(handle.fileno())
    os.replace(temporary, path)
    sync(path.parent)


def write_list(out, key_version, receipts, unavailable):
    current = sum(1 for row in receipts if row["origin"] == "fetched")
    header = {
        "schema": SCHEMA, "key_version": key_version, "ok_file_ids": current,
        "objects": len(receipts), "unavailable": len(unavailable),
    }
    lines = [header]
    for row in receipts:
        lines.append({
            "type": "object", "object_ref": row["object_ref"],
            "slack_file_id": row["file_id"], "origin": row["origin"],
            "content_bytes": row["content_bytes"], "content_sha256": row["content_sha256"],
            "object_bytes": row["object_bytes"], "object_sha256": row["object_sha256"],
        })
    for file_id, reason in unavailable:
        lines.append({"type": "unavailable", "slack_file_id": file_id, "reason": reason})
    data = "".join(json.dumps(line, separators=(",", ":")) + "\n" for line in lines)
    write_private(out / "import.jsonl", data)


def separate(source, out):
    if source == out or source in out.parents or out in source.parents:
        raise Stop("output_overlaps_source")


def run(options):
    os.umask(0o077)
    if not KEY_VERSION.match(options.key_version):
        raise Stop("key_version_invalid")
    recipients = [read_recipient(options.service_recipient),
                  read_recipient(options.recovery_recipient)]
    if recipients[0] == recipients[1]:
        raise Stop("recipients_identical")
    source = Path(options.source).resolve(strict=True)
    out = Path(options.out).resolve()
    separate(source, out)
    out.mkdir(mode=0o700, parents=True, exist_ok=True)
    if stat.S_IMODE(out.stat().st_mode) != 0o700:
        raise Stop("output_not_private")
    with open(out / ".lock", "a") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError as error:
            raise Stop("already_running") from error
        # A list from an earlier run must not be sent after a failed one.
        (out / "import.jsonl").unlink(missing_ok=True)
        copy = None if options.copy is None else Path(options.copy).resolve()
        staging = Staging(out, recipients, options.age, copy)
        items, unavailable, pending, quarantine = plan(source)
        now, earlier = time.time(), staging.stored_records()
        due = (options.records == "now" or earlier is None
               or now - earlier[0] >= RECORD_INTERVAL_SECONDS)
        if not due:
            items = [item for item in items if item.origin != "manifest"]
        listed, errors, counts = [], collections.Counter(), collections.Counter()
        for item in items:
            counts[item.origin] += 1
            receipt = staging.receipts.get(item_key(item.origin, item.file_id, item.sha256))
            if receipt is not None:
                if not staging.holds(receipt):
                    errors["ciphertext_damaged"] += 1
                    continue
                counts["reused"] += 1
            elif staging.stored_as_current(item):
                counts["replaced_after_deletion"] += 1
                continue
            else:
                receipt, error = staging.encrypt(item)
                if error is not None:
                    errors[error] += 1
                    continue
                staging.receipts[item_key(item.origin, item.file_id, item.sha256)] = receipt
                counts["new"] += 1
            listed.append(receipt)
        records_age = 0
        if not due:
            records_age = max(0, int((now - earlier[0]) // 86400))
            for receipt in earlier[1]:
                counts["manifest"] += 1
                if staging.holds(receipt):
                    counts["reused"] += 1
                    listed.append(receipt)
                else:
                    errors["ciphertext_damaged"] += 1
        if not errors:
            write_list(out, options.key_version, listed, unavailable)
            if due:
                staging.keep_stored_records(
                    [row for row in listed if row["origin"] == "manifest"], now)
    print(
        "encrypt: current=%d superseded=%d quarantine=%d quarantine_files=%d "
        "quarantine_unmapped=%d records=%d records_age_days=%d new=%d reused=%d "
        "unavailable=%d pending=%d errors=%d result=%s"
        % (counts["fetched"], counts["superseded"], counts["quarantine"], *quarantine,
           counts["manifest"], records_age, counts["new"], counts["reused"], len(unavailable),
           pending,
           sum(errors.values()),
           "fail" if errors else "pass")
    )
    if counts["replaced_after_deletion"]:
        print("encrypt: replaced_after_deletion=%d" % counts["replaced_after_deletion"])
    if errors:
        print("encrypt: " + " ".join("%s=%d" % pair for pair in sorted(errors.items())))
    return 3 if errors else 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--source", required=True, help="fetch directory, read only")
    parser.add_argument("--out", required=True, help="separate directory for ciphertext")
    parser.add_argument("--copy", help="local copy that stored ciphertext is moved to")
    parser.add_argument("--service-recipient", required=True, help="file with one age1 key")
    parser.add_argument("--recovery-recipient", required=True, help="file with one age1 key")
    parser.add_argument("--key-version", required=True)
    parser.add_argument("--records", choices=("weekly", "now"), default="weekly",
                        help="when to store the record files")
    parser.add_argument("--age", default="age")
    options = parser.parse_args(argv)
    try:
        return run(options)
    except Stop as error:
        print("encrypt: error=%s" % error, file=sys.stderr)
        return 2
    except OSError:
        print("encrypt: error=io", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
