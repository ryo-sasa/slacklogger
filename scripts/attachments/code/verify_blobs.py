#!/usr/bin/env python3
"""blobs/ の定期検証（読み取り専用、標準ライブラリのみ）。

ok 行の blob について、存在・サイズ・sha256 を確認する。
  --sample N（既定 500）: N 件を無作為に選んで sha256 を再計算
  --full               : 全件の sha256 を再計算（時間がかかる。月1回程度を想定）
結果は reports/verify-<日時>.json に書く。不一致があれば終了コード 2。
systemd タイマーのひな形は systemd/slack-attachment-verify.timer（有効化はしていない）。
"""
import argparse
import os
import sys
from datetime import datetime

import attlib as L
import reconcile as R


def verify(root, mode, sample_n):
    lay = L.Layout(root)
    rows = L.load_rows(lay.manifest)
    latest = L.latest_map(rows)
    ok_rows = [r for r in latest.values() if r.get("result") == "ok" and r.get("sha256")]
    present, missing, size_bad = [], 0, 0
    for r in ok_rows:
        p = os.path.join(root, r.get("blob_path") or "")
        if not r.get("blob_path") or not os.path.isfile(p):
            missing += 1
            continue
        if os.path.getsize(p) != r.get("size_bytes"):
            size_bad += 1
            continue
        present.append(r)
    checked, corrupt = R.hash_check(lay, present, mode, sample_n)
    summary = {
        "schema": "attachment-verify/1",
        "format_version": L.FORMAT_VERSION,
        "checked_at": datetime.now().isoformat(timespec="seconds"),
        "mode": mode,
        "ok_rows": len(ok_rows),
        "missing": missing,
        "size_mismatch": size_bad,
        "hash_checked": checked,
        "corrupt": len(corrupt),
        "ok": missing == 0 and size_bad == 0 and len(corrupt) == 0,
    }
    os.makedirs(lay.reports, mode=0o700, exist_ok=True)
    tag = datetime.now().strftime("%Y%m%d-%H%M%S")
    path = os.path.join(lay.reports, "verify-%s.json" % tag)
    # 不一致の file_id は、利用者の私有ディスク内の詳細ファイルにだけ書く（報告JSONにはIDを入れない）
    if corrupt or missing or size_bad:
        detail = os.path.join(lay.reports, "verify-%s.details.jsonl" % tag)
        import json
        lines = []
        for r in corrupt:
            lines.append({"category": "corrupt", "file_id": r["file_id"], "sha256": r["sha256"]})
        L.write_bytes_atomic(detail, "".join(json.dumps(x) + "\n" for x in lines).encode("utf-8"))
    L.write_json_atomic(path, summary)
    summary["report"] = path
    return summary


def main(argv=None):
    p = argparse.ArgumentParser(description="blobs の定期検証（読み取り専用）")
    p.add_argument("--root", default=L.root_dir())
    g = p.add_mutually_exclusive_group()
    g.add_argument("--sample", type=int, default=500, metavar="N")
    g.add_argument("--full", action="store_true")
    a = p.parse_args(argv)
    mode = "full" if a.full else "sample"
    try:
        s = verify(a.root, mode, a.sample)
    except (L.ManifestError, OSError, ValueError) as e:
        print("検証できない: %s" % type(e).__name__, file=sys.stderr)
        return 1
    print("verify(%s): ok_rows=%d missing=%d size_mismatch=%d hash_checked=%d corrupt=%d -> %s"
          % (mode, s["ok_rows"], s["missing"], s["size_mismatch"], s["hash_checked"], s["corrupt"],
             "問題なし" if s["ok"] else "問題あり"))
    return 0 if s["ok"] else 2


if __name__ == "__main__":
    sys.exit(main())
