#!/usr/bin/env python3
"""Move encrypted output that 07PC has stored into the local copy (NixOS).

NixOS keeps one ciphertext of each object. Standard input is the output of
`slacklogger-attachments list`, piped from 07PC. A staged ciphertext moves only
when the ledger lists its object name and the staged bytes have the listed size
and SHA-256. The move is a hard link under the path the copy uses, followed by
removing the staged name: no second copy is written, and nothing in the copy is
replaced. When the copy already holds the listed bytes, only the staged name is
removed. A staged name is removed only after the file in the copy and its
directory are on disk. Everything else stays where it is.

With --set-aside-damaged, a staged ciphertext that differs from the ledger is
renamed beside itself and kept, so that the next pull copies the stored one.

Exit status: 0 pass, 3 a ciphertext differs from the ledger, 1 the move could
not be done. The output is counts only.
"""

import argparse
import errno
import importlib.util
import os
from pathlib import Path
import re
import sys


def checker():
    """The list reader and the helpers of verify_copy.py, next to this script."""
    path = Path(__file__).resolve().parent / "verify_copy.py"
    spec = importlib.util.spec_from_file_location("verify_copy", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


VERIFY = checker()
STAGED = re.compile(r"^([0-9a-f]{2})/(%s)\.age$" % VERIFY.UUID)
COUNTS = ("staged", "moved", "already_in_copy", "unlisted", "staged_mismatch",
          "copy_mismatch")


def matches(path, row):
    """Whether a file has the listed ciphertext. None if there is no file."""
    try:
        descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW)
    except FileNotFoundError:
        return None
    with os.fdopen(descriptor, "rb") as handle:
        return VERIFY.digest(handle) == (row["object_sha256"], row["object_bytes"])


def sync(path):
    descriptor = os.open(path, os.O_RDONLY)
    try:
        os.fsync(descriptor)
    finally:
        os.close(descriptor)


def move(staged, destination, row, counts):
    present = matches(destination, row)
    if present is False:
        counts["copy_mismatch"] += 1
        return
    shard = destination.parent
    if present is None:
        for directory in (shard.parent, shard):
            directory.mkdir(mode=0o700, exist_ok=True)
        # A hard link never replaces a file.
        os.link(staged, destination)
    # The file, and each directory down to it, may be new: made here or by an
    # earlier pull that did not wait for the disk.
    for path in (destination, shard, shard.parent, shard.parents[1], shard.parents[2]):
        sync(path)
    os.unlink(staged)
    counts["moved" if present is None else "already_in_copy"] += 1


def run(rows, out, copy, set_aside, counts):
    # "<2 hex>/<uuid>.age", the name both layouts end with.
    listed = {row["path"].split("/", 1)[1]: row for row in rows}
    objects = out / "objects"
    for staged in sorted(objects.glob("*/*.age")):
        name = staged.relative_to(objects).as_posix()
        if not STAGED.match(name) or staged.is_symlink() or not staged.is_file():
            continue
        counts["staged"] += 1
        row = listed.get(name)
        if row is None:
            counts["unlisted"] += 1
        elif not matches(staged, row):
            counts["staged_mismatch"] += 1
            if set_aside:
                VERIFY.set_aside(staged)
        else:
            move(staged, copy / row["path"], row, counts)


def main(argv=None, stream=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--out", required=True, help="directory of the encrypted output")
    parser.add_argument("--copy", required=True, help="directory holding the local copy")
    parser.add_argument("--set-aside-damaged", action="store_true",
                        help="rename staged files that differ from the list, keeping them")
    options = parser.parse_args(argv)
    os.umask(0o077)
    counts = dict.fromkeys(COUNTS, 0)
    error = None
    try:
        # The whole list is read and checked before anything moves.
        rows = VERIFY.read_list(stream or sys.stdin.buffer)
        run(rows, Path(options.out).resolve(), Path(options.copy).resolve(strict=True),
            options.set_aside_damaged, counts)
    except VERIFY.Stop as stop:
        error = str(stop)
    except OSError as failure:
        error = "cross_device" if failure.errno == errno.EXDEV else "io"
    differing = counts["staged_mismatch"] + counts["copy_mismatch"]
    line = " ".join("%s=%d" % (name, counts[name]) for name in COUNTS)
    if options.set_aside_damaged:
        line += " set_aside=%d" % counts["staged_mismatch"]
    if error is not None:
        line += " error=%s" % error
    print("move: %s result=%s" % (line, "fail" if error or differing else "pass"))
    return 1 if error else 3 if differing else 0


if __name__ == "__main__":
    raise SystemExit(main())
