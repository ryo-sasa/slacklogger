#!/usr/bin/env python3
"""worklist・manifest・blobs を突き合わせる照合ツール（読み取り専用、標準ライブラリのみ）。

数えるもの:
  (a) unfetched     worklist にあり（url あり）、manifest の最新行がない
  (b) missing / corrupt / size_mismatch_blob
                    manifest の ok 行の blob がない／sha256 が合わない／サイズが合わない
                    sha256 の再計算は --sample N（既定 0 = 行わない）か --full で行う
  (c) orphan        blobs にあるが、どの ok 行からも参照されない
  (d) duplicate_groups  同じ sha256 を複数の file_id が参照（重複排除の対応）
  (e) results       manifest の最新結果ごとの件数と、エラー種別の内訳
  (f) suspect_ok    control/suspect_ok.jsonl（隔離扱いの一覧、読むだけ）に載る file_id の内訳。
                    ok の数と判定（problems_total）には影響せず、表示と summary["suspect_ok"] で別に数える
  (g) notice_ok     control/notice_ok.jsonl（注意の印。ヘッダーのみの CSV など、取得済みだが監査用に区別する一覧、読むだけ）。
                    (f) と同じく、判定には影響せず summary["notice_ok"] で別に数える
出力: reports/reconcile-<日時>.json（件数）、reports/reconcile-<日時>.details.jsonl（ID付きの詳細）、標準出力（件数のみ）。
終了コード: 0 = 問題なし、2 = 問題あり、1 = 実行エラー。
"""
import argparse
import json
import os
import random
import re
import sys
from collections import Counter, defaultdict
from datetime import datetime

import attlib as L

SHA_RE = re.compile(r"^[0-9a-f]{64}$")


def ts_tag():
    return datetime.now().strftime("%Y%m%d-%H%M%S")


def walk_blobs(lay):
    """blobs/ 配下の、正しい名前の通常ファイルを (sha, path) で返す。名前がおかしいものは別に数える。"""
    found = {}
    misplaced = []
    if not os.path.isdir(lay.blobs):
        return found, misplaced
    for d in sorted(os.listdir(lay.blobs)):
        dp = os.path.join(lay.blobs, d)
        if not os.path.isdir(dp):
            misplaced.append(dp)
            continue
        for name in os.listdir(dp):
            p = os.path.join(dp, name)
            if not SHA_RE.match(name) or name[:2] != d or not os.path.isfile(p):
                misplaced.append(p)
                continue
            found[name] = p
    return found, misplaced


def hash_check(lay, rows_ok, mode, sample_n, seed=20261016):
    """ok 行の blob の sha256 を再計算する。戻り値: (確認件数, 不一致の (file_id, sha) のリスト)."""
    if mode == "none":
        return 0, []
    targets = rows_ok
    if mode == "sample":
        rnd = random.Random(seed)
        targets = rnd.sample(rows_ok, min(sample_n, len(rows_ok)))
    bad = []
    checked = 0
    for r in targets:
        p = os.path.join(lay.root, r["blob_path"])
        if not os.path.isfile(p):
            continue
        checked += 1
        if L.sha256_file(p) != r["sha256"]:
            bad.append(r)
    return checked, bad


SUSPECT_NAME = "suspect_ok.jsonl"
NOTICE_NAME = "notice_ok.jsonl"


def load_suspect(path):
    """隔離扱いの一覧（追記専用。ここでは読むだけ）。無ければ空。戻り値: ({file_id: 行}, 読めない行数)."""
    out, bad = {}, 0
    if not os.path.exists(path):
        return out, bad
    with open(path, "rb") as f:
        for line in f:
            if not line.strip():
                continue
            try:
                r = json.loads(line)
                if not isinstance(r, dict) or not r.get("file_id") or not SHA_RE.match(str(r.get("sha256", ""))):
                    raise ValueError("suspect_row")
            except ValueError:
                bad += 1
                continue
            out[r["file_id"]] = r
    return out, bad


def reconcile(root, mode="none", sample_n=0, out_dir=None):
    lay = L.Layout(root)
    details = []
    summary = {"schema": "attachment-reconcile/1", "format_version": L.FORMAT_VERSION,
               "checked_at": datetime.now().isoformat(timespec="seconds"), "hash_mode": mode}

    # 正本: manifest（追記専用）。壊れていれば止まる
    rows = L.load_rows(lay.manifest)
    latest = L.latest_map(rows)
    summary["manifest_rows"] = len(rows)
    summary["manifest_files"] = len(latest)

    # worklist
    wl_items, wl_sha = L.load_worklist(lay.worklist)
    wl_with_url = [it for it in wl_items if it.get("url")]
    summary["worklist_rows"] = len(wl_items)
    summary["worklist_without_url"] = len(wl_items) - len(wl_with_url)
    summary["worklist_sha256"] = wl_sha

    # (a) 未取得
    unfetched = [it for it in wl_with_url if it["file_id"] not in latest]
    for it in unfetched:
        details.append({"category": "unfetched", "file_id": it["file_id"], "priority": it.get("priority")})
    summary["a_unfetched"] = len(unfetched)

    # 取得済みの worklist 行が、いま渡されている worklist と同じ版か（情報のみ）
    stale_wl = sum(1 for fid, r in latest.items() if r.get("worklist_sha256") not in (None, wl_sha))
    summary["info_rows_from_other_worklist_version"] = stale_wl

    # (e) 結果の内訳
    results = Counter(r.get("result") for r in latest.values())
    kinds = Counter((r.get("result"), r.get("error_kind")) for r in latest.values() if r.get("result") != "ok")
    summary["e_results"] = dict(results)
    summary["e_non_ok_kinds"] = {"%s:%s" % (k[0], k[1] or "-"): v for k, v in kinds.most_common()}

    # (f) 疑わしい ok（隔離扱い）。一覧を読むだけ。ok の数と判定には含めたまま、別に数える
    suspect, suspect_bad = load_suspect(os.path.join(lay.control, SUSPECT_NAME))
    now_ok, not_ok_now, sha_bad = [], 0, 0
    for fid, s in suspect.items():
        cur = latest.get(fid)
        if cur is None or cur.get("result") != "ok":
            not_ok_now += 1
            continue
        now_ok.append(fid)
        if cur.get("sha256") != s["sha256"]:
            sha_bad += 1
        details.append({"category": "suspect_ok", "file_id": fid, "sha256": s["sha256"]})
    summary["suspect_ok"] = {"listed": len(suspect), "unreadable_lines": suspect_bad,
                             "now_ok": len(now_ok), "not_ok_now": not_ok_now, "sha256_mismatch": sha_bad}

    # (g) 注意の印（取得済みの一覧）。読むだけ。ok の数と判定には含めたまま、別に数える
    notice, notice_bad = load_suspect(os.path.join(lay.control, NOTICE_NAME))
    n_now_ok, n_not_ok_now, n_sha_bad = [], 0, 0
    for fid, s in notice.items():
        cur = latest.get(fid)
        if cur is None or cur.get("result") != "ok":
            n_not_ok_now += 1
            continue
        n_now_ok.append(fid)
        if cur.get("sha256") != s["sha256"]:
            n_sha_bad += 1
        details.append({"category": "notice_ok", "file_id": fid, "sha256": s["sha256"]})
    summary["notice_ok"] = {"listed": len(notice), "unreadable_lines": notice_bad,
                            "now_ok": len(n_now_ok), "not_ok_now": n_not_ok_now, "sha256_mismatch": n_sha_bad}

    # (b) ok 行の blob の存在・サイズ・sha256
    ok_rows = [r for r in latest.values() if r.get("result") == "ok" and r.get("sha256")]
    missing, size_bad = [], []
    present_ok = []
    for r in ok_rows:
        p = os.path.join(root, r["blob_path"]) if r.get("blob_path") else None
        if not p or not os.path.isfile(p):
            missing.append(r)
            details.append({"category": "missing", "file_id": r["file_id"], "sha256": r["sha256"]})
            continue
        if os.path.getsize(p) != r.get("size_bytes"):
            size_bad.append(r)
            details.append({"category": "size_mismatch_blob", "file_id": r["file_id"], "sha256": r["sha256"]})
        present_ok.append(r)
    summary["b_missing"] = len(missing)
    summary["b_size_mismatch_blob"] = len(size_bad)
    checked, corrupt = hash_check(lay, present_ok, mode, sample_n)
    for r in corrupt:
        details.append({"category": "corrupt", "file_id": r["file_id"], "sha256": r["sha256"]})
    summary["b_hash_checked"] = checked
    summary["b_corrupt"] = len(corrupt)

    # (c) 孤児 blob
    referenced = {r["sha256"] for r in ok_rows}
    blobs, misplaced = walk_blobs(lay)
    orphans = [sha for sha in blobs if sha not in referenced]
    for sha in orphans:
        details.append({"category": "orphan", "sha256": sha})
    summary["c_orphan"] = len(orphans)
    summary["c_misplaced_files"] = len(misplaced)
    summary["info_blob_files"] = len(blobs)

    # (d) 同じ sha256 を複数の file_id が参照
    by_sha = defaultdict(list)
    for r in ok_rows:
        by_sha[r["sha256"]].append(r["file_id"])
    groups = {sha: fids for sha, fids in by_sha.items() if len(fids) > 1}
    for sha, fids in groups.items():
        details.append({"category": "duplicate", "sha256": sha, "file_ids": fids})
    summary["d_duplicate_groups"] = len(groups)
    summary["d_duplicate_extra_file_ids"] = sum(len(v) - 1 for v in groups.values())

    problems = (len(unfetched) + len(missing) + len(size_bad) + len(corrupt) + len(orphans))
    summary["problems_total"] = problems
    summary["ok"] = problems == 0

    rep_dir = out_dir or lay.reports
    os.makedirs(rep_dir, mode=0o700, exist_ok=True)
    tag = ts_tag()
    base = os.path.join(rep_dir, "reconcile-%s" % tag)
    L.write_json_atomic(base + ".json", summary)
    L.write_bytes_atomic(base + ".details.jsonl",
                         "".join(json.dumps(d, ensure_ascii=False) + "\n" for d in details).encode("utf-8"))
    summary["report"] = base + ".json"
    return summary


def text(summary):
    keys = [
        ("worklist 行数", "worklist_rows"),
        ("manifest 行数（追記の総数）", "manifest_rows"),
        ("取得対象の file_id 数", "manifest_files"),
        ("(a) 未取得", "a_unfetched"),
        ("(b) blob の欠損", "b_missing"),
        ("(b) blob の sha256 不一致", "b_corrupt"),
        ("(b) blob のサイズ不一致", "b_size_mismatch_blob"),
        ("(b) sha256 を確認した件数", "b_hash_checked"),
        ("(c) 孤児 blob", "c_orphan"),
        ("(d) 重複 sha256 のグループ数", "d_duplicate_groups"),
        ("(d) 重複による余分な file_id 数", "d_duplicate_extra_file_ids"),
    ]
    lines = ["照合結果（%s、sha256確認: %s）" % (summary["checked_at"], summary["hash_mode"])]
    for label, key in keys:
        lines.append("  %-30s %s" % (label, summary[key]))
    lines.append("  (e) 最新結果: " + ", ".join("%s=%d" % kv for kv in summary["e_results"].items()))
    if summary["e_non_ok_kinds"]:
        lines.append("  (e) ok 以外の内訳: " + ", ".join("%s=%d" % kv for kv in summary["e_non_ok_kinds"].items()))
    sus = summary["suspect_ok"]
    lines.append("  (f) 疑わしい ok（隔離扱い・監査用、ok の数には含む）: 一覧 %d 件、最新が ok %d 件"
                 "（sha256 不一致 %d 件）、最新が ok でない %d 件" % (sus["listed"], sus["now_ok"],
                                                          sus["sha256_mismatch"], sus["not_ok_now"]))
    if sus["unreadable_lines"]:
        lines.append("      一覧の読めない行: %d 件" % sus["unreadable_lines"])
    nt = summary["notice_ok"]
    lines.append("  (g) 注意の印（取得済み・監査用、ok の数には含む）: 一覧 %d 件、最新が ok %d 件"
                 "（sha256 不一致 %d 件）、最新が ok でない %d 件" % (nt["listed"], nt["now_ok"],
                                                          nt["sha256_mismatch"], nt["not_ok_now"]))
    if nt["unreadable_lines"]:
        lines.append("      注意の一覧の読めない行: %d 件" % nt["unreadable_lines"])
    lines.append("  判定: %s（問題 %d 件）" % ("問題なし" if summary["ok"] else "問題あり", summary["problems_total"]))
    lines.append("  報告: %s" % summary.get("report", "-"))
    return "\n".join(lines)


def main(argv=None):
    p = argparse.ArgumentParser(description="worklist・manifest・blobs の照合（読み取り専用）")
    p.add_argument("--root", default=L.root_dir())
    g = p.add_mutually_exclusive_group()
    g.add_argument("--sample", type=int, default=0, metavar="N", help="blob の sha256 を N 件だけ再計算する")
    g.add_argument("--full", action="store_true", help="全件の sha256 を再計算する（時間がかかる）")
    a = p.parse_args(argv)
    mode = "full" if a.full else ("sample" if a.sample > 0 else "none")
    try:
        summary = reconcile(a.root, mode=mode, sample_n=a.sample)
    except (L.ManifestError, OSError, ValueError) as e:
        print("照合できない: %s" % type(e).__name__, file=sys.stderr)
        return 1
    print(text(summary))
    return 0 if summary["ok"] else 2


if __name__ == "__main__":
    sys.exit(main())
