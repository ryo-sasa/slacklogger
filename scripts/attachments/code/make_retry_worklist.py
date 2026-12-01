#!/usr/bin/env python3
"""manifest の最新の結果が指定の種別の添付を、取り直すための worklist と file_id の一覧を作る。

取得担当は、恒久的な失敗（too_large など）と ok・skipped を飛ばす。取り直すときは、ここで作った2つを
--worklist と --refetch-file-ids に渡す。manifest・blobs には触れず、Slack にも接続しない。
URL は input/ の worklist から引く（日次の worklist-db-*.jsonl は新しい順、次に worklist.jsonl）。
日次の一覧は 14 日で消えるので、作った worklist が URL の控えにもなる。
control/canary.json があれば、確認用ファイルの行も入れる（取り直しの対象にはしない）。
標準出力は件数と大きさだけ（ID・URL・名前は出さない）。出力は 0600 で、既存のファイルは置き換えない。
使い方: make_retry_worklist.py --kind too_large [--label 20261126]
"""
import argparse
import glob
import json
import os
import re
import sys
import time

import attlib as L


def source_files(lay):
    daily = sorted(glob.glob(os.path.join(lay.input, "worklist-db-*.jsonl")), reverse=True)
    return daily + ([lay.worklist] if os.path.exists(lay.worklist) else [])


def find_rows(paths, wanted):
    """wanted の file_id ごとに、URL のある最初の行（paths の順に優先）を返す。"""
    found = {}
    for path in paths:
        with open(path, "rb") as f:
            for line in f:
                if not line.strip():
                    continue
                row = json.loads(line)
                fid = row.get("file_id")
                if fid in wanted and fid not in found and row.get("url"):
                    found[fid] = row
    return found


def canary_id(lay):
    try:
        with open(os.path.join(lay.control, "canary.json"), encoding="utf-8") as f:
            return json.load(f)["canary_file_id"]
    except (OSError, ValueError, KeyError, TypeError):
        return None


def write_new(path, text):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        f.write(text)
        f.flush()
        os.fsync(f.fileno())


def main(argv=None):
    ap = argparse.ArgumentParser(description="取り直す添付の worklist と file_id の一覧を作る")
    ap.add_argument("--root", default=L.root_dir())
    ap.add_argument("--kind", required=True, help="manifest の error_kind（例: too_large）")
    ap.add_argument("--label", default=time.strftime("%Y%m%d"))
    a = ap.parse_args(argv)
    if not re.fullmatch(r"[a-z0-9_]{1,40}", a.kind) or not re.fullmatch(r"[A-Za-z0-9_-]{1,40}", a.label):
        print("error=bad_argument", file=sys.stderr)
        return 1
    lay = L.Layout(a.root)
    latest = L.latest_map(L.load_rows(lay.manifest))
    targets = {fid: r for fid, r in latest.items() if r.get("error_kind") == a.kind and r.get("result") != "ok"}
    canary = canary_id(lay)
    found = find_rows(source_files(lay), set(targets) | ({canary} if canary else set()))
    listed = [fid for fid in targets if fid in found]
    if not listed:
        print("targets=%d with_url=0（作るものがない）" % len(targets))
        return 1
    listed.sort(key=lambda fid: (targets[fid].get("declared_size") or 0, fid))  # 小さい順に取る
    rows = []
    for priority, fid in enumerate(listed):
        row = {k: v for k, v in found[fid].items() if not k.startswith("_")}
        row["priority"] = priority
        rows.append(row)
    has_canary = bool(canary and canary in found and canary not in targets)
    if has_canary:
        row = {k: v for k, v in found[canary].items() if not k.startswith("_")}
        row["priority"] = len(rows)
        rows.append(row)
    worklist = os.path.join(lay.input, "worklist.retry-%s-%s.jsonl" % (a.kind, a.label))
    ids = os.path.join(lay.input, "refetch-ids.%s-%s.txt" % (a.kind, a.label))
    if os.path.exists(worklist) or os.path.exists(ids):
        print("error=output_exists（--label を変える）", file=sys.stderr)
        return 1
    write_new(worklist, "".join(json.dumps(r, ensure_ascii=False) + "\n" for r in rows))
    write_new(ids, "# %s の取り直し\n" % a.kind + "".join(fid + "\n" for fid in listed))
    sizes = [targets[fid].get("declared_size") or 0 for fid in listed]
    print("targets=%d listed=%d without_url=%d declared_bytes=%d max_bytes=%d canary_row=%s latest_canary=%s" % (
        len(targets), len(listed), len(targets) - len(listed), sum(sizes), max(sizes),
        "yes" if has_canary else "no",
        (latest.get(canary) or {}).get("result") if canary else None))
    print("worklist=%s" % os.path.relpath(worklist, a.root))
    print("refetch_ids=%s" % os.path.relpath(ids, a.root))
    return 0


if __name__ == "__main__":
    sys.exit(main())
