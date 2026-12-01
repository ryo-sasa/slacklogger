#!/usr/bin/env python3
"""対応付けを出力する（標準ライブラリのみ。manifest.jsonl から毎回作り直せる）。

出力（exports/ 配下、一時ファイルから置き換え）:
  file_to_blob.csv      file_id, sha256, blob_path, size_bytes, mime, result
                        （最新行。ok 以外は sha256 と blob_path が空）
  blob_to_refs.jsonl    sha256 ごとに1行。file_ids と、すべての refs
                        （file_id, channel_id, message_ts, thread_ts, source_ref）
  export_meta.json      件数と、元にした manifest の sha256

DBの添付参照との結合キーは (channel_id, message_ts, file_id)。移行先の入力にする。
"""
import argparse
import csv
import hashlib
import io
import json
import os
import sys
from collections import defaultdict
from datetime import datetime, timezone

import attlib as L


def export(root, out_dir=None):
    lay = L.Layout(root)
    out_dir = out_dir or lay.exports
    os.makedirs(out_dir, mode=0o700, exist_ok=True)
    with open(lay.manifest, "rb") as f:
        manifest_bytes = f.read()
    rows = [json.loads(line) for line in manifest_bytes.splitlines() if line.strip()]
    latest = L.latest_map(rows)
    fids = sorted(latest)

    # file_to_blob.csv
    buf = io.StringIO()
    w = csv.writer(buf, lineterminator="\n")
    w.writerow(["file_id", "sha256", "blob_path", "size_bytes", "mime", "result"])
    for fid in fids:
        r = latest[fid]
        ok = r.get("result") == "ok" and r.get("sha256")
        w.writerow([fid,
                    r.get("sha256") if ok else "",
                    r.get("blob_path") if ok else "",
                    r.get("size_bytes") if ok else "",
                    r.get("mime") or "" if ok else "",
                    r.get("result") or ""])
    L.write_bytes_atomic(os.path.join(out_dir, "file_to_blob.csv"), buf.getvalue().encode("utf-8"))

    # blob_to_refs.jsonl
    by_sha = defaultdict(lambda: {"file_ids": [], "refs": [], "size_bytes": None, "mime": None, "blob_path": None})
    for fid in fids:
        r = latest[fid]
        if r.get("result") != "ok" or not r.get("sha256"):
            continue
        entry = by_sha[r["sha256"]]
        entry["size_bytes"] = r.get("size_bytes")
        entry["mime"] = r.get("mime")
        entry["blob_path"] = r.get("blob_path")
        entry["file_ids"].append(fid)
        for ref in r.get("refs") or []:
            entry["refs"].append({
                "file_id": fid,
                "channel_id": ref.get("channel_id"),
                "message_ts": ref.get("message_ts"),
                "thread_ts": ref.get("thread_ts"),
                "source_ref": ref.get("source_ref"),
            })
    lines = []
    for sha in sorted(by_sha):
        e = by_sha[sha]
        lines.append(json.dumps({"sha256": sha, "blob_path": e["blob_path"], "size_bytes": e["size_bytes"],
                                 "mime": e["mime"], "file_ids": e["file_ids"], "refs": e["refs"]},
                                ensure_ascii=False, sort_keys=True) + "\n")
    L.write_bytes_atomic(os.path.join(out_dir, "blob_to_refs.jsonl"), "".join(lines).encode("utf-8"))

    meta = {
        "format_version": L.FORMAT_VERSION,
        "generated_at": datetime.now(timezone.utc).isoformat(timespec="seconds"),
        "manifest_sha256": hashlib.sha256(manifest_bytes).hexdigest(),
        "files": len(fids),
        "files_ok": sum(1 for fid in fids if latest[fid].get("result") == "ok"),
        "blobs": len(by_sha),
        "refs": sum(len(e["refs"]) for e in by_sha.values()),
        "join_key": ["channel_id", "message_ts", "file_id"],
    }
    L.write_json_atomic(os.path.join(out_dir, "export_meta.json"), meta)
    return meta


def main(argv=None):
    p = argparse.ArgumentParser(description="対応付けを exports/ に出力する")
    p.add_argument("--root", default=L.root_dir())
    p.add_argument("--out", default=None)
    a = p.parse_args(argv)
    try:
        meta = export(a.root, a.out)
    except (L.ManifestError, OSError, ValueError) as e:
        print("出力できない: %s" % type(e).__name__, file=sys.stderr)
        return 1
    print("export: files=%d files_ok=%d blobs=%d refs=%d" % (meta["files"], meta["files_ok"], meta["blobs"], meta["refs"]))
    return 0


if __name__ == "__main__":
    sys.exit(main())
