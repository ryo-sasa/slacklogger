#!/usr/bin/env python3
"""manifest.jsonl から検索用の索引 index.sqlite を作り直す（標準ライブラリのみ）。

manifest.jsonl が正本。索引はいつでも作り直せる。最新の結果は同じ file_id の最後の行。
作成は index.sqlite.tmp に書いてから置き換えるので、途中で止まっても古い索引は壊れない。
"""
import argparse
import hashlib
import json
import os
import sqlite3
import sys
from datetime import datetime, timezone

import attlib as L

SCHEMA_SQL = """
CREATE TABLE files (
    file_id TEXT PRIMARY KEY,
    sha256 TEXT,
    result TEXT NOT NULL,
    error_kind TEXT,
    month TEXT,
    channel_id TEXT,
    message_ts TEXT,
    size_bytes INTEGER,
    mime TEXT,
    blob_path TEXT,
    seq INTEGER NOT NULL,
    run_id TEXT,
    worklist_row_id TEXT,
    worklist_sha256 TEXT,
    attempts INTEGER,
    downloaded_at TEXT
);
CREATE INDEX files_sha256 ON files(sha256);
CREATE INDEX files_result ON files(result);
CREATE INDEX files_month ON files(month);
CREATE INDEX files_channel ON files(channel_id, message_ts);
CREATE TABLE refs (
    file_id TEXT NOT NULL,
    channel_id TEXT,
    message_ts TEXT,
    thread_ts TEXT,
    source_ref TEXT,
    PRIMARY KEY (file_id, channel_id, message_ts)
);
CREATE INDEX refs_sha_key ON refs(channel_id, message_ts);
CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
"""


def text_value(value):
    """refs の値を索引の TEXT にする。収集の DB と書き出し由来の source_ref は辞書なので JSON の文字列にする。"""
    if isinstance(value, (dict, list)):
        return json.dumps(value, ensure_ascii=False, sort_keys=True)
    return value


def build(root, out_path=None):
    lay = L.Layout(root)
    out_path = out_path or lay.index
    rows = L.load_rows(lay.manifest)
    latest = L.latest_map(rows)
    tmp = out_path + ".tmp"
    if os.path.exists(tmp):
        os.unlink(tmp)
    con = sqlite3.connect(tmp)
    try:
        con.executescript(SCHEMA_SQL)
        file_rows = []
        ref_rows = []
        for fid, r in latest.items():
            file_rows.append((
                fid, r.get("sha256"), r.get("result"), r.get("error_kind"), r.get("month"),
                r.get("channel_id"), r.get("message_ts"), r.get("size_bytes"), r.get("mime"),
                r.get("blob_path"), int(r.get("seq", 0)), r.get("run_id"), r.get("worklist_row_id"),
                r.get("worklist_sha256"), r.get("attempts"), r.get("downloaded_at"),
            ))
            for ref in r.get("refs") or []:
                ref_rows.append((fid, ref.get("channel_id"), ref.get("message_ts"),
                                 ref.get("thread_ts"), text_value(ref.get("source_ref"))))
        con.executemany("INSERT INTO files VALUES (?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)", file_rows)
        con.executemany("INSERT OR IGNORE INTO refs VALUES (?,?,?,?,?)", ref_rows)
        with open(lay.manifest, "rb") as f:
            manifest_sha = hashlib.sha256(f.read()).hexdigest()
        meta = {
            "format_version": L.FORMAT_VERSION,
            "built_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
            "manifest_rows": str(len(rows)),
            "manifest_sha256": manifest_sha,
            "files": str(len(file_rows)),
            "refs": str(len(ref_rows)),
        }
        con.executemany("INSERT INTO meta VALUES (?,?)", list(meta.items()))
        con.commit()
    finally:
        con.close()
    with open(tmp, "rb+") as f:
        os.fsync(f.fileno())
    os.replace(tmp, out_path)
    os.chmod(out_path, 0o600)
    return meta


def main(argv=None):
    p = argparse.ArgumentParser(description="manifest.jsonl から index.sqlite を作り直す")
    p.add_argument("--root", default=L.root_dir())
    a = p.parse_args(argv)
    meta = build(a.root)
    print("index rebuilt: files=%s refs=%s manifest_rows=%s" % (meta["files"], meta["refs"], meta["manifest_rows"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
