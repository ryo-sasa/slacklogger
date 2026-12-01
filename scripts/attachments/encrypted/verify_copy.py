#!/usr/bin/env python3
"""Check a copy of the encrypted attachment store against the ledger.

Standard input is the output of `slacklogger-attachments list`, piped from
07PC. Its plaintext digests are not written anywhere. For every listed object
the copy's ciphertext size and SHA-256 are checked. With --identity, every
object (or --sample N random ones) is also decrypted with the age CLI and the
plaintext is hashed in memory, never written to disk. The identity file is
only passed to age; this script does not read it. Comparing ciphertext alone
needs --ciphertext-only. The output is counts only.

With --source, the fetch directory is checked against the list as well, before
anything in it is deleted: every file in blobs/ and quarantine/ is read and its
content must be listed; every file ID and digest of the stored versions and of
the quarantined bodies must be listed together; and the current record files
must be listed.

With --set-aside-damaged, a copy whose ciphertext differs from the list is
renamed beside itself and kept, so that the next pull copies it again. Nothing
is deleted, and a copy that matches the list is never renamed.
"""

import argparse
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import random
import re
import secrets
import subprocess
import sys
import time

SCHEMA = "slacklogger-attachment-list/1"
CHUNK = 1 << 20
UUID = r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}"
OBJECT_PATH = re.compile(r"^(%s)/([0-9a-f]{2})/(%s)\.age$" % (UUID, UUID))
HEX64 = re.compile(r"^[0-9a-f]{64}$")
FILE_ID = re.compile(r"^[A-Za-z0-9_-]{1,64}$")
ORIGINS = {"fetched", "superseded", "quarantine", "manifest"}
FIELDS = {"path", "origin", "slack_file_id", "content_bytes", "content_sha256",
          "object_bytes", "object_sha256"}


def fetch_reader():
    """The reading rules of encrypt_for_import.py, next to this script."""
    path = Path(__file__).resolve().parent / "encrypt_for_import.py"
    spec = importlib.util.spec_from_file_location("encrypt_for_import", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class Stop(Exception):
    pass


def read_list(stream):
    lines = stream.read().split(b"\n")
    if lines[-1] != b"":
        raise Stop("list_truncated")
    try:
        header, *rows = [json.loads(line) for line in lines[:-1]]
    except (ValueError, TypeError) as error:
        raise Stop("list_invalid") from error
    if header.get("schema") != SCHEMA or header.get("objects") != len(rows):
        raise Stop("list_truncated")
    for row in rows:
        match = OBJECT_PATH.match(row.get("path", "")) if set(row) == FIELDS else None
        if (not match or match.group(3)[:2] != match.group(2)
                or row["origin"] not in ORIGINS
                or not (row["slack_file_id"] is None
                        or isinstance(row["slack_file_id"], str)
                        and FILE_ID.match(row["slack_file_id"]))
                or not HEX64.match(row["content_sha256"])
                or not HEX64.match(row["object_sha256"])):
            raise Stop("list_invalid")
    if len({row["path"] for row in rows}) != len(rows):
        raise Stop("list_invalid")
    return rows


def digest(handle):
    value, size = hashlib.sha256(), 0
    for chunk in iter(lambda: handle.read(CHUNK), b""):
        value.update(chunk)
        size += len(chunk)
    return value.hexdigest(), size


def decrypts_to(age, identity, path, row):
    process = subprocess.Popen(
        [age, "-d", "-i", identity, str(path)], stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
    )
    with process.stdout:
        measured = digest(process.stdout)
    return process.wait() == 0 and measured == (row["content_sha256"], row["content_bytes"])


def set_aside(path):
    """Rename a damaged copy without replacing any file. A network share may
    have no hard links, so this is a rename to a name that is checked first."""
    stamp = time.strftime("%Y%m%dT%H%M%SZ", time.gmtime())
    target = path.with_name("%s.damaged-%s-%s" % (path.name, stamp, secrets.token_hex(4)))
    if os.path.lexists(target):
        raise FileExistsError(target.name)
    os.rename(path, target)


def check(rows, root, identity, sample, age, damaged=None):
    counts = dict.fromkeys(
        ("present", "missing", "ciphertext_mismatch", "decrypted", "content_mismatch"), 0)
    intact = []
    for row in rows:
        path = root / row["path"]
        try:
            descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
        except FileNotFoundError:
            counts["missing"] += 1
            continue
        with os.fdopen(descriptor, "rb") as handle:
            measured = digest(handle)
        if measured != (row["object_sha256"], row["object_bytes"]):
            counts["ciphertext_mismatch"] += 1
            if damaged is not None:
                damaged.append(path)
            continue
        counts["present"] += 1
        intact.append((path, row))
    if identity is not None:
        chosen = intact
        if sample is not None and sample < len(intact):
            chosen = random.sample(intact, sample)
        for path, row in chosen:
            if decrypts_to(age, identity, path, row):
                counts["decrypted"] += 1
            else:
                counts["content_mismatch"] += 1
    listed = {row["path"] for row in rows}
    counts["unlisted_files"] = sum(
        1
        for base, _, names in os.walk(root)
        for name in names
        if name.endswith(".age")
        and (Path(base) / name).relative_to(root).as_posix() not in listed
    )
    return counts


def check_source(source, rows):
    """What the fetch directory holds that the list does not."""
    fetch = fetch_reader()
    try:
        snapshots = fetch.read_records(source)
        manifest = fetch.parse_rows(snapshots[fetch.MANIFEST])
        pairs = {(row.get("file_id"), row.get("sha256"))
                 for row in manifest if row.get("result") == "ok"}
        pairs |= {(file_id, sha)
                  for sha, ids in fetch.quarantine_owners(snapshots).items()
                  for file_id in ids}
        files = (fetch.regular_files(source / "blobs")
                 + fetch.regular_files(source / "quarantine"))
        contents = [fetch.file_sha256(path)[0] for path in files]
    except fetch.Stop as error:
        raise Stop("source_%s" % error) from error
    stored = {row["content_sha256"] for row in rows}
    stored_pairs = {(row["slack_file_id"], row["content_sha256"]) for row in rows}
    stored_records = {row["content_sha256"] for row in rows if row["origin"] == "manifest"}
    return {
        "source_files": len(contents),
        "source_files_missing": sum(sha not in stored for sha in contents),
        "source_pairs": len(pairs),
        "source_pairs_missing": len(pairs - stored_pairs),
        "records": len(snapshots),
        "records_missing": sum(
            hashlib.sha256(data).hexdigest() not in stored_records
            for data in snapshots.values()),
    }


def main(argv=None, stream=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", required=True, help="directory holding the copy")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--identity", help="age identity file used to decrypt")
    mode.add_argument("--ciphertext-only", action="store_true",
                      help="compare ciphertext without decrypting anything")
    parser.add_argument("--sample", type=int, help="decrypt only this many random objects")
    parser.add_argument("--source", help="fetch directory that must be fully listed")
    parser.add_argument("--set-aside-damaged", action="store_true",
                        help="rename copies that differ from the list, keeping them")
    parser.add_argument("--age", default="age")
    options = parser.parse_args(argv)
    if options.identity is None and not options.ciphertext_only:
        print("verify-copy: error=recovery_identity_missing result=fail")
        return 2
    if options.sample is not None and (options.sample < 1 or options.identity is None):
        parser.error("--sample needs a positive number and --identity")
    try:
        rows = read_list(stream or sys.stdin.buffer)
        damaged = []
        counts = check(rows, Path(options.root), options.identity, options.sample, options.age,
                       damaged)
        if options.source is not None:
            counts.update(check_source(Path(options.source).resolve(strict=True), rows))
        if options.set_aside_damaged:
            for path in damaged:
                set_aside(path)
            counts["set_aside"] = len(damaged)
    except Stop as error:
        print("verify-copy: error=%s result=fail" % error)
        return 3
    except OSError:
        print("verify-copy: error=io result=fail")
        return 1
    failed = (counts["missing"] + counts["ciphertext_mismatch"] + counts["content_mismatch"]
              + sum(value for name, value in counts.items() if name.endswith("_missing")))
    # An empty list proves nothing about the copy.
    failed += 0 if rows else 1
    print(
        "verify-copy: mode=%s objects=%d %s result=%s"
        % ("ciphertext_only" if options.ciphertext_only else "decrypt", len(rows),
           " ".join("%s=%d" % pair for pair in counts.items()),
           "fail" if failed else "pass")
    )
    return 3 if failed else 0


if __name__ == "__main__":
    raise SystemExit(main())
