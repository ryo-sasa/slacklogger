#!/usr/bin/env python3
"""見張りの判定（決定論的、読み取り専用、標準ライブラリのみ）。

status.json、control/ の印、logs/fetcher.log の末尾（種別の度数のみ）を読み、
monitor/last_check.json に ok / warn / critical を書く。ID・URL・ファイル名は読まず、書かない。

規則:
  stale_status      state=running で、status.json の更新が 300 秒以上止まっている          critical
  throughput_drop   起動から1時間以上、直近1時間の件数/分が、全体の件数/分の25%未満           warn
  error_rate        直近200件から skipped・隔離・永続失敗を除いた件の ok 以外が 5% 超          warn/critical
                    （50% 以上で critical。件数が50件未満なら判定しない）
  quarantine        直近200件の隔離（内容の確認が必要。ok に数えない）の件数・種別、末尾の連続       ok（記録のみ）
                    直近200件の90%以上が隔離で、かつ末尾の連続が100件以上なら warn（critical にはしない）
  permanent_ratio   直近200件の永続失敗（404 など。取り直しても変わらない）の件数・種別         ok（記録のみ）
  disk_low          ディスクの空きが --disk-min-gib 未満 critical、その2倍未満 warn           warn/critical
  pause_present    control/PAUSE がある                                                   warn
  stop_present     control/STOP がある                                                    warn
  stopped_reason   control/STOPPED_reason.json がある（70/71/75 など）                     critical
  integrity        reconcile の最新報告の、blob の欠損・sha256 不一致・サイズ不一致、        critical
                   確認用・注意の印の sha256 不一致。台帳の破損で止まった（manifest_corrupt）
  log_kinds        ログ末尾の種別の度数（情報。判定には使わない）

永続失敗の定義は attlib.is_permanent（fetcher と同じ）。永続失敗は失敗率に数えない。
kind が無い古い形式の status.json では、すべての失敗を数える（従来どおり）。
隔離（quarantined）は失敗率にも critical にも数えない。隔離の上限（連続500件）は fetcher が止める。
"""
import argparse
import json
import os
import re
import sys
import time
from collections import Counter

import attlib as L

LEVEL_RANK = {"ok": 0, "warn": 1, "critical": 2}
KIND_RE = re.compile(r" kind=(\S+)")
QUAR_STREAK_WARN = 100  # 隔離が末尾でこの件数続いていて、かつ
QUAR_SHARE_WARN = 0.9  # 直近の結果の隔離がこの割合以上なら warn（critical にはしない）


def is_permanent_failure(kind):
    """取り直しても結果が変わらない失敗。ok と skipped は失敗ではないので対象外。
    kind が None（古い形式）のときは False になり、その失敗は数える。"""
    return kind not in (None, "ok", "skipped") and L.is_permanent(kind)


def failure_window(st):
    """直近の結果を (result, kind) の組にする（skipped は除く）。
    recent_results と recent_kinds は fetcher が同時に追加するので、長さが合わないときは kind を無しとみなす。"""
    results = st.get("recent_results") or []
    kinds = st.get("recent_kinds") or []
    if len(kinds) != len(results):
        kinds = [None] * len(results)
    return [(r, k) for r, k in zip(results, kinds) if r != "skipped"]


def read_json(path):
    try:
        with open(path, encoding="utf-8") as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


def tail_lines(path, n=2000):
    if not os.path.exists(path):
        return []
    size = os.path.getsize(path)
    with open(path, "rb") as f:
        f.seek(max(0, size - 512 * 1024))
        data = f.read()
    return data.decode("utf-8", "replace").splitlines()[-n:]


def integrity_counts(root):
    """reconcile の最新の報告（reports/reconcile-*.json の最後）から、整合エラーの件数だけを読む。
    報告がなければ None。ID・ファイル名・内容は読まない。"""
    d = os.path.join(root, "reports")
    try:
        names = sorted(n for n in os.listdir(d) if n.startswith("reconcile-") and n.endswith(".json"))
    except OSError:
        return None
    if not names:
        return None
    doc = read_json(os.path.join(d, names[-1]))
    if not isinstance(doc, dict) or doc.get("schema") != "attachment-reconcile/1":
        return None

    def cnt(*path):
        cur = doc
        for p in path:
            cur = cur.get(p) if isinstance(cur, dict) else None
        return cur if isinstance(cur, int) and not isinstance(cur, bool) else 0

    return {
        "blob欠損": cnt("b_missing"),
        "blobのsha256不一致": cnt("b_corrupt"),
        "blobのサイズ不一致": cnt("b_size_mismatch_blob"),
        "確認用・注意の印のsha256不一致": cnt("suspect_ok", "sha256_mismatch") + cnt("notice_ok", "sha256_mismatch"),
    }


def check(root, disk_min_gib=50.0, now=None):
    lay = L.Layout(root)
    now = now or time.time()
    findings = []

    def add(rule, level, detail):
        findings.append({"rule": rule, "level": level, "detail": detail})

    st = read_json(lay.status)
    if st is None:
        add("status_unreadable", "critical", "status.json を読めない（取得担当が動いていない可能性）")
    else:
        state = st.get("state")
        updated = st.get("updated_epoch") or 0
        age = now - updated
        if state == "running" and age > 300:
            add("stale_status", "critical", "状態が %d 秒更新されていない" % int(age))
        started = st.get("started_epoch") or now
        run_hours = (now - started) / 3600.0
        per_min = (st.get("throughput") or {}).get("items_per_min") or 0.0
        per_min_1h = (st.get("throughput") or {}).get("items_per_min_last_hour") or 0.0
        if state == "running" and run_hours >= 1.0 and per_min > 0 and per_min_1h < 0.25 * per_min:
            add("throughput_drop", "warn",
                "直近1時間 %.2f 件/分、全体 %.2f 件/分（25%%未満）" % (per_min_1h, per_min))
        if str(st.get("reason") or "").startswith("manifest_corrupt"):
            add("integrity", "critical", "台帳（manifest）の破損で止まった（終了コード %s）" % st.get("last_exit_code"))
        window = failure_window(st)
        # 隔離は ok に数えず、失敗率にも入れない（件数の上限は fetcher が止める）
        judged = [(r, k) for r, k in window if r != "quarantined" and not is_permanent_failure(k)]
        permanent = [k for r, k in window if is_permanent_failure(k)]
        if len(judged) >= 50:
            bad = sum(1 for r, _ in judged if r != "ok")
            rate = bad / len(judged)
            if rate >= 0.5:
                add("error_rate", "critical", "隔離と永続失敗を除く直近%d件の失敗率 %.0f%%" % (len(judged), rate * 100))
            elif rate > 0.05:
                add("error_rate", "warn", "隔離と永続失敗を除く直近%d件の失敗率 %.0f%%" % (len(judged), rate * 100))
        quar = [(r, k) for r, k in window if r == "quarantined"]
        if quar:
            streak = 0
            for r, _ in reversed(window):
                if r != "quarantined":
                    break
                streak += 1
            share = len(quar) / len(window)
            kinds_q = ", ".join("%s=%d" % (k or "不明", n) for k, n in Counter(k for _, k in quar).most_common(5))
            detail = "直近%d件のうち隔離 %d件（%.0f%%、種別 %s）。末尾の連続 %d件" % (
                len(window), len(quar), share * 100, kinds_q, streak)
            if share >= QUAR_SHARE_WARN and streak >= QUAR_STREAK_WARN:
                add("quarantine", "warn", detail + "。隔離が続いている。内容を確認する（fetcher の上限で止まる前に）")
            else:
                add("quarantine", "ok", detail + "（記録のみ。ok には数えない）")
        if window:
            top = ", ".join("%s=%d" % kv for kv in Counter(permanent).most_common(5)) or "なし"
            add("permanent_ratio", "ok",
                "直近%d件のうち永続失敗 %d件（%s）。失敗率の判定に使った件数 %d（記録のみ）"
                % (len(window), len(permanent), top, len(judged)))
        free = st.get("disk_free_gib")
        if free is not None:
            if free < disk_min_gib:
                add("disk_low", "critical", "ディスクの空き %.1f GiB（閾値 %.1f）" % (free, disk_min_gib))
            elif free < 2 * disk_min_gib:
                add("disk_low", "warn", "ディスクの空き %.1f GiB（閾値の2倍未満）" % free)

    if os.path.exists(lay.pause):
        add("pause_present", "warn", "PAUSE がある（一時停止中）")
    if os.path.exists(lay.stop):
        add("stop_present", "warn", "STOP がある（停止済み）")
    stopped = read_json(lay.stopped)
    if stopped is not None:
        add("stopped_reason", "critical", "停止理由あり: 終了コード %s、%s"
            % (stopped.get("exit_code"), stopped.get("reason")))
    integ = integrity_counts(root)
    if integ is not None:
        bad_items = ["%s %d件" % (name, n) for name, n in integ.items() if n]
        if bad_items:
            add("integrity", "critical", "整合エラー（reconcile の最新報告）: " + "、".join(bad_items))

    kinds = Counter()
    for line in tail_lines(os.path.join(lay.logs, "fetcher.log")):
        m = KIND_RE.search(line)
        if m:
            kinds[m.group(1)] += 1
    if kinds:
        add("log_kinds", "ok", "ログ末尾の種別: " + ", ".join("%s=%d" % kv for kv in kinds.most_common(8)))

    worst = "ok"
    for f in findings:
        if LEVEL_RANK[f["level"]] > LEVEL_RANK[worst]:
            worst = f["level"]
    summary = {
        "schema": "attachment-monitor-check/1",
        "checked_at_epoch": now,
        "verdict": worst,
        "findings": findings,
        "status": {
            "state": st.get("state") if st else None,
            "processed_this_run": st.get("processed_this_run") if st else None,
            "remaining": st.get("remaining") if st else None,
            "current_month": st.get("current_month") if st else None,
            "updated_epoch": st.get("updated_epoch") if st else None,
        },
    }
    os.makedirs(lay.monitor, mode=0o700, exist_ok=True)
    L.write_json_atomic(os.path.join(lay.monitor, "last_check.json"), summary)
    return summary


def main(argv=None):
    p = argparse.ArgumentParser(description="見張りの決定論的な判定（読み取り専用）")
    p.add_argument("--root", default=L.root_dir())
    p.add_argument("--disk-min-gib", type=float, default=50.0)
    a = p.parse_args(argv)
    s = check(a.root, a.disk_min_gib)
    print("monitor: %s (%s)" % (s["verdict"], "; ".join("%s:%s" % (f["rule"], f["level"]) for f in s["findings"]) or "指摘なし"))
    return 0


if __name__ == "__main__":
    sys.exit(main())
