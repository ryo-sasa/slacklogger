#!/usr/bin/env python3
"""Write the list read by `slacklogger-attachments link-unresolved` (NixOS).

It reads the import list and the fetch records and changes neither.

  file lines   one per current version in the import list, with the name and
               type of the fetch record that stored exactly those bytes
  label lines  files without a current version whose reason is known:
               free_plan_hidden  listed by Slack without a URL (hidden by the
                                 free plan), from input/worklist.skipped.jsonl
               quarantined       a body was fetched and kept in quarantine

The tool ignores files that no message lists as unresolved. The output holds
file names and IDs: it is written owner-only to a new file, and is removed after
use. Standard output is counts only.
"""

import argparse
import json
import os
from pathlib import Path
import sys

SCHEMA = "slacklogger-attachment-link/1"
IMPORT_SCHEMA = "slacklogger-attachment-import/1"
HIDDEN_REASON = "hidden_no_url"


class ListError(Exception):
    pass


def rows(path):
    """Complete JSON lines. A last line without its newline is still being written."""
    with open(path, "rb") as handle:
        for line in handle:
            if not line.endswith(b"\n"):
                return
            if line.strip():
                try:
                    yield json.loads(line)
                except ValueError:
                    raise ListError("record_invalid") from None


def build(import_list, source):
    lines = rows(import_list)
    header = next(lines, None)
    if not header or header.get("schema") != IMPORT_SCHEMA:
        raise ListError("import_list_invalid")
    current, quarantined = {}, set()
    for line in lines:
        if line.get("type") != "object" or not line.get("slack_file_id"):
            continue
        if line["origin"] == "fetched":
            current[line["slack_file_id"]] = (line["content_sha256"], line["content_bytes"])
        elif line["origin"] == "quarantine":
            quarantined.add(line["slack_file_id"])
    if len(current) != header.get("ok_file_ids"):
        raise ListError("import_list_invalid")

    records = {}
    for row in rows(source / "manifest.jsonl"):
        file_id = row.get("file_id")
        stored = current.get(file_id)
        if stored and row.get("result") == "ok" and row.get("sha256") == stored[0]:
            records[file_id] = (row.get("original_name"), row.get("declared_mime"))
    files = []
    for file_id in sorted(current):
        name, mime = records.get(file_id, (None, None))
        if not isinstance(name, str) or not name.strip():
            raise ListError("record_missing")
        files.append({"type": "file", "slack_file_id": file_id, "name": name,
                      "mime_type": mime if isinstance(mime, str) else None,
                      "size_bytes": current[file_id][1]})

    labels = {file_id: "quarantined" for file_id in quarantined - set(current)}
    for row in rows(source / "input" / "worklist.skipped.jsonl"):
        file_id = row.get("file_id")
        if row.get("reason") == HIDDEN_REASON and file_id not in current:
            labels.setdefault(file_id, "free_plan_hidden")
    return files, [{"type": "label", "slack_file_id": file_id, "availability": labels[file_id]}
                   for file_id in sorted(labels)]


def write_new(path, text):
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(descriptor, "w", encoding="utf-8") as handle:
        handle.write(text)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--import-list", required=True, type=Path)
    parser.add_argument("--source", required=True, type=Path, help="the fetch directory")
    parser.add_argument("--out", required=True, type=Path, help="a new file")
    options = parser.parse_args(argv)
    try:
        files, labels = build(options.import_list, options.source)
        header = {"schema": SCHEMA, "files": len(files), "labels": len(labels)}
        write_new(options.out, "".join(
            json.dumps(line, ensure_ascii=False) + "\n" for line in [header, *files, *labels]))
    except FileExistsError:
        print("link-list: error=output_exists", file=sys.stderr)
        return 2
    except (OSError, KeyError, TypeError, ListError) as error:
        code = str(error) if isinstance(error, ListError) else "input_unreadable"
        print("link-list: error=%s" % code, file=sys.stderr)
        return 1
    hidden = sum(line["availability"] == "free_plan_hidden" for line in labels)
    print("link-list: files=%d free_plan_hidden=%d quarantined=%d result=pass"
          % (len(files), hidden, len(labels) - hidden))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
