#!/usr/bin/env python3
"""見張りの結果に基づき、PAUSE ファイルを作る（標準ライブラリのみ）。

AI（monitor_haiku.sh）は書き込み・Bash・SSH を持たない。AI の報告の最後の行
  VERDICT: {"verdict": "ok|warn|pause", "reason": "..."}
だけを、--from-report で読む。PAUSE を作るのは、次のどちらかで、かつ判定が新しいときだけ:
  (1) monitor_check の結果が critical
  (2) AI が pause と言い、かつ monitor_check が warn 以上
PAUSE は作るだけ。消すのは人（再開は PAUSE の削除）。STOP には触れない。
"""
import argparse
import json
import os
import re
import sys
import time

import attlib as L

VERDICT_RE = re.compile(r"^VERDICT:\s*(\{.*\})\s*$", re.MULTILINE)
MAX_AGE_CHECK = 45 * 60
MAX_AGE_AI = 2 * 3600


def extract_verdict(report_path, now):
    try:
        with open(report_path, encoding="utf-8") as f:
            text = f.read()
    except OSError:
        return None
    matches = VERDICT_RE.findall(text)
    if not matches:
        return None
    try:
        v = json.loads(matches[-1])
    except ValueError:
        return None
    if v.get("verdict") not in ("ok", "warn", "pause"):
        return None
    v["report"] = os.path.basename(report_path)
    v["extracted_epoch"] = now
    return v


def apply(root, from_report=None, now=None):
    lay = L.Layout(root)
    now = now or time.time()
    log = []
    check = None
    try:
        with open(os.path.join(lay.monitor, "last_check.json"), encoding="utf-8") as f:
            check = json.load(f)
    except (OSError, ValueError):
        log.append("last_check.json を読めない。何もしない")
    fresh_check = check is not None and now - check.get("checked_at_epoch", 0) <= MAX_AGE_CHECK
    if check is not None and not fresh_check:
        log.append("last_check.json が古い。判定しない")

    ai = None
    if from_report:
        ai = extract_verdict(from_report, now)
        if ai is not None:
            L.write_json_atomic(os.path.join(lay.monitor, "verdict.json"), ai)
        else:
            log.append("AI の VERDICT 行がない、または不正")

    action = "none"
    if fresh_check and not os.path.exists(lay.pause):
        cv = check.get("verdict")
        ai_fresh = ai is not None and now - ai.get("extracted_epoch", 0) <= MAX_AGE_AI
        reason = None
        if cv == "critical":
            reason = "monitor_check: critical"
        elif ai_fresh and ai.get("verdict") == "pause" and cv in ("warn", "critical"):
            reason = "AI pause + monitor_check %s" % cv
        if reason:
            doc = {"created_at": L.now_iso(), "reason": reason, "by": "monitor_apply"}
            L.write_json_atomic(lay.pause, doc)
            action = "PAUSE created"
    elif os.path.exists(lay.pause):
        action = "PAUSE already present"
    log.append("action=%s check=%s ai=%s" % (action, check.get("verdict") if check else None,
                                             ai.get("verdict") if ai else None))
    line = "%s %s\n" % (L.now_iso(), "; ".join(log))
    with open(os.path.join(lay.monitor, "apply.log"), "a", encoding="utf-8") as f:
        f.write(line)
    return action


def main(argv=None):
    p = argparse.ArgumentParser(description="PAUSE の作成（決定論的な条件に限る）")
    p.add_argument("--root", default=L.root_dir())
    p.add_argument("--from-report", default=None, help="AI の報告ファイル（最後の VERDICT 行を読む）")
    a = p.parse_args(argv)
    action = apply(a.root, a.from_report)
    print("apply: %s" % action)
    return 0


if __name__ == "__main__":
    sys.exit(main())
