#!/usr/bin/env python3
"""Make the fetch list for attachments whose size changed (runs on NixOS).

The targets come from `slacklogger-attachments refetch-ids` on 07PC: the Slack
file IDs that were published once, are not ready now, and have no stored
version of their current size. It runs that command itself, so that a failed
connection is never read as an empty list. Their current URLs come from the
remote worklist script that the daily fetch uses (a read-only database query
and files.info on 07PC). Writes two owner-only files in input/ of the fetch
directory and never replaces one:

  worklist.refetch-<label>.jsonl   the rows of the targets that have a URL,
                                   and the fetcher's check file if known
  refetch-ids.refetch-<label>.txt  the target IDs, for --refetch-file-ids

The output is counts and these two names. The fetch is not started.
"""

import argparse
import importlib.util
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
import time

LABEL = re.compile(r"^[A-Za-z0-9_-]{1,40}$")
SINCE = re.compile(r"^\d{4}-\d{2}-\d{2}$")
REMOTE_DIRECTORY = re.compile(r"^[A-Za-z0-9/._-]{1,200}$")
MAX_TARGETS = 10_000


def fetch_reader():
    """The reading rules of encrypt_for_import.py, next to this script."""
    path = Path(__file__).resolve().parent / "encrypt_for_import.py"
    spec = importlib.util.spec_from_file_location("encrypt_for_import", path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class Stop(Exception):
    """A fixed category that ends the run before a list is written."""


def remote(options, step, command, data=b""):
    """ssh errors can name the host, so only the step and exit status are kept."""
    done = subprocess.run(
        ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=20", options.remote_host,
         command], input=data, capture_output=True)
    if done.returncode != 0:
        raise Stop("remote_%s exit=%d" % (step, done.returncode))
    return done.stdout


def read_targets(options, fetch):
    output = remote(options, "targets", options.remote_command + " refetch-ids")
    targets = output.decode("ascii", "strict").split()
    if len(targets) > MAX_TARGETS or not all(fetch.FILE_ID.match(value) for value in targets):
        raise Stop("target_list_invalid")
    return list(dict.fromkeys(targets))


def remote_worklist(options, skip):
    """Run the daily fetch's worklist script on the remote host for every file
    except those in `skip`, and return its output."""
    stamp = "refetch-%s" % secrets.token_hex(8)
    directory = options.remote_directory
    names = "%s/skip-%s.ids %s/out-%s.jsonl" % (directory, stamp, directory, stamp)

    try:
        remote(options, "skip", "umask 077; cat > %s/skip-%s.ids" % (directory, stamp),
               "".join(value + "\n" for value in sorted(skip)).encode())
        remote(options, "worklist", "python3 -I %s/make_worklist.py --since %s "
               "--skip-ids %s/skip-%s.ids --out %s/out-%s.jsonl"
               % (directory, options.since, directory, stamp, directory, stamp))
        return remote(options, "read", "cat %s/out-%s.jsonl" % (directory, stamp))
    finally:
        try:
            remote(options, "cleanup", "rm -f -- " + names)
        except Stop as error:
            print("refetch-list: warning=%s" % error, file=sys.stderr)


def check_row(source, targets):
    """The fetcher's check file with a URL from the newest local worklist."""
    try:
        canary = json.loads((source / "control" / "canary.json").read_text("utf-8"))
        canary = canary["canary_file_id"]
    except (OSError, ValueError, KeyError, TypeError):
        return None
    if canary in targets:
        return None
    paths = sorted((source / "input").glob("worklist-db-*.jsonl"), reverse=True)
    for path in paths + [source / "input" / "worklist.jsonl"]:
        if path.is_file():
            for line in path.read_bytes().splitlines():
                row = json.loads(line) if line.strip() else {}
                if row.get("file_id") == canary and row.get("url"):
                    return row
    return None


def write_new(path, text):
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
        handle.write(text)
        handle.flush()
        os.fsync(handle.fileno())


def run(options):
    fetch = fetch_reader()
    if not LABEL.match(options.label) or not SINCE.match(options.since):
        raise Stop("argument_invalid")
    if (not REMOTE_DIRECTORY.match(options.remote_directory)
            or options.remote_host.startswith("-") or not options.remote_command):
        raise Stop("argument_invalid")
    source = Path(options.root).resolve(strict=True)
    worklist = source / "input" / ("worklist.refetch-%s.jsonl" % options.label)
    ids = source / "input" / ("refetch-ids.refetch-%s.txt" % options.label)
    if worklist.exists() or ids.exists():
        raise Stop("output_exists")
    targets = read_targets(options, fetch)
    if not targets:
        print("refetch-list: targets=0 result=nothing_to_fetch")
        return 0
    manifest = fetch.parse_rows(fetch.complete_lines((source / fetch.MANIFEST).read_bytes()))
    known = {row.get("file_id") for row in manifest if isinstance(row.get("file_id"), str)}
    output = remote_worklist(options, {value for value in known if fetch.FILE_ID.match(value)}
                             - set(targets))
    found = {}
    for row in fetch.parse_rows(output):
        if row.get("file_id") in targets and row.get("url"):
            found.setdefault(row["file_id"], row)
    listed = [value for value in targets if value in found]
    rows = [found[value] for value in listed]
    check = check_row(source, set(targets)) if listed else None
    counts = "targets=%d listed=%d without_url=%d check_row=%s" % (
        len(targets), len(listed), len(targets) - len(listed), "yes" if check else "no")
    if not listed:
        print("refetch-list: %s result=no_url" % counts)
        return 3
    if check:
        rows.append({key: value for key, value in check.items() if not key.startswith("_")})
    write_new(worklist, "".join(
        json.dumps(dict(row, priority=number), ensure_ascii=False) + "\n"
        for number, row in enumerate(rows)))
    write_new(ids, "".join(value + "\n" for value in listed))
    print("refetch-list: %s result=pass" % counts)
    print("refetch-list: worklist=input/%s ids=input/%s" % (worklist.name, ids.name))
    return 0


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--root", required=True, help="fetch directory")
    parser.add_argument("--label", default=time.strftime("%Y%m%d-%H%M%S"))
    parser.add_argument("--since", default="2026-08-01",
                        help="oldest message month, as in the daily fetch")
    parser.add_argument("--remote-host",
                        default=os.environ.get("SLACK_ATTACH_REMOTE_HOST", "slacklogger-wsl"))
    parser.add_argument("--remote-command",
                        default=os.environ.get("SLACK_ATTACH_REMOTE_COMMAND"),
                        help="slacklogger-attachments with its config, run on the remote host")
    parser.add_argument("--remote-directory", default="attachment-worklist-db",
                        help="where make_worklist.py is on the remote host")
    options = parser.parse_args(argv)
    try:
        return run(options)
    except Stop as error:
        print("refetch-list: error=%s" % error, file=sys.stderr)
        return 2
    except UnicodeDecodeError:
        print("refetch-list: error=target_list_invalid", file=sys.stderr)
        return 2
    except OSError:
        print("refetch-list: error=io", file=sys.stderr)
        return 1
    except Exception as error:
        # The reader's Stop carries a fixed category. Anything else shows its type only.
        name = type(error).__name__
        print("refetch-list: error=%s" % (error if name == "Stop" else name), file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
