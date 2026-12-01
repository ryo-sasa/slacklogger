#!/usr/bin/env python3
"""NixOS 上の試験。偽の取得先（mock_wsl.py）だけを使い、Slack には接続しない。

試験の場所は ~/slack-attachments-test/ 配下だけ（本番の ~/slack-attachments/ には触れない）。
実行: python3 tests/run_tests.py  （終了コード 0 = 全件合格）
"""
import json
import os
import shutil
import signal
import sqlite3
import stat
import subprocess
import sys
import time

HERE = os.path.dirname(os.path.abspath(__file__))
CODE = os.path.join(HERE, "..", "code")
MOCK = os.path.join(HERE, "mock_wsl.py")
PY = sys.executable
HOME = os.path.expanduser("~")
TEST_BASE = os.path.join(HOME, "slack-attachments-test")
sys.path.insert(0, CODE)

import attlib as L  # noqa: E402
import reconcile as R  # noqa: E402
import export_mapping as E  # noqa: E402
import rebuild_index as RI  # noqa: E402
import verify_blobs as V  # noqa: E402

RESULTS = []


def check(name, cond, detail=""):
    RESULTS.append((name, bool(cond), detail))
    print("%s %s %s" % ("PASS" if cond else "FAIL", name, detail))


def fresh(name):
    root = os.path.join(TEST_BASE, name)
    assert root.startswith(TEST_BASE + os.sep)
    if os.path.exists(root):
        shutil.rmtree(root)
    os.makedirs(os.path.join(root, "input"), mode=0o700)
    os.makedirs(os.path.join(root, "control"), mode=0o700)
    return root


def make_rows(prefix, n, start=0, size_base=100):
    rows = []
    for i in range(n):
        fid = "%s%04d" % (prefix, i)
        rows.append({
            "file_id": fid,
            "url": "https://files.slack.com/files-pri/T0TEST-F0%s/%s.bin" % (prefix, fid),
            "visibility": "visible", "source": "test",
            "declared_name": "%s.bin" % fid,
            "declared_size": size_base + (i * 37) % 900,
            "declared_mime": "application/octet-stream",
            "month": "2024-%02d" % ((i % 12) + 1),
            "priority": start + i,
            "refs": [{"channel_id": "C0TEST", "channel_name": "test-channel",
                      "message_ts": "1700000000.%06d" % (start + i), "thread_ts": None,
                      "user": "U0TEST", "permalink": "https://example.invalid/%d" % i,
                      "source_ref": "src-%s-%d" % (prefix, i)}],
        })
    return rows


def write_worklist(root, rows):
    path = os.path.join(root, "input", "worklist.jsonl")
    with open(path, "w", encoding="utf-8") as f:
        for r in rows:
            f.write(json.dumps(r, ensure_ascii=False) + "\n")
    return path


def write_scenario(root, scen):
    path = os.path.join(root, "scenario.json")
    with open(path, "w", encoding="utf-8") as f:
        json.dump(scen, f)
    return path


def env_for(root, worklist, scenario=None, delay=None):
    env = dict(os.environ)
    env["SLACK_ATTACH_ROOT"] = root
    env["SLACK_ATTACH_TRANSPORT"] = json.dumps([PY, MOCK])
    env["MOCK_WORKLIST"] = worklist
    env["MOCK_STATE"] = os.path.join(root, "mock-state.json")
    env["MOCK_SCENARIO"] = scenario or ""
    env["MOCK_DELAY"] = delay or "0"
    env["PYTHONDONTWRITEBYTECODE"] = "1"
    return env


def fetcher_args(root, extra=None, canary=False):
    args = [PY, os.path.join(CODE, "fetcher.py"), "--root", root, "--interval", "0", "--batch", "10",
            "--status-interval", "1", "--backoff-base", "0", "--cooldown-429", "1",
            "--disk-min-gib", "0.0001"]
    if not canary:
        args.append("--no-canary")  # 確認用ファイルの試験だけ canary=True にする
    return args + (extra or [])


def run_fetcher(root, scenario=None, delay=None, extra=None, timeout=300, canary=False):
    wl = os.path.join(root, "input", "worklist.jsonl")
    p = subprocess.run(fetcher_args(root, extra, canary), env=env_for(root, wl, scenario, delay),
                       capture_output=True, timeout=timeout)
    return p.returncode, p.stderr.decode("utf-8", "replace")


def write_canary_config(root, fid):
    path = os.path.join(root, "control", "canary.json")
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        json.dump({"canary_file_id": fid}, f)
    os.chmod(path, 0o600)


def manifest(root):
    return L.load_rows(os.path.join(root, "manifest.jsonl"))


def latest(root):
    return L.latest_map(manifest(root))


def status(root):
    with open(os.path.join(root, "status.json"), encoding="utf-8") as f:
        return json.load(f)


def blob_files(root):
    out = []
    for d, _, files in os.walk(os.path.join(root, "blobs")):
        out.extend(os.path.join(d, x) for x in files)
    return out


def wait_until(cond, timeout=60.0):
    end = time.time() + timeout
    while time.time() < end:
        if cond():
            return True
        time.sleep(0.1)
    return False


def count_results(root):
    c = {}
    for r in latest(root).values():
        c[r["result"]] = c.get(r["result"], 0) + 1
    return c


def t_normal_and_resume():
    root = fresh("t01-normal")
    rows = make_rows("n", 50)
    write_worklist(root, rows)
    code, err = run_fetcher(root)
    m = manifest(root)
    check("T01 正常系: 50件を終了コード0で取得", code == 0 and len(m) == 50, "exit=%d rows=%d" % (code, len(m)))
    check("T01 全件 ok", count_results(root) == {"ok": 50}, str(count_results(root)))
    check("T01 blobs は全件分", len(blob_files(root)) == 50, "blobs=%d" % len(blob_files(root)))
    mode = oct(os.stat(blob_files(root)[0]).st_mode & 0o777)
    check("T01 blob の権限は600", mode == "0o600", mode)
    check("T01 status は finished", status(root)["state"] == "finished")
    check("T01 tmp に残骸がない", os.listdir(os.path.join(root, "tmp")) == [])
    code2, _ = run_fetcher(root)
    check("T02 再開: 再実行で新しい行を足さない", code2 == 0 and len(manifest(root)) == 50,
          "exit=%d rows=%d" % (code2, len(manifest(root))))
    return root


def t_sigterm_resume():
    root = fresh("t03-sigterm")
    write_worklist(root, make_rows("s", 50))
    wl = os.path.join(root, "input", "worklist.jsonl")
    p = subprocess.Popen(fetcher_args(root), env=env_for(root, wl, delay="0.15"),
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    ok = wait_until(lambda: len(manifest(root)) >= 5 if os.path.exists(os.path.join(root, "manifest.jsonl")) else False)
    p.send_signal(signal.SIGTERM)
    try:
        code = p.wait(timeout=60)
    except subprocess.TimeoutExpired:
        p.kill()
        code = -9
    n1 = len(manifest(root))
    st = status(root)
    check("T03 SIGTERM: 途中で終了コード0、状態 stopped", ok and code == 0 and st["state"] == "stopped",
          "exit=%s rows=%d state=%s" % (code, n1, st["state"]))
    check("T03 SIGTERM: 途中で止まった（全件ではない）", 5 <= n1 < 50, "rows=%d" % n1)
    check("T03 SIGTERM: tmp に残骸がない", os.listdir(os.path.join(root, "tmp")) == [])
    code2, _ = run_fetcher(root)
    rows = manifest(root)
    oks = [r["file_id"] for r in rows if r["result"] == "ok"]
    check("T03 再開: 完了し、重複する ok 行がない", code2 == 0 and len(set(oks)) == 50 and len(oks) == 50,
          "exit=%d ok_rows=%d unique=%d" % (code2, len(oks), len(set(oks))))
    return root


def t_power_cut(root):
    before = len(manifest(root))
    with open(os.path.join(root, "manifest.jsonl"), "ab") as f:
        f.write(b'{"schema":"attachment-manifest/1","seq":999,"file_id":"tru')
    rows = make_rows("p", 3, start=100)
    write_worklist(root, make_rows("n", 50) + rows)
    code, _ = run_fetcher(root)
    m = manifest(root)
    seqs = [r["seq"] for r in m]
    log = open(os.path.join(root, "logs", "fetcher.log"), encoding="utf-8").read()
    check("T04 電源断: 末尾の不完全な行を取り除いて再開", code == 0 and "manifest_tail_repaired" in log,
          "exit=%d" % code)
    check("T04 電源断: 行は全て有効なJSON、seqは重複しない", len(set(seqs)) == len(seqs) and len(m) == before + 3,
          "rows=%d unique_seq=%d" % (len(m), len(set(seqs))))


def t_429_streak():
    root = fresh("t05-429")
    write_worklist(root, make_rows("r", 6))
    scen = write_scenario(root, {r["file_id"]: {"kind": "http429"} for r in make_rows("r", 6)})
    code, _ = run_fetcher(root, scenario=scen)
    fl = open(os.path.join(root, "failures.jsonl"), encoding="utf-8").read()
    stopped = os.path.exists(os.path.join(root, "control", "STOPPED_reason.json"))
    check("T05 429が続く: 終了コード71", code == 71, "exit=%d" % code)
    check("T05 429: 失敗リストに http_429 が残る、停止理由ファイルあり", "http_429" in fl and stopped)


def t_quarantine_and_truncation():
    root = fresh("t06-quarantine")
    ok_rows = make_rows("q", 5)
    bad = make_rows("b", 3)
    write_worklist(root, ok_rows + bad)
    scen = write_scenario(root, {
        "b0000": {"kind": "html"},
        "b0001": {"kind": "size_mismatch"},
        "b0002": {"kind": "truncated_header"},
    })
    code, _ = run_fetcher(root, scenario=scen)
    lt = latest(root)
    check("T06 HTMLのログインページ: quarantined(html_page)、blobなし",
          lt["b0000"]["result"] == "quarantined" and lt["b0000"]["error_kind"] == "html_page"
          and not lt["b0000"].get("sha256") and lt["b0000"].get("blob_path") is None)
    check("T06 サイズ不一致(宣言との差): quarantined(size_mismatch)",
          lt["b0001"]["result"] == "quarantined" and lt["b0001"]["error_kind"] == "size_mismatch")
    check("T06 途中切断相当(Content-Length不一致): 5回で failed、種別つき",
          lt["b0002"]["result"] == "failed" and lt["b0002"]["error_kind"] == "size_mismatch_header"
          and lt["b0002"]["attempts"] == 5, str(lt["b0002"].get("attempts")))
    check("T06 正常な5件は ok、blobs は5件", count_results(root).get("ok") == 5 and len(blob_files(root)) == 5,
          "exit=%d" % code)


def t_eof_mid_recovers():
    root = fresh("t07-eof")
    write_worklist(root, make_rows("e", 5))
    scen = write_scenario(root, {"e0002": {"kind": "eof_mid", "times": 1}})
    code, _ = run_fetcher(root, scenario=scen)
    r = latest(root)["e0002"]
    check("T07 途中で切断(1回目)→再試行で ok", code == 0 and r["result"] == "ok" and r["attempts"] == 2,
          "exit=%d result=%s attempts=%s" % (code, r["result"], r.get("attempts")))


def t_transport_repeat():
    root = fresh("t08-transport")
    write_worklist(root, make_rows("t", 1))
    scen = write_scenario(root, {"t0000": {"kind": "exit_rc1"}})
    code, _ = run_fetcher(root, scenario=scen)
    stopped = {}
    p = os.path.join(root, "control", "STOPPED_reason.json")
    if os.path.exists(p):
        with open(p, encoding="utf-8") as f:
            stopped = json.load(f)
    check("T08 WSL側のトークン設定エラー: 1件目で終了コード72（全件に効く不具合として即停止）",
          code == 72 and stopped.get("exit_code") == 72 and "wsl_" in (stopped.get("error_kind") or ""),
          "exit=%d kind=%s" % (code, stopped.get("error_kind")))


def t_repeated_404():
    root = fresh("t09-404")
    rows = make_rows("f", 12)
    write_worklist(root, rows)
    scen = write_scenario(root, {r["file_id"]: {"kind": "http404"} for r in rows[:8]})
    code, _ = run_fetcher(root, scenario=scen)
    c = count_results(root)
    check("T09 永続エラー（404）が8件続いても止めない: 終了コード0、残りは取得",
          code == 0 and c.get("failed") == 8 and c.get("ok") == 4, "exit=%d results=%s" % (code, c))


def t_repeated_503_stops():
    root = fresh("t09b-503")
    rows = make_rows("g", 12)
    write_worklist(root, rows)
    scen = write_scenario(root, {r["file_id"]: {"kind": "http503"} for r in rows})
    code, _ = run_fetcher(root, scenario=scen)
    check("T09b 一時的エラー（503）が8件連続: 終了コード70",
          code == 70 and count_results(root).get("failed") == 8, "exit=%d results=%s" % (code, count_results(root)))


def t_permanent_302_host():
    root = fresh("t25-nonslack")
    rows = make_rows("h", 12)
    write_worklist(root, rows)
    scen = write_scenario(root, {r["file_id"]: {"kind": "non_slack_host"} for r in rows[:10]})
    code, _ = run_fetcher(root, scenario=scen)
    lt = latest(root)
    kinds = sorted(set(lt[r["file_id"]].get("error_kind") or "" for r in rows[:10]))
    check("T25 リダイレクト先が files.slack.com 以外: 種別 non_slack_host（http_302 に潰さない）、止めない",
          code == 0 and kinds == ["non_slack_host"] and count_results(root) == {"failed": 10, "ok": 2},
          "exit=%d kinds=%s results=%s" % (code, kinds, count_results(root)))
    before = len(manifest(root))
    code2, _ = run_fetcher(root)  # 再実行: 永続エラーは飛ばす。新しい行は足さない
    check("T25 再実行: 永続エラーは取り直さない（行数が増えない）",
          code2 == 0 and len(manifest(root)) == before, "exit=%d rows=%d->%d" % (code2, before, len(manifest(root))))


def t_legacy_302_is_retried():
    root = fresh("t26-legacy302")
    rows = make_rows("y", 3)
    write_worklist(root, rows)
    legacy = {"schema": L.SCHEMA, "seq": 1, "file_id": "y0000", "result": "failed",
              "error_kind": "http_302", "worklist_row_id": "line:1"}
    with open(os.path.join(root, "manifest.jsonl"), "w", encoding="utf-8") as f:
        f.write(json.dumps(legacy) + "\n")
    code, _ = run_fetcher(root)
    m = manifest(root)
    y0 = [r for r in m if r["file_id"] == "y0000"]
    check("T26 旧版の http_302 の失敗は取り直す: 新しい行が1つ足され、新しい版の印（fetch_policy）付きで最新は ok",
          code == 0 and len(y0) == 2 and y0[-1]["result"] == "ok" and y0[-1].get("fetch_policy") is not None and len(m) == 4,
          "exit=%d rows=%d y0=%d" % (code, len(m), len(y0)))
    before = len(manifest(root))
    code2, _ = run_fetcher(root)  # 再実行: 取り直した結果は飛ばす。新しい行は足さない
    check("T26 再実行: 取り直し済みの file は取り直さない（行数が増えない）",
          code2 == 0 and len(manifest(root)) == before, "exit=%d rows=%d->%d" % (code2, before, len(manifest(root))))


def t_401_systemic():
    root = fresh("t27-401")
    rows = make_rows("a", 12)
    write_worklist(root, rows)
    scen = write_scenario(root, {r["file_id"]: {"kind": "http401"} for r in rows})
    code, _ = run_fetcher(root, scenario=scen)
    st = json.load(open(os.path.join(root, "control", "STOPPED_reason.json"), encoding="utf-8"))
    check("T27 認証エラー（401）: 1件目で終了コード72（全件に効く不具合）",
          code == 72 and len(manifest(root)) == 1 and st.get("exit_code") == 72,
          "exit=%d rows=%d" % (code, len(manifest(root))))


def t_html_repeated_no_stop():
    """隔離（2026-10-16）: 隔離は 8 件連続では止めない（以前は 70 で止めていた）。"""
    root = fresh("t28-html")
    rows = make_rows("v", 12)
    write_worklist(root, rows)
    scen = write_scenario(root, {r["file_id"]: {"kind": "html"} for r in rows})
    code, _ = run_fetcher(root, scenario=scen)
    check("T28 HTMLのログインページが別ファイルで12件続いても止めない: 終了コード0、隔離12件、ok 0件",
          code == 0 and count_results(root) == {"quarantined": 12}, "exit=%d results=%s" % (code, count_results(root)))


def t_quarantine_100_no_stop():
    """隔離が100件続いても止まらず、後続の正常な件は取得する。隔離は ok に数えず、blob も作らない。"""
    root = fresh("t28b-quar100")
    bad = make_rows("qa", 100)
    good = make_rows("qg", 5, start=100)
    write_worklist(root, bad + good)
    scen = write_scenario(root, {r["file_id"]: {"kind": "html"} for r in bad})
    code, _ = run_fetcher(root, scenario=scen)
    c = count_results(root)
    lt = latest(root)
    no_blob = all(not r.get("blob_path") and not r.get("sha256") for r in lt.values() if r["result"] == "quarantined")
    check("T28b 隔離が100件続いても止めない: 終了コード0、後続の5件は ok",
          code == 0 and c == {"quarantined": 100, "ok": 5}, "exit=%d results=%s" % (code, c))
    check("T28b 隔離は ok に数えない（blob なし、sha256 なし）", no_blob and len(blob_files(root)) == 5,
          "blobs=%d" % len(blob_files(root)))


def t_quarantine_limit_500():
    """隔離が同じ実行で500件続いたら、終了コード70で止まる（隔離の種別が混ざっても、連続は数える）。"""
    root = fresh("t28c-quar500")
    bad = make_rows("qb", 520)
    write_worklist(root, bad)
    scen = write_scenario(root, {r["file_id"]: {"kind": "html" if i < 300 else "size_mismatch"}
                                 for i, r in enumerate(bad)})
    code, _ = run_fetcher(root, scenario=scen)
    c = count_results(root)
    st_path = os.path.join(root, "control", "STOPPED_reason.json")
    stopped = json.load(open(st_path, encoding="utf-8")) if os.path.exists(st_path) else {}
    check("T28c 隔離が500件続く: 終了コード70（理由 quarantine_limit）、隔離はちょうど500件、以降は取らない",
          code == 70 and c == {"quarantined": 500} and stopped.get("exit_code") == 70
          and stopped.get("reason") == "quarantine_limit" and stopped.get("error_kind") == "size_mismatch",
          "exit=%d results=%s stopped=%s/%s" % (code, c, stopped.get("exit_code"), stopped.get("reason")))
    s = status(root)
    check("T28c status.json に隔離の連続（500）と上限（500）が出る", s.get("quarantine_streak") == 500
          and s.get("quarantine_limit") == 500, "streak=%s limit=%s" % (s.get("quarantine_streak"), s.get("quarantine_limit")))
    check("T28c 停止理由の対処に隔離の内容の確認が書かれる", "隔離" in (stopped.get("remedy") or ""),
          "remedy_len=%d" % len(stopped.get("remedy") or ""))


def t_quarantine_streak_reset():
    """隔離の連続は、正常な件（ok）で 0 に戻る。499件 → ok → 499件 では止まらない。"""
    root = fresh("t28d-reset")
    a = make_rows("ra", 499)
    mid = make_rows("rm", 1, start=499)
    b = make_rows("rb", 499, start=500)
    write_worklist(root, a + mid + b)
    scen_map = {r["file_id"]: {"kind": "html"} for r in a + b}
    write_scenario(root, scen_map)
    scen = os.path.join(root, "scenario.json")
    code, _ = run_fetcher(root, scenario=scen)
    c = count_results(root)
    check("T28d 隔離499件・ok1件・隔離499件: 止まらない（連続は ok で 0 に戻る）",
          code == 0 and c == {"quarantined": 998, "ok": 1}, "exit=%d results=%s" % (code, c))


def t_transient_still_stops():
    """隔離の変更で、一時的エラー（503）の連続 8 件による停止は変わらない（終了コード70）。"""
    root = fresh("t28e-503")
    rows = make_rows("tr", 12)
    write_worklist(root, rows)
    scen = write_scenario(root, {r["file_id"]: {"kind": "http503"} for r in rows[:8]})
    code, _ = run_fetcher(root, scenario=scen)
    check("T28e 一時的エラー（503）が8件続く: 終了コード70（隔離の変更の影響なし）",
          code == 70 and count_results(root).get("failed") == 8, "exit=%d results=%s" % (code, count_results(root)))


def t_max_items():
    root = fresh("t29-max")
    write_worklist(root, make_rows("mx", 30))
    code, _ = run_fetcher(root, extra=["--max-items", "5"])
    st = status(root)
    check("T29 件数の上限: 5件で終了コード0、理由 max_items",
          code == 0 and len(manifest(root)) == 5 and st.get("reason") == "max_items", "exit=%d rows=%d" % (code, len(manifest(root))))


def t_canary():
    root = fresh("t30-canary-ok")
    rows = make_rows("cn", 4)
    write_worklist(root, rows)
    write_canary_config(root, rows[0]["file_id"])
    code, _ = run_fetcher(root, canary=True)
    log = open(os.path.join(root, "logs", "fetcher.log"), encoding="utf-8").read()
    check("T30 確認用ファイル（正常）: 開始時に確認し、終了コード0", code == 0 and "canary ok when=start" in log,
          "exit=%d" % code)

    root = fresh("t31-canary-fail")
    rows = make_rows("cf", 4)
    write_worklist(root, rows)
    write_canary_config(root, rows[0]["file_id"])
    scen = write_scenario(root, {rows[0]["file_id"]: {"kind": "http404"}})
    code, _ = run_fetcher(root, scenario=scen, canary=True)
    check("T31 確認用ファイルが失敗: 終了コード72、取得を始めない",
          code == 72 and not os.path.exists(os.path.join(root, "manifest.jsonl")), "exit=%d" % code)

    root = fresh("t32-canary-every")
    rows = make_rows("ce", 120)
    write_worklist(root, rows)
    write_canary_config(root, rows[0]["file_id"])
    code, _ = run_fetcher(root, canary=True)
    log = open(os.path.join(root, "logs", "fetcher.log"), encoding="utf-8").read()
    n_ok = log.count("canary ok")
    check("T32 確認用ファイル: 開始時と100件ごと（計2回）に確認", code == 0 and n_ok == 2,
          "exit=%d canary_ok_lines=%d" % (code, n_ok))

    root = fresh("t33-canary-missing")
    write_worklist(root, make_rows("cm", 3))
    code, _ = run_fetcher(root, canary=True)
    check("T33 確認用の設定がない: 終了コード1（取得を始めない）", code == 1, "exit=%d" % code)


def read_log(root):
    path = os.path.join(root, "logs", "fetcher.log")
    if not os.path.exists(path):
        return ""
    with open(path, encoding="utf-8") as f:
        return f.read()


def t_canary_async():
    # 100件ごとの確認が遅くても、確認の間も取得の投入が続くこと（同期の版では確認の間は止まっていた）
    root = fresh("t34-canary-async-slow")
    rows = make_rows("ca", 120)
    write_worklist(root, rows)
    write_canary_config(root, rows[0]["file_id"])
    scen = write_scenario(root, {rows[0]["file_id"]: {"kind": "canary", "ok_calls": 1, "bad": "slow", "sleep": 6}})
    code, _ = run_fetcher(root, scenario=scen, delay="0.05", extra=["--workers", "3"], canary=True)
    log = read_log(root)
    lines = log.splitlines()
    i0 = next((i for i, s in enumerate(lines) if "canary started when=every_100" in s), -1)
    i1 = next((i for i, s in enumerate(lines) if "canary ok when=every_100" in s), -1)
    between = sum(1 for s in lines[i0:i1] if "item=" in s) if 0 <= i0 < i1 else 0
    check("T34 100件ごとの確認が遅くても、確認の間も取得の投入が続く（終了コード0）",
          code == 0 and between >= 3 and log.count("canary ok") == 2,
          "exit=%d items_during_canary=%d" % (code, between))

    # 100件ごとの確認が失敗: 終了コード72、新規の投入が止まる（全件は取らない）
    root = fresh("t35-canary-fail-mid")
    rows = make_rows("cx", 200)
    write_worklist(root, rows)
    write_canary_config(root, rows[0]["file_id"])
    scen = write_scenario(root, {rows[0]["file_id"]: {"kind": "canary", "ok_calls": 1, "bad": "fail"}})
    code, _ = run_fetcher(root, scenario=scen, delay="0.05", extra=["--workers", "3"], canary=True)
    n_rows = len(manifest(root)) if os.path.exists(os.path.join(root, "manifest.jsonl")) else 0
    st = status(root)
    check("T35 100件ごとの確認が失敗: 終了コード72、投入が止まる（全件は取らない）",
          code == 72 and "canary failed when=every_100" in read_log(root) and 100 <= n_rows < 150
          and st.get("state") == "stopped",
          "exit=%d rows=%d state=%s" % (code, n_rows, st.get("state")))

    # 確認が一定時間内に終わらない: 終了コード72（canary_timeout）、確認の子プロセスを止めて速やかに終わる
    root = fresh("t36-canary-timeout")
    rows = make_rows("ct", 200)
    write_worklist(root, rows)
    write_canary_config(root, rows[0]["file_id"])
    scen = write_scenario(root, {rows[0]["file_id"]: {"kind": "canary", "ok_calls": 1, "bad": "slow", "sleep": 60}})
    t0 = time.time()
    code, _ = run_fetcher(root, scenario=scen, delay="0.05", extra=["--workers", "3", "--canary-timeout", "4"],
                          canary=True)
    elapsed = time.time() - t0
    check("T36 確認が時間内に終わらない: 終了コード72（canary_timeout）、速やかに終わる",
          code == 72 and "kind=canary_timeout" in read_log(root) and elapsed < 40,
          "exit=%d elapsed_sec=%d" % (code, int(elapsed)))

    # 開始時の確認が失敗: 終了コード72、取得を始めない（100件ごとの確認も起動しない）
    root = fresh("t37-canary-start-fail")
    rows = make_rows("cs", 50)
    write_worklist(root, rows)
    write_canary_config(root, rows[0]["file_id"])
    scen = write_scenario(root, {rows[0]["file_id"]: {"kind": "canary", "ok_calls": 0, "bad": "fail"}})
    code, _ = run_fetcher(root, scenario=scen, extra=["--workers", "3"], canary=True)
    log = read_log(root)
    check("T37 開始時の確認が失敗: 終了コード72、取得を始めない",
          code == 72 and "item=" not in log and not os.path.exists(os.path.join(root, "manifest.jsonl")),
          "exit=%d" % code)


def t_disk_low():
    root = fresh("t10-disk")
    write_worklist(root, make_rows("d", 5))
    p = subprocess.run(fetcher_args(root, ["--disk-min-gib", "100000"]),
                       env=env_for(root, os.path.join(root, "input", "worklist.jsonl")),
                       capture_output=True, timeout=120)
    check("T10 空きが閾値未満: 終了コード75、取得せず", p.returncode == 75 and not os.path.exists(os.path.join(root, "manifest.jsonl")),
          "exit=%d" % p.returncode)


def t_pause_and_stop():
    root = fresh("t11-pause")
    write_worklist(root, make_rows("pz", 8))
    open(os.path.join(root, "control", "PAUSE"), "w").close()
    wl = os.path.join(root, "input", "worklist.jsonl")
    p = subprocess.Popen(fetcher_args(root), env=env_for(root, wl),
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    paused = wait_until(lambda: os.path.exists(os.path.join(root, "status.json")) and status(root)["state"] == "paused")
    nothing = not os.path.exists(os.path.join(root, "manifest.jsonl"))
    os.unlink(os.path.join(root, "control", "PAUSE"))
    try:
        code = p.wait(timeout=120)
    except subprocess.TimeoutExpired:
        p.kill()
        code = -9
    check("T11 PAUSE: 待機中は取得しない、削除後に再開して完了",
          paused and nothing and code == 0 and count_results(root) == {"ok": 8},
          "paused=%s exit=%s" % (paused, code))
    root2 = fresh("t12-stop")
    write_worklist(root2, make_rows("sp", 4))
    open(os.path.join(root2, "control", "STOP"), "w").close()
    code2, _ = run_fetcher(root2)
    check("T12 STOP: 終了コード0、取得しない", code2 == 0 and not os.path.exists(os.path.join(root2, "manifest.jsonl")),
          "exit=%d" % code2)


def t_double_start():
    root = fresh("t13-lock")
    write_worklist(root, make_rows("l", 30))
    wl = os.path.join(root, "input", "worklist.jsonl")
    a = subprocess.Popen(fetcher_args(root), env=env_for(root, wl, delay="0.2"),
                         stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    wait_until(lambda: os.path.exists(os.path.join(root, "status.json")))
    code_b, _ = run_fetcher(root)
    open(os.path.join(root, "control", "STOP"), "w").close()
    try:
        code_a = a.wait(timeout=120)
    except subprocess.TimeoutExpired:
        a.kill()
        code_a = -9
    check("T13 二重起動: 2つ目は終了コード73、1つ目は影響なし", code_b == 73 and code_a == 0,
          "second=%d first=%s" % (code_b, code_a))


def t_prefail():
    root = fresh("t14-prefail")
    rows = make_rows("x", 4)
    rows[0]["url"] = None
    rows[1]["url"] = "https://evil.example.invalid/x.bin"
    rows[2]["declared_size"] = 5000
    write_worklist(root, rows)
    code, _ = run_fetcher(root, extra=["--max-file-bytes", "600"])
    lt = latest(root)
    check("T14 URLなし→skipped、想定外ホスト→failed、宣言サイズ超過→failed",
          lt["x0000"]["result"] == "skipped" and lt["x0001"]["error_kind"] == "non_slack_host"
          and lt["x0002"]["error_kind"] == "too_large_declared" and lt["x0003"]["result"] == "ok", "exit=%d" % code)


def t_network_and_retry_on_rerun():
    root = fresh("t15-network")
    rows = make_rows("k", 3)
    write_worklist(root, rows)
    scen = write_scenario(root, {"k0000": {"kind": "network", "times": 2},
                                 "k0001": {"kind": "http503"}})
    code, _ = run_fetcher(root, scenario=scen)
    lt = latest(root)
    check("T15 通信例外2回→3回目で ok", lt["k0000"]["result"] == "ok" and lt["k0000"]["attempts"] == 3,
          "result=%s attempts=%s" % (lt["k0000"]["result"], lt["k0000"].get("attempts")))
    check("T15 HTTP503が5回続く→failed（再試行可能な種別）", lt["k0001"]["result"] == "failed"
          and lt["k0001"]["error_kind"] == "http_503")
    code2, _ = run_fetcher(root)  # 再実行では、503 の宣言を外す（永続的ではないため取り直す）
    lt2 = latest(root)
    check("T15 再実行: 再試行可能な失敗を取り直す。永続的な失敗は飛ばす",
          code2 == 0 and lt2["k0001"]["result"] == "ok" and lt2["k0000"]["seq"] == lt["k0000"]["seq"],
          "exit=%d" % code2)


def setup_recon_root():
    root = fresh("t20-recon")
    rows = make_rows("c", 50)
    dup = dict(rows[0])
    dup["file_id"] = "c_dup"
    dup["url"] = "https://files.slack.com/files-pri/T0TEST-Fdup/c_dup.bin"
    dup["priority"] = 50
    dup["refs"] = [{"channel_id": "C0TEST", "channel_name": "test-channel", "message_ts": "1700000000.999999",
                    "thread_ts": None, "user": "U0TEST", "permalink": "https://example.invalid/dup",
                    "source_ref": "src-dup"}]
    write_worklist(root, rows + [dup])
    scen = write_scenario(root, {"c_dup": {"kind": "ok", "same_as": rows[0]["file_id"]}})
    code, _ = run_fetcher(root, scenario=scen)
    return root, rows, code


def t_reconcile():
    root, rows, code = setup_recon_root()
    check("T20 準備: 51件（うち1件は重複内容）を取得", code == 0 and len(manifest(root)) == 51
          and len(blob_files(root)) == 50, "exit=%d blobs=%d" % (code, len(blob_files(root))))
    # 故意の欠損・破損・孤児・未取得
    victim_missing = latest(root)["c0003"]["blob_path"]
    os.unlink(os.path.join(root, victim_missing))
    victim_corrupt = latest(root)["c0005"]["blob_path"]
    size = os.path.getsize(os.path.join(root, victim_corrupt))
    with open(os.path.join(root, victim_corrupt), "wb") as f:
        f.write(b"x" * size)
    orphan_sha = "ab" + "0" * 62
    os.makedirs(os.path.join(root, "blobs", "ab"), mode=0o700, exist_ok=True)
    with open(os.path.join(root, "blobs", "ab", orphan_sha), "wb") as f:
        f.write(b"orphan")
    with open(os.path.join(root, "input", "worklist.jsonl"), "a", encoding="utf-8") as f:
        f.write(json.dumps(make_rows("u", 1, start=900)[0]) + "\n")
    before = L.sha256_file(os.path.join(root, "manifest.jsonl"))
    summ = R.reconcile(root, mode="full")
    after = L.sha256_file(os.path.join(root, "manifest.jsonl"))
    check("T20 照合: 未取得1件を検出", summ["a_unfetched"] == 1, str(summ["a_unfetched"]))
    check("T20 照合: 欠損1件を検出", summ["b_missing"] == 1, str(summ["b_missing"]))
    check("T20 照合: 破損（sha256不一致）1件を検出", summ["b_corrupt"] == 1, str(summ["b_corrupt"]))
    check("T20 照合: 孤児blob 1件を検出", summ["c_orphan"] == 1, str(summ["c_orphan"]))
    check("T20 照合: 重複（同じsha256を2つのfile_id）1グループを検出",
          summ["d_duplicate_groups"] == 1 and summ["d_duplicate_extra_file_ids"] == 1)
    check("T20 照合は読み取り専用（manifest不変）", before == after)
    details = open(summ["report"].replace(".json", ".details.jsonl"), encoding="utf-8").read()
    check("T20 詳細に各カテゴリが出る", all(k in details for k in
          ("unfetched", "missing", "corrupt", "orphan", "duplicate")))
    return root


def t_suspect_ok():
    """隔離扱いの一覧（control/suspect_ok.jsonl）は reconcile で別に数えるだけで、ok の数と判定を変えない。"""
    import hashlib
    root = fresh("t21-suspect")
    write_worklist(root, make_rows("s", 4))
    man = os.path.join(root, "manifest.jsonl")
    texts = {"s0000": b"tiny text A\n", "s0002": b"tiny text B\n", "s0003": b"x" * 100}
    for fid in ("s0000", "s0002", "s0003"):
        data = texts[fid]
        sha = hashlib.sha256(data).hexdigest()
        os.makedirs(os.path.dirname(os.path.join(root, L.blob_rel(sha))), mode=0o700, exist_ok=True)
        with open(os.path.join(root, L.blob_rel(sha)), "wb") as f:
            f.write(data)
        L.append_row(man, {"file_id": fid, "result": "ok", "sha256": sha, "blob_path": L.blob_rel(sha),
                           "size_bytes": len(data), "error_kind": None})
    L.append_row(man, {"file_id": "s0001", "result": "failed", "error_kind": "http_404",
                       "sha256": None, "blob_path": None, "size_bytes": None})
    sha_a = hashlib.sha256(texts["s0000"]).hexdigest()
    sp = os.path.join(root, "control", "suspect_ok.jsonl")
    with open(sp, "w", encoding="utf-8") as f:
        f.write(json.dumps({"file_id": "s0000", "sha256": sha_a, "reason": "tiny_non_json_content",
                            "recorded_on": "2026-10-16"}) + "\n")
        f.write(json.dumps({"file_id": "s0001", "sha256": "ab" * 32, "reason": "tiny_non_json_content",
                            "recorded_on": "2026-10-16"}) + "\n")
        f.write(json.dumps({"file_id": "s0002", "sha256": "cd" * 32, "reason": "tiny_non_json_content",
                            "recorded_on": "2026-10-16"}) + "\n")
        f.write("これは JSON ではない行\n")
    before_sp = L.sha256_file(sp)
    before_man = L.sha256_file(man)
    summ = R.reconcile(root, mode="none")
    sus = summ["suspect_ok"]
    check("T21 一覧: 件数（重複なし3件・読めない行1件）", sus["listed"] == 3 and sus["unreadable_lines"] == 1,
          str(sus))
    check("T21 一覧: 最新が ok が2件、最新が ok でない（失敗）が1件",
          sus["now_ok"] == 2 and sus["not_ok_now"] == 1, str(sus))
    check("T21 一覧: sha256 不一致（一覧の値と manifest が違う）を1件検出", sus["sha256_mismatch"] == 1, str(sus))
    check("T21 ok の数は変わらない（隔離しても ok は3件のまま）", summ["e_results"] == {"ok": 3, "failed": 1},
          str(summ["e_results"]))
    check("T21 判定は変わらない（問題なし）", summ["ok"] is True and summ["problems_total"] == 0,
          str(summ["problems_total"]))
    details = [json.loads(x) for x in open(summ["report"].replace(".json", ".details.jsonl"), encoding="utf-8")]
    check("T21 詳細に suspect_ok が最新 ok の件数分だけ出る",
          sum(1 for d in details if d["category"] == "suspect_ok") == 2)
    check("T21 表示に (f) の行が出る", "(f) 疑わしい ok" in R.text(summ) and "一覧 3 件" in R.text(summ))
    check("T21 照合は読み取り専用（一覧と manifest は不変）",
          L.sha256_file(sp) == before_sp and L.sha256_file(man) == before_man)
    # 一覧が無いときは全部 0 で、表示は崩れない
    os.rename(sp, sp + ".moved")
    summ0 = R.reconcile(root, mode="none")
    os.rename(sp + ".moved", sp)
    check("T21 一覧が無ければ suspect_ok は全部 0",
          summ0["suspect_ok"] == {"listed": 0, "unreadable_lines": 0, "now_ok": 0, "not_ok_now": 0,
                                  "sha256_mismatch": 0}, str(summ0["suspect_ok"]))
    return root


def t_notice_ok():
    """注意の一覧（control/notice_ok.jsonl）は reconcile で別に数えるだけで、ok の数と判定を変えない。"""
    import hashlib
    root = fresh("t52-notice")
    write_worklist(root, make_rows("n", 3))
    man = os.path.join(root, "manifest.jsonl")
    texts = {"n0000": b"a,b\r\n", "n0002": b"c,d,e\r\n"}
    for fid, data in texts.items():
        sha = hashlib.sha256(data).hexdigest()
        os.makedirs(os.path.dirname(os.path.join(root, L.blob_rel(sha))), mode=0o700, exist_ok=True)
        with open(os.path.join(root, L.blob_rel(sha)), "wb") as f:
            f.write(data)
        L.append_row(man, {"file_id": fid, "result": "ok", "sha256": sha, "blob_path": L.blob_rel(sha),
                           "size_bytes": len(data), "error_kind": None})
    L.append_row(man, {"file_id": "n0001", "result": "failed", "error_kind": "http_404",
                       "sha256": None, "blob_path": None, "size_bytes": None})
    np_ = os.path.join(root, "control", "notice_ok.jsonl")
    with open(np_, "w", encoding="utf-8") as f:
        f.write(json.dumps({"file_id": "n0000", "sha256": hashlib.sha256(texts["n0000"]).hexdigest(),
                            "reason": "header_only_zero_rows", "recorded_on": "2026-10-16"}) + "\n")
        f.write(json.dumps({"file_id": "n0001", "sha256": "ab" * 32, "reason": "header_only_zero_rows",
                            "recorded_on": "2026-10-16"}) + "\n")
        f.write(json.dumps({"file_id": "n0002", "sha256": "cd" * 32, "reason": "header_only_zero_rows",
                            "recorded_on": "2026-10-16"}) + "\n")
        f.write("読めない行\n")
    summ = R.reconcile(root, mode="none")
    nt = summ["notice_ok"]
    check("T52 注意の一覧: 件数（3件・読めない行1件）、最新が ok 2件、ok でない1件、sha 不一致1件",
          nt == {"listed": 3, "unreadable_lines": 1, "now_ok": 2, "not_ok_now": 1, "sha256_mismatch": 1}, str(nt))
    check("T52 注意の印は ok の数と判定を変えない（ok 2件、問題なし）",
          summ["e_results"] == {"ok": 2, "failed": 1} and summ["ok"] is True, str(summ["e_results"]))
    check("T52 表示に (g) の行が出る", "(g) 注意の印" in R.text(summ) and "一覧 3 件" in R.text(summ))
    details = [json.loads(x) for x in open(summ["report"].replace(".json", ".details.jsonl"), encoding="utf-8")]
    check("T52 詳細に notice_ok が最新 ok の件数分だけ出る",
          sum(1 for d in details if d["category"] == "notice_ok") == 2)
    os.rename(np_, np_ + ".moved")
    summ0 = R.reconcile(root, mode="none")
    os.rename(np_ + ".moved", np_)
    check("T52 一覧が無ければ notice_ok は全部 0",
          summ0["notice_ok"] == {"listed": 0, "unreadable_lines": 0, "now_ok": 0, "not_ok_now": 0,
                                 "sha256_mismatch": 0}, str(summ0["notice_ok"]))
    return root


def t_index_export_verify(root):
    m = manifest(root)
    RI.build(root)
    import sqlite3
    con = sqlite3.connect(os.path.join(root, "index.sqlite"))
    n_files = con.execute("SELECT COUNT(*) FROM files").fetchone()[0]
    n_refs = con.execute("SELECT COUNT(*) FROM refs").fetchone()[0]
    dump1 = con.execute("SELECT * FROM files ORDER BY file_id").fetchall()
    con.close()
    os.unlink(os.path.join(root, "index.sqlite"))
    RI.build(root)
    con = sqlite3.connect(os.path.join(root, "index.sqlite"))
    dump2 = con.execute("SELECT * FROM files ORDER BY file_id").fetchall()
    con.close()
    check("T21 索引: manifest から作れる（files=%d、refs=%d）、消しても同じ内容で再構築" % (n_files, n_refs),
          n_files == 51 and n_refs == 51 and dump1 == dump2)
    E.export(root)
    out = os.path.join(root, "exports")
    csv_lines = open(os.path.join(out, "file_to_blob.csv"), encoding="utf-8").read().splitlines()
    jl = [json.loads(x) for x in open(os.path.join(out, "blob_to_refs.jsonl"), encoding="utf-8")]
    dup_group = [x for x in jl if len(x["file_ids"]) == 2]
    check("T22 出力: file_to_blob.csv は51行+見出し、blob_to_refs は sha256 ごとの50件（重複は1件に併記）",
          len(csv_lines) == 52 and len(jl) == 50 and len(dup_group) == 1
          and sum(len(x["refs"]) for x in jl) == 51, "csv=%d jl=%d" % (len(csv_lines), len(jl)))
    before = sorted(os.listdir(out))
    E.export(root)
    again = open(os.path.join(out, "file_to_blob.csv"), encoding="utf-8").read().splitlines()
    check("T22 出力は再生成しても同じ内容", again == csv_lines and sorted(os.listdir(out)) == before)
    v = V.verify(root, "full", 0)
    check("T23 blobs の定期検証(全件): 欠損1・破損1を検出、報告を作る",
          v["missing"] == 1 and v["corrupt"] == 1 and not v["ok"] and os.path.exists(v["report"]))


def t_manifest_corrupt_middle():
    root = fresh("t24-corrupt")
    write_worklist(root, make_rows("m", 3))
    with open(os.path.join(root, "manifest.jsonl"), "w", encoding="utf-8") as f:
        f.write("{not json}\n")
    code, _ = run_fetcher(root)
    check("T24 manifest の途中の壊れた行: 取得を始めず終了コード1", code == 1, "exit=%d" % code)


def run_fetcher_env(root, scenario=None, delay=None, extra=None, env_extra=None, timeout=300):
    wl = os.path.join(root, "input", "worklist.jsonl")
    env = env_for(root, wl, scenario, delay)
    env.update(env_extra or {})
    p = subprocess.run(fetcher_args(root, extra), env=env, capture_output=True, timeout=timeout)
    return p.returncode, p.stderr.decode("utf-8", "replace")


def raw_rows_ok(root):
    """manifest の生の行を見る: 改行で終わり、各行が完結した JSON で、seq が増加し、file_id の行数を返す。"""
    path = os.path.join(root, "manifest.jsonl")
    if not os.path.exists(path):
        return False, {}
    with open(path, "rb") as f:
        data = f.read()
    if data and not data.endswith(b"\n"):
        return False, {}
    seqs, per_fid = [], {}
    for line in data.splitlines():
        try:
            r = json.loads(line)
        except ValueError:
            return False, {}
        seqs.append(r["seq"])
        per_fid[r["file_id"]] = per_fid.get(r["file_id"], 0) + 1
    increasing = all(a < b for a, b in zip(seqs, seqs[1:]))
    return increasing, per_fid


def t_parallel_same_result():
    scen = {"pw0003": {"kind": "http404"}, "pw0007": {"kind": "html"}, "pw0011": {"kind": "size_mismatch"}}
    rows = make_rows("pw", 30)
    r1 = fresh("t40-n1")
    write_worklist(r1, rows)
    s1 = write_scenario(r1, scen)
    t0 = time.time()
    code1, _ = run_fetcher_env(r1, scenario=s1, delay="0.2", extra=["--workers", "1"])
    el1 = time.time() - t0
    r3 = fresh("t40-n3")
    write_worklist(r3, rows)
    s3 = write_scenario(r3, scen)
    t0 = time.time()
    code3, _ = run_fetcher_env(r3, scenario=s3, delay="0.2", extra=["--workers", "3"])
    el3 = time.time() - t0
    set1 = sorted((k, v["result"], v.get("error_kind"), v.get("sha256")) for k, v in latest(r1).items())
    set3 = sorted((k, v["result"], v.get("error_kind"), v.get("sha256")) for k, v in latest(r3).items())
    check("P40 N=1 と N=3 で結果の集合が同じ（ID・結果・種別・sha256）",
          code1 == 0 and code3 == 0 and set1 == set3 and len(set1) == 30,
          "exit=%d/%d n=%d/%d" % (code1, code3, len(set1), len(set3)))
    ok1, per1 = raw_rows_ok(r1)
    ok3, per3 = raw_rows_ok(r3)
    check("P40 manifest に重複・壊れた行がない（N=1、N=3とも、件ごと1行、seq は増加）",
          ok1 and ok3 and all(v == 1 for v in per1.values()) and all(v == 1 for v in per3.values())
          and len(per3) == 30, "ok=%s/%s" % (ok1, ok3))
    check("P40 N=3 は N=1 より速い（並列で取得している）", el3 < el1 * 0.7,
          "n1=%.1fs n3=%.1fs" % (el1, el3))


def t_parallel_range():
    root = fresh("t41-range")
    write_worklist(root, make_rows("rg", 3))
    c0, _ = run_fetcher(root, extra=["--workers", "0"])
    c5, _ = run_fetcher(root, extra=["--workers", "5"])
    check("P41 範囲外（0・5）は終了コード1で、取得を始めない",
          c0 == 1 and c5 == 1 and not os.path.exists(os.path.join(root, "manifest.jsonl")),
          "exit=%d/%d" % (c0, c5))
    c4, _ = run_fetcher(root, extra=["--workers", "4"])
    check("P41 上限の4は受け付け、取得して終了コード0", c4 == 0 and count_results(root) == {"ok": 3},
          "exit=%d" % c4)


def t_parallel_stop_401():
    root = fresh("t42-401-n3")
    rows = make_rows("pa", 30)
    write_worklist(root, rows)
    scen = write_scenario(root, {r["file_id"]: {"kind": "http401"} for r in rows})
    code, _ = run_fetcher(root, scenario=scen, extra=["--workers", "3"])
    st = json.load(open(os.path.join(root, "control", "STOPPED_reason.json"), encoding="utf-8"))
    check("P42 N=3 で認証エラー（401）: 終了コード72、新規の記録は1件で止まる",
          code == 72 and len(manifest(root)) == 1 and st.get("exit_code") == 72,
          "exit=%d rows=%d" % (code, len(manifest(root))))


def t_parallel_repeat_503():
    root = fresh("t44-503-n3")
    rows = make_rows("pr", 12)
    write_worklist(root, rows)
    scen = write_scenario(root, {r["file_id"]: {"kind": "http503"} for r in rows})
    code, _ = run_fetcher(root, scenario=scen, extra=["--workers", "3"])
    c = count_results(root)
    check("P44 N=3 で一時的エラー（503）が8件連続: 終了コード70、failed は8件ちょうど",
          code == 70 and c.get("failed") == 8, "exit=%d results=%s" % (code, c))


def t_parallel_429_global_wait():
    root = fresh("t43-429wait")
    write_worklist(root, make_rows("gw", 12))
    scen = write_scenario(root, {"gw0004": {"kind": "http429_once", "retry_after": 3}})
    tr = os.path.join(root, "trace.jsonl")
    code, _ = run_fetcher_env(root, scenario=scen, delay="0.05", extra=["--workers", "3", "--batch", "1"],
                              env_extra={"MOCK_ONCE_FLAG": os.path.join(root, "once.flag"), "MOCK_TRACE": tr})
    evs = [json.loads(x) for x in open(tr, encoding="utf-8")] if os.path.exists(tr) else []
    t429 = [e["t"] for e in evs if e["ev"] == "429"]
    starts = [e["t"] for e in evs if e["ev"] == "start"]
    if t429:
        bad = [t for t in starts if t429[0] + 1.0 < t < t429[0] + 2.5]
        later = [t for t in starts if t >= t429[0] + 3.0]
    else:
        bad, later = ["no-429"], []
    check("P43 429 の Retry-After（3秒）を全ワーカーが守る: 待ちの間は新しい接続を開かない",
          code == 0 and len(t429) == 1 and not bad and len(later) > 0,
          "exit=%d 429s=%d inwindow=%d after=%d" % (code, len(t429), len(bad), len(later)))
    lt = latest(root)
    check("P43 429 の件は取り直して ok、全件 ok", count_results(root) == {"ok": 12} and lt["gw0004"]["attempts"] == 2,
          str(count_results(root)))


def t_parallel_integrity():
    root = fresh("t45-integrity")
    rows = make_rows("ig", 60)
    write_worklist(root, rows)
    scen = write_scenario(root, {"ig0005": {"kind": "http404"}, "ig0020": {"kind": "html"},
                                 "ig0033": {"kind": "size_mismatch"}})
    code, _ = run_fetcher(root, scenario=scen, delay="0.01", extra=["--workers", "4", "--batch", "3"])
    ok, per = raw_rows_ok(root)
    c = count_results(root)
    check("P45 N=4、60件: 終了コード0、manifest は件ごと1行、seq は増加、完結した行だけ",
          code == 0 and ok and len(per) == 60 and all(v == 1 for v in per.values()),
          "exit=%d ok=%s rows=%d" % (code, ok, sum(per.values())))
    check("P45 結果の内訳（ok 57、404 failed、html と宣言サイズ不一致は quarantined）",
          c == {"ok": 57, "failed": 1, "quarantined": 2}, str(c))
    check("P45 blobs は ok の件数と一致、tmp に残骸がない",
          len(blob_files(root)) == 57 and os.listdir(os.path.join(root, "tmp")) == [],
          "blobs=%d" % len(blob_files(root)))
    before = len(manifest(root))
    code2, _ = run_fetcher(root, scenario=scen, extra=["--workers", "3"])
    added = manifest(root)[before:]
    check("P45 再実行（N=3）: ok と永続エラーは飛ばし、quarantined の2件だけを取り直す（既存の仕様）",
          code2 == 0 and len(added) == 2 and all(r["result"] == "quarantined" for r in added)
          and count_results(root) == {"ok": 57, "failed": 1, "quarantined": 2},
          "exit=%d added=%d" % (code2, len(added)))


def t_refetch_listed_only():
    root = fresh("t50-refetch")
    rows = make_rows("rf", 6)
    write_worklist(root, rows)
    code0, _ = run_fetcher(root)
    check("T50 準備: 6件を取得（全件 ok）", code0 == 0 and count_results(root) == {"ok": 6},
          "exit=%d results=%s" % (code0, count_results(root)))
    before = len(manifest(root))
    ids_path = os.path.join(root, "input", "refetch.txt")
    with open(ids_path, "w", encoding="utf-8") as f:
        f.write("# 取り直しの一覧（試験）\nrf0001\n\nrf0004\n")
    code1, _ = run_fetcher(root, extra=["--refetch-file-ids", ids_path])
    m = manifest(root)
    per = {}
    for r in m:
        per[r["file_id"]] = per.get(r["file_id"], 0) + 1
    listed = {"rf0001", "rf0004"}
    check("T50 一覧の ok だけを取り直す: 新しい行は一覧の2件分", code1 == 0 and len(m) == before + 2,
          "exit=%d rows=%d->%d" % (code1, before, len(m)))
    check("T50 一覧にない ok は飛ばす（その件の行は1つのまま）",
          all(per[r["file_id"]] == (2 if r["file_id"] in listed else 1) for r in rows))
    lt = latest(root)
    check("T50 取り直した件の最新は ok で、新しい版の印（fetch_policy）付き",
          all(lt[f]["result"] == "ok" and lt[f].get("fetch_policy") for f in listed))
    seq_ok, _ = raw_rows_ok(root)
    check("T50 manifest は追記のみ（行が完結し、seq は増加）", seq_ok)
    check("T50 同じ内容なら blob は増えない（既存の blob を置き直す）", len(blob_files(root)) == 6,
          "blobs=%d" % len(blob_files(root)))
    code2, _ = run_fetcher(root)
    check("T50 既定（未指定）は従来どおり: 完了分は取り直さない（行が増えない）",
          code2 == 0 and len(manifest(root)) == before + 2, "exit=%d rows=%d" % (code2, len(manifest(root))))
    bad_path = os.path.join(root, "input", "refetch-bad.txt")
    with open(bad_path, "w", encoding="utf-8") as f:
        f.write("rf0002\nzz9999\n")
    before2 = len(manifest(root))
    code3, _ = run_fetcher(root, extra=["--refetch-file-ids", bad_path])
    check("T50 一覧に worklist にない file_id: 終了コード1、取得を始めない（行が増えない）",
          code3 == 1 and len(manifest(root)) == before2, "exit=%d" % code3)
    empty_path = os.path.join(root, "input", "refetch-empty.txt")
    with open(empty_path, "w", encoding="utf-8") as f:
        f.write("# 空の一覧\n\n")
    code4, _ = run_fetcher(root, extra=["--refetch-file-ids", empty_path])
    check("T50 空の一覧: 終了コード1（何もしないで終わらせない）", code4 == 1 and len(manifest(root)) == before2,
          "exit=%d" % code4)
    code5, _ = run_fetcher(root, extra=["--refetch-file-ids", os.path.join(root, "input", "no-such.txt")])
    check("T50 一覧が読めない: 終了コード1", code5 == 1, "exit=%d" % code5)
    return root


def t_empty_and_html_not_ok():
    """空本文・text/html の応答は ok にしない（2026-10-16 の対策）。小さい正規の CSV は ok のまま。"""
    import fetcher as F  # 試験用。CODE は sys.path に入っている
    root = fresh("t51-empty-html")
    rows = make_rows("ok", 5) + make_rows("zd", 1) + make_rows("zn", 1) + make_rows("hx", 1) + make_rows("cv", 3)
    byid = {r["file_id"]: r for r in rows}
    byid["zd0000"].update(declared_size=0, declared_mime="application/vnd.slack-docs")
    byid["zn0000"].update(declared_mime="application/octet-stream")
    byid["hx0000"].update(declared_size=120, declared_mime="application/octet-stream")
    for fid, size, mime in (("cv0000", 60, "text/csv"), ("cv0001", 28, "text/csv"), ("cv0002", 99, "text/plain")):
        byid[fid].update(declared_size=size, declared_mime=mime)
    write_worklist(root, rows)
    scen = write_scenario(root, {
        "zd0000": {"kind": "empty"},
        "zn0000": {"kind": "empty", "ctype": "application/octet-stream"},
        "hx0000": {"kind": "text_body", "ctype": "text/html; charset=utf-8"},
        "cv0000": {"kind": "text_body", "ctype": "text/csv"},
        "cv0001": {"kind": "text_body", "ctype": "text/csv"},
        "cv0002": {"kind": "text_body", "ctype": "text/plain"},
    })
    code, _ = run_fetcher(root, scenario=scen)
    lt = latest(root)
    m1 = manifest(root)
    check("T51 空本文（宣言0・text/html）: failed(empty_body)、1回で終わり、blob なし",
          lt["zd0000"]["result"] == "failed" and lt["zd0000"]["error_kind"] == "empty_body"
          and lt["zd0000"]["attempts"] == 1 and lt["zd0000"].get("blob_path") is None,
          "result=%s kind=%s attempts=%s" % (lt["zd0000"]["result"], lt["zd0000"].get("error_kind"),
                                              lt["zd0000"].get("attempts")))
    check("T51 空本文（宣言>0）: ok にならず、blob なし",
          lt["zn0000"]["result"] != "ok" and lt["zn0000"].get("blob_path") is None,
          "result=%s kind=%s" % (lt["zn0000"]["result"], lt["zn0000"].get("error_kind")))
    check("T51 text/html の応答（本文あり・宣言は HTML 以外）: quarantined(html_body)、blob なし",
          lt["hx0000"]["result"] == "quarantined" and lt["hx0000"]["error_kind"] == "html_body"
          and lt["hx0000"].get("blob_path") is None)
    check("T51 小さい正規の CSV・テキスト（28〜99 バイト）は ok のまま",
          all(lt[f]["result"] == "ok" for f in ("cv0000", "cv0001", "cv0002")))
    check("T51 通常の5件と小さい3件は ok（blob は8件）、空の SHA-256 の blob はない",
          count_results(root).get("ok") == 8 and len(blob_files(root)) == 8
          and not os.path.exists(os.path.join(root, L.blob_rel(F.EMPTY_SHA256))), "exit=%d" % code)
    fails = L.load_rows(os.path.join(root, "failures.jsonl"))
    check("T51 失敗の記録（failures）に種別 empty_body が残る",
          any(r.get("file_id") == "zd0000" and r.get("error_kind") == "empty_body" for r in fails))
    code2, _ = run_fetcher(root, scenario=scen)
    m2 = manifest(root)
    new_ids = {r["file_id"] for r in m2[len(m1):]}
    check("T51 次の実行で取り直す（完了扱いにしない）: 空本文・HTML 応答の3件だけ再取得",
          code2 == 0 and new_ids == {"zd0000", "zn0000", "hx0000"}, "exit=%d new=%d" % (code2, len(new_ids)))
    units = [
        (F.body_problem(0, F.EMPTY_SHA256, "text/html", "application/vnd.slack-docs"), ("failed", "empty_body")),
        (F.body_problem(5, F.EMPTY_SHA256, "application/octet-stream", "text/csv"), ("failed", "empty_sha")),
        (F.body_problem(120, "a" * 64, "text/html; charset=utf-8", "application/octet-stream"),
         ("quarantined", "html_body")),
        (F.body_problem(120, "a" * 64, "text/html", "text/html"), None),
        (F.body_problem(60, "a" * 64, "text/csv", "text/csv"), None),
        (F.body_problem(28, "a" * 64, None, None), None),
    ]
    check("T51 判定の単体: 0バイト・空SHA・text/html・正規の小さい本文", all(g == e for g, e in units),
          "cases=%d" % len(units))
    return root


def t_monitor_permanent():
    """監視の判定（2026-10-16）: 404 などの永続失敗は失敗率に数えない。429・接続・整合・空本文・HTML 隔離は従来どおり数える。"""
    import monitor_check as M  # 試験用。CODE は sys.path に入っている
    import monitor_apply as A
    now = time.time()

    def scenario(name, groups, kinds=True, stopped=None, free=500.0, updated_off=10, pause=False,
                 extra=None, reconcile=None):
        root = fresh("t52-" + name)
        results, kind_list = [], []
        for n, res, kind in groups:
            results += [res] * n
            kind_list += [kind] * n
        st = {"state": "running", "updated_epoch": now - updated_off, "started_epoch": now - 600,
              "throughput": {"items_per_min": 40.0, "items_per_min_last_hour": 40.0},
              "recent_results": results, "disk_free_gib": free, "current_month": "2024-02",
              "processed_this_run": 1000, "remaining": 38000}
        if kinds:
            st["recent_kinds"] = kind_list
        st.update(extra or {})
        L.write_json_atomic(os.path.join(root, "status.json"), st)
        if reconcile is not None:
            os.makedirs(os.path.join(root, "reports"), mode=0o700, exist_ok=True)
            L.write_json_atomic(os.path.join(root, "reports", "reconcile-20261016-000000.json"),
                                dict({"schema": "attachment-reconcile/1"}, **reconcile))
        if stopped is not None:
            L.write_json_atomic(os.path.join(root, "control", "STOPPED_reason.json"), stopped)
        if pause:
            open(os.path.join(root, "control", "PAUSE"), "w").close()
        return root, M.check(root, disk_min_gib=50.0, now=now)

    def levels(s):
        return {f["rule"]: f["level"] for f in s["findings"]}

    cases = [
        ("404-200", [(200, "failed", "http_404")], {}, "ok"),
        ("404-429", [(150, "failed", "http_404"), (50, "failed", "http_429")], {}, "critical"),
        ("404-conn", [(150, "failed", "http_404"), (50, "failed", "network_error_reset")], {}, "critical"),
        ("404-ok", [(150, "failed", "http_404"), (50, "ok", "ok")], {}, "ok"),
        ("404-empty", [(100, "failed", "http_404"), (60, "ok", "ok"), (40, "failed", "empty_body")], {}, "warn"),
        ("size-mismatch", [(100, "quarantined", "size_mismatch"), (100, "ok", "ok")], {}, "ok"),
        ("html-body", [(100, "quarantined", "html_body"), (100, "ok", "ok")], {}, "ok"),
        ("quar-tail100-share50", [(100, "ok", "ok"), (100, "quarantined", "size_mismatch")], {}, "ok"),
        ("quar-streak-warn", [(10, "ok", "ok"), (190, "quarantined", "size_mismatch")], {}, "warn"),
        ("quar-all-200", [(200, "quarantined", "html_page")], {}, "warn"),
        ("quar-share95-tail-ok", [(190, "quarantined", "size_mismatch"), (10, "ok", "ok")], {}, "ok"),
        ("quar-plus-429", [(100, "quarantined", "size_mismatch"), (100, "failed", "http_429")], {}, "critical"),
        ("quar-plus-404", [(100, "quarantined", "size_mismatch"), (100, "failed", "http_404")], {}, "ok"),
        ("integrity-missing", [(200, "ok", "ok")], {"reconcile": {"b_missing": 1, "b_corrupt": 0,
                                                                 "b_size_mismatch_blob": 0}}, "critical"),
        ("integrity-sha", [(200, "ok", "ok")], {"reconcile": {"b_missing": 0, "b_corrupt": 2,
                                                             "b_size_mismatch_blob": 0}}, "critical"),
        ("integrity-size", [(200, "ok", "ok")], {"reconcile": {"b_missing": 0, "b_corrupt": 0,
                                                              "b_size_mismatch_blob": 1}}, "critical"),
        ("integrity-suspect", [(200, "ok", "ok")], {"reconcile": {"b_missing": 0, "b_corrupt": 0,
                                                                 "b_size_mismatch_blob": 0,
                                                                 "suspect_ok": {"sha256_mismatch": 1}}}, "critical"),
        ("integrity-zero", [(200, "ok", "ok")], {"reconcile": {"b_missing": 0, "b_corrupt": 0,
                                                              "b_size_mismatch_blob": 0, "c_orphan": 1,
                                                              "suspect_ok": {"sha256_mismatch": 0}}}, "ok"),
        ("manifest-corrupt", [(200, "ok", "ok")], {"extra": {"state": "stopped", "last_exit_code": 1,
                                                            "reason": "manifest_corrupt:x"}}, "critical"),
        ("404-few", [(30, "failed", "http_404"), (20, "ok", "ok")], {}, "ok"),
        ("429-200", [(200, "failed", "http_429")], {}, "critical"),
        ("no-kinds", [(200, "failed", None)], {"kinds": False}, "critical"),
        ("404-stopped", [(200, "failed", "http_404")], {"stopped": {"exit_code": 72, "reason": "systemic_error"}}, "critical"),
        ("404-pause", [(200, "failed", "http_404")], {"pause": True}, "warn"),
        ("404-disk", [(200, "failed", "http_404")], {"free": 10.0}, "critical"),
        ("404-stale", [(200, "failed", "http_404")], {"updated_off": 400}, "critical"),
    ]
    for name, groups, opts, expect in cases:
        _, s = scenario(name, groups, **opts)
        lv = levels(s)
        check("T53 監視 %s: 判定 %s" % (name, expect), s["verdict"] == expect,
              "verdict=%s rules=%s" % (s["verdict"], ",".join("%s:%s" % kv for kv in sorted(lv.items()))))

    _, s404 = scenario("404-detail", [(200, "failed", "http_404")])
    perm = [f for f in s404["findings"] if f["rule"] == "permanent_ratio"]
    check("T53 404 の 200 件: error_rate は出ない。permanent_ratio（ok、記録のみ）に 200 件と種別が出る",
          "error_rate" not in levels(s404) and len(perm) == 1 and perm[0]["level"] == "ok"
          and "200件" in perm[0]["detail"] and "http_404=200" in perm[0]["detail"], perm[0]["detail"] if perm else "")

    _, sq = scenario("quar-only-detail", [(200, "quarantined", "size_mismatch")])
    qd = [f for f in sq["findings"] if f["rule"] == "quarantine"]
    check("T53b 隔離 200 件: error_rate と critical は出ない。quarantine（warn）に件数と種別が出る",
          "error_rate" not in levels(sq) and sq["verdict"] == "warn" and len(qd) == 1 and qd[0]["level"] == "warn"
          and "200件" in qd[0]["detail"] and "size_mismatch=200" in qd[0]["detail"],
          qd[0]["detail"] if qd else "")
    _, si = scenario("integrity-detail", [(200, "ok", "ok")],
                     reconcile={"b_missing": 0, "b_corrupt": 3, "b_size_mismatch_blob": 0})
    idf = [f for f in si["findings"] if f["rule"] == "integrity"]
    check("T53b 整合エラー（sha256 不一致 3件）: integrity が critical、件数だけが出る",
          si["verdict"] == "critical" and len(idf) == 1 and idf[0]["level"] == "critical"
          and "sha256不一致 3件" in idf[0]["detail"], idf[0]["detail"] if idf else "")

    root_a, _ = scenario("404-apply", [(200, "failed", "http_404")])
    A.apply(root_a, None, now=now)
    check("T53 404 の 200 件: monitor_apply は PAUSE を作らない",
          not os.path.exists(os.path.join(root_a, "control", "PAUSE")))
    root_b, _ = scenario("429-apply", [(200, "failed", "http_429")])
    A.apply(root_b, None, now=now)
    check("T53 429 の 200 件: monitor_apply は PAUSE を作る（従来どおり）",
          os.path.exists(os.path.join(root_b, "control", "PAUSE")))
    root_q, _ = scenario("quar-apply", [(200, "quarantined", "size_mismatch")])
    A.apply(root_q, None, now=now)
    check("T53b 隔離 200 件: monitor_apply は PAUSE を作らない（隔離では止めない）",
          not os.path.exists(os.path.join(root_q, "control", "PAUSE")))
    root_i, _ = scenario("integrity-apply", [(200, "ok", "ok")], reconcile={"b_corrupt": 1})
    A.apply(root_i, None, now=now)
    check("T53b 整合エラー（sha256 不一致 1件）: monitor_apply は PAUSE を作る",
          os.path.exists(os.path.join(root_i, "control", "PAUSE")))

    unit = {k: M.is_permanent_failure(k) for k in ("http_404", "http_403", "http_302", "non_slack_host",
                                                  "too_large", "http_429", "http_401", "empty_body",
                                                  "html_body", "ok", "skipped", None)}
    expect_unit = {"http_404": True, "http_403": True, "http_302": True, "non_slack_host": True,
                   "too_large": True, "http_429": False, "http_401": False, "empty_body": False,
                   "html_body": False, "ok": False, "skipped": False, None: False}
    check("T53 永続失敗の判定は fetcher と同じ（attlib.is_permanent）: 404・403・3xx・転送先外は永続、429・401・空本文は非永続",
          unit == expect_unit)


# ---------- 診断の記録（2026-10-16 追加）: logs/attempts.jsonl、error_bodies/、quarantine/ ----------

ATTEMPT_KEYS = {"schema", "aseq", "ts", "run_id", "worker", "file_id", "attempt", "outcome", "error_kind",
                "http_status", "stop", "hops", "refused_by", "redirects", "retries", "conn_fail", "connect_ms",
                "reused", "ms", "n429", "retry_after_s", "ct", "cl_declared", "declared_size", "bytes_received",
                "sha256", "size_diff", "first_kind", "seen_bytes", "err_body_suppressed", "body", "script_sha12",
                "fetcher_sha12", "fetch_policy"}
MANIFEST_KEYS = {"schema", "seq", "run_id", "worklist_row_id", "worklist_sha256", "file_id", "result", "error_kind",
                 "attempts", "sha256", "size_bytes", "magic", "mime", "blob_path", "original_name", "declared_size",
                 "declared_mime", "bytes_match_declared", "source", "visibility", "month", "priority", "channel_id",
                 "channel_name", "message_ts", "thread_ts", "user", "permalink", "refs", "url_host", "downloaded_at",
                 "http_status", "content_type", "content_length", "fetch_policy"}


def attempt_rows(root):
    p = os.path.join(root, "logs", "attempts.jsonl")
    return L.load_rows(p) if os.path.exists(p) else []


def read_file_bytes(root, folder, name):
    with open(os.path.join(root, folder, name), "rb") as f:
        return f.read()


def t_attempts_kinds():
    import hashlib
    root = fresh("t52-attempts-kinds")
    rows = make_rows("k", 12)
    rows[11]["url"] = "https://other.example.invalid/files-pri/k0011.bin"
    write_worklist(root, rows)
    ids = [r["file_id"] for r in rows]
    scen = write_scenario(root, {
        ids[1]: {"kind": "err_body"}, ids[2]: {"kind": "refused_path"}, ids[3]: {"kind": "refused_host"},
        ids[4]: {"kind": "empty"}, ids[5]: {"kind": "size_mismatch"}, ids[6]: {"kind": "html"},
        ids[7]: {"kind": "network", "times": 1}, ids[8]: {"kind": "http429_once", "retry_after": 1},
        ids[9]: {"kind": "token_err"}, ids[10]: {"kind": "err_big"},
    })
    code, err = run_fetcher_env(root, scenario=scen, env_extra={"MOCK_ONCE_FLAG": os.path.join(root, "once.flag")})
    m = latest(root)
    ar = attempt_rows(root)
    by = {}
    for r in ar:
        by.setdefault(r["file_id"], []).append(r)
    last_ok = all(by.get(f) and by[f][-1]["outcome"] == m[f]["result"] for f in m)
    check("T52 試行ごとの記録: 各件の最後の試行の結果が manifest の最新の結果と一致",
          code == 0 and last_ok and set(by) == set(m), "exit=%d files=%d" % (code, len(m)))
    keys_ok = all(set(r) == ATTEMPT_KEYS for r in ar)
    mkeys_ok = all(set(r) == MANIFEST_KEYS for r in manifest(root))
    check("T52 attempts の項目と manifest の項目が想定どおり（manifest の構造は変わらない）",
          keys_ok and mkeys_ok, "attempt_keys=%s manifest_keys=%s" % (keys_ok, mkeys_ok))
    lp = os.path.join(root, "logs", "attempts.jsonl")
    check("T52 attempts.jsonl と保存先は 0600・ディレクトリは 0700",
          stat.S_IMODE(os.stat(lp).st_mode) == 0o600 and stat.S_IMODE(os.stat(os.path.join(root, "error_bodies")).st_mode) == 0o700
          and stat.S_IMODE(os.stat(os.path.join(root, "quarantine")).st_mode) == 0o700,
          oct(stat.S_IMODE(os.stat(lp).st_mode)))
    c = by.get(ids[2], [{}])[-1]
    check("T52 転送先のパスが許可外（path）と、ホストが許可外（host）の区別",
          c.get("refused_by") == "path" and c.get("hops", [{}])[-1] == {"h": "ws", "p": "other", "s": "refused"}
          and by[ids[3]][-1].get("refused_by") == "host"
          and by[ids[3]][-1].get("hops", [{}])[-1] == {"h": "other", "p": "/files-pri/", "s": "refused"},
          "path=%s host=%s" % (c.get("refused_by"), by[ids[3]][-1].get("refused_by")))
    pf = by[ids[11]][-1]
    check("T52 取得前のホスト拒否（prefilter）も記録。送っていない（refused_local）",
          pf.get("error_kind") == "non_slack_host" and pf.get("refused_by") == "host"
          and pf.get("hops") == [{"h": "other", "p": "/files-pri/", "s": "refused_local"}]
          and pf.get("script_sha12") is None, str(pf.get("hops")))
    e1 = by[ids[1]][-1]
    body1 = read_file_bytes(root, "error_bodies", e1["sha256"]) if e1.get("sha256") else b""
    check("T52 404 の本文（小さい）は error_bodies/ に sha256 名で保存、内容と sha256 が一致",
          e1["body"] == {"store": "error_bodies", "reason": "stored"} and body1 == b"nope-missing"
          and hashlib.sha256(body1).hexdigest() == e1["sha256"] and e1["first_kind"] == "text",
          str(e1.get("body")))
    e9 = by[ids[9]][-1]
    err_names = os.listdir(os.path.join(root, "error_bodies"))
    leaked = any(b"xox" in read_file_bytes(root, "error_bodies", n) for n in err_names)
    check("T52 トークンらしい応答は本文を保存しない（理由だけ残す）",
          e9["err_body_suppressed"] == "token_like" and e9["body"] == {"store": None, "reason": "not_received"}
          and not leaked, "suppressed=%s leaked=%s" % (e9.get("err_body_suppressed"), leaked))
    e10 = by[ids[10]][-1]
    check("T52 本文が大きいエラーは先頭だけ保存。受信バイト数（seen）と保存したバイト数を区別",
          e10["seen_bytes"] == 5000 and e10["bytes_received"] == 2048 and e10["body"]["store"] == "error_bodies"
          and len(read_file_bytes(root, "error_bodies", e10["sha256"])) == 2048,
          "seen=%s got=%s" % (e10.get("seen_bytes"), e10.get("bytes_received")))
    q5 = by[ids[5]][-1]
    q5_body = read_file_bytes(root, "quarantine", q5["sha256"]) if q5.get("sha256") else b""
    check("T52 サイズ不一致の隔離: 本文を quarantine/ に保存、size_diff は -5",
          q5["outcome"] == "quarantined" and q5["error_kind"] == "size_mismatch" and q5["body"]["store"] == "quarantine"
          and len(q5_body) == q5["bytes_received"] and q5["size_diff"] == -5, str(q5.get("size_diff")))
    q6 = by[ids[6]][-1]
    q6_body = read_file_bytes(root, "quarantine", q6["sha256"]) if q6.get("sha256") else b""
    check("T52 HTML の隔離: 本文を quarantine/ に保存、first_kind は html",
          q6["outcome"] == "quarantined" and q6["body"]["store"] == "quarantine" and q6["first_kind"] == "html"
          and q6_body.startswith(b"<!DOCTYPE html>"), str(q6.get("error_kind")))
    z4 = by[ids[4]][-1]
    # 判定の順は従来どおり（宣言サイズとの不一致の隔離が、空本文の判定より先）。空本文の本文は残らない
    check("T52 空本文（宣言サイズあり）は size_mismatch の隔離。受信 0 バイトなので本文は残らない",
          z4["outcome"] == "quarantined" and z4["error_kind"] == "size_mismatch" and z4["bytes_received"] == 0
          and z4["sha256"] is None and z4["first_kind"] == "empty" and z4["body"] == {"store": None, "reason": "not_received"},
          str(z4.get("error_kind")))
    n7 = by[ids[7]]
    check("T52 接続の失敗は retry の行を残し、その後の成功も記録（試行ごと）",
          [r["outcome"] for r in n7] == ["retry", "ok"] and str(n7[0]["error_kind"]).startswith("network_error")
          and n7[0]["attempt"] == 1 and n7[1]["attempt"] == 2, str([r["outcome"] for r in n7]))
    r8 = by[ids[8]]
    check("T52 429 は n429 と Retry-After を残す。取り直して ok",
          [r["outcome"] for r in r8] == ["retry", "ok"] and r8[0]["n429"] == 1 and r8[0]["retry_after_s"] == 1
          and r8[0]["http_status"] == 429, str([r.get("n429") for r in r8]))
    ok0 = by[ids[0]][-1]
    check("T52 ok の行: 本文は blobs/ 側（body は null）、sha256 と受信バイト数あり",
          ok0["outcome"] == "ok" and ok0["body"] is None and ok0["sha256"] and ok0["bytes_received"] > 0,
          str(ok0.get("outcome")))
    raw = json.dumps(ar, ensure_ascii=False)
    check("T52 attempts に URL・クエリ・ファイル名の値を含まない（区分と数だけ）",
          "https://" not in raw and ".bin" not in raw and "?" not in raw, "ok")
    import fetcher as F
    check("T52 版の識別: fetcher_sha12 は現在の fetcher.py と一致、WSL の版は frame の値（試験用の固定値）",
          all(r["fetcher_sha12"] == F.FETCHER_SHA12 for r in ar)
          and all(r["script_sha12"] == "0123456789ab" for r in ar if r["file_id"] != ids[11]),
          "ok")
    return root


def t_attempts_parallel():
    root = fresh("t53-attempts-parallel")
    rows = make_rows("q", 60)
    write_worklist(root, rows)
    scen = {}
    for i, r in enumerate(rows):
        if i % 3 == 0:
            scen[r["file_id"]] = {"kind": "http404"}
        elif i % 3 == 1:
            scen[r["file_id"]] = {"kind": "err_body"}
    path = write_scenario(root, scen)
    code, _ = run_fetcher(root, scenario=path, extra=["--workers", "3", "--batch", "5"])
    ar = attempt_rows(root)
    m = latest(root)
    seqs = sorted(r["aseq"] for r in ar)
    workers = {r["worker"] for r in ar if r["script_sha12"] is not None}
    last = {}
    for r in ar:
        last[r["file_id"]] = r["outcome"]
    ok = code == 0 and len(ar) == len(manifest(root)) == 60 and seqs == list(range(1, 61)) \
        and workers <= {0, 1, 2} and workers and all(last.get(f) == m[f]["result"] for f in m)
    check("T53 並列（3）で行が混ざらない: 1件1行、通し番号は 1..60 の連続、結果が manifest と一致",
          ok, "exit=%d rows=%d seq_ok=%s workers=%s" % (code, len(ar), seqs == list(range(1, 61)), sorted(workers)))
    return root


def t_attempts_resume_and_tail():
    root = fresh("t54-attempts-resume")
    write_worklist(root, make_rows("r", 3))
    code0, _ = run_fetcher(root)
    prev = attempt_rows(root)
    prev_max = max(r["aseq"] for r in prev)
    with open(os.path.join(root, "logs", "attempts.jsonl"), "ab") as f:
        f.write(b'{"schema":"attachment-attempt/1","aseq":')  # 電源断で途中まで書かれた行を想定
    write_worklist(root, make_rows("r", 3) + make_rows("s", 2, start=3))
    code1, _ = run_fetcher(root)
    now = attempt_rows(root)
    new = [r for r in now if r["aseq"] > prev_max]
    check("T54 再開: 途中の行は取り除かれ、通し番号は続きから（重複なし）、完了分は再記録しない",
          code0 == 0 and code1 == 0 and len(now) == len(prev) + 2 and [r["aseq"] for r in new] == [prev_max + 1, prev_max + 2]
          and all(r["file_id"].startswith("s") for r in new), "rows=%d new=%d" % (len(now), len(new)))
    return root


def t_keep_body_guards():
    import argparse
    import hashlib
    import fetcher as F
    root = fresh("t55-keep-guards")
    L.ensure_dirs(L.Layout(root))
    fx = F.Fetcher(argparse.Namespace(root=root, max_items=0, workers=1))
    counter = [0]

    def keep(data, group):
        counter[0] += 1
        tp = os.path.join(root, "tmp", "g%d.part" % counter[0])
        with open(tp, "wb") as f:
            f.write(data)
        sha = hashlib.sha256(data).hexdigest()
        r = fx.keep_body(tp, sha, len(data), group)
        return r, sha, os.path.exists(tp)

    check("T55 隔離の本文の上限は、1件の取得の上限（2GiB）と同じ", F.QUAR_FILE_MAX == 2 * F.GIB
          and F.parse_args([]).max_file_bytes == F.QUAR_FILE_MAX)
    orig_file_cap = F.QUAR_FILE_MAX
    try:
        F.QUAR_FILE_MAX = 4 * F.MIB
        r, _, tmp_left = keep(b"x" * (F.QUAR_FILE_MAX + 1), "quarantine")
    finally:
        F.QUAR_FILE_MAX = orig_file_cap
    check("T55 隔離の本文が上限を超える: 保存せず、サイズと理由だけ（一時ファイルは消す）",
          r == {"store": None, "reason": "over_cap"} and not tmp_left, str(r))
    big = b"x" * (5 * F.MIB)
    r, sha_big, _ = keep(big, "quarantine")
    check("T55 4MiB を超える隔離の本文も保存する", r == {"store": "quarantine", "reason": "stored"}
          and os.path.getsize(os.path.join(root, "quarantine", sha_big)) == len(big), str(r))
    edge = b"y" * (F.MIB - 3) + b"xoxb-9 " + b"y" * 100
    r, _, _ = keep(edge, "quarantine")
    check("T55 分けて読む境目にまたがるトークンらしい文字列も見つける", r == {"store": None, "reason": "token_like"}, str(r))
    fx.quar_bytes = 0
    orig_free = F.free_gib
    try:
        F.free_gib = lambda p: 1.0
        r, _, tmp_left = keep(b"abc", "quarantine")
    finally:
        F.free_gib = orig_free
    check("T55 空きが 20GiB 未満: 本文は保存しない（low_disk）",
          r == {"store": None, "reason": "low_disk"} and not tmp_left, str(r))
    r, sha_tok, _ = keep(b"hello xoxb-1-2-3 world", "error_bodies")
    check("T55 トークンらしい文字列を含む本文は保存しない（token_like）",
          r == {"store": None, "reason": "token_like"} and not os.path.exists(os.path.join(root, "error_bodies", sha_tok)),
          str(r))
    r, sha_ok, tmp_left = keep(b"plain body", "quarantine")
    p_ok = os.path.join(root, "quarantine", sha_ok)
    check("T55 通常の隔離: 保存（0600）、内容一致、合計の計数が増える",
          r == {"store": "quarantine", "reason": "stored"} and not tmp_left and os.path.exists(p_ok)
          and stat.S_IMODE(os.stat(p_ok).st_mode) == 0o600 and open(p_ok, "rb").read() == b"plain body"
          and fx.quar_bytes == len(b"plain body"), str(r))
    r, _, _ = keep(b"plain body", "quarantine")
    check("T55 同じ内容は重複として扱い、二重に保存しない", r == {"store": "quarantine", "reason": "duplicate"}, str(r))
    orig_cap = F.QUAR_TOTAL_MAX
    try:
        F.QUAR_TOTAL_MAX = fx.quar_bytes + 5
        r, _, _ = keep(b"123456", "quarantine")
    finally:
        F.QUAR_TOTAL_MAX = orig_cap
    check("T55 合計の上限を超える: 保存しない（total_cap）", r == {"store": None, "reason": "total_cap"}, str(r))
    r, _, _ = keep(b"E" * 5000, "error_bodies")
    check("T55 エラー応答の本文が 4KiB を超える: 保存しない（over_cap）", r == {"store": None, "reason": "over_cap"}, str(r))
    r, _, _ = keep(b"", "error_bodies")
    check("T55 本文が 0 バイト: not_received", r == {"store": None, "reason": "not_received"}, str(r))
    return root


def t_index_dict_source_ref():
    root = fresh("t72-index-dict")
    rows = make_rows("ix", 3)
    rows[0]["refs"][0]["source_ref"] = {"kind": "private"}
    rows[1]["refs"][0]["source_ref"] = {"sheet": "s", "row": 2}
    write_worklist(root, rows)
    code, _ = run_fetcher(root)
    RI.build(root)
    con = sqlite3.connect(os.path.join(root, "index.sqlite"))
    got = dict(con.execute("SELECT file_id, source_ref FROM refs"))
    con.close()
    check("T72 source_ref が辞書の行があっても索引を作れる（JSON の文字列で入る）",
          code == 0 and json.loads(got["ix0000"]) == {"kind": "private"} and got["ix0002"] == "src-ix-2"
          and json.loads(got["ix0001"]) == {"row": 2, "sheet": "s"}, str(sorted(got)))


def snapshot(folder):
    """folder の各ファイルの (inode, 更新時刻, 大きさ, 内容の SHA-256)。"""
    out = {}
    for name in sorted(os.listdir(folder)):
        path = os.path.join(folder, name)
        st = os.stat(path)
        out[name] = (st.st_ino, st.st_mtime_ns, st.st_size, L.sha256_file(path))
    return out


def t_quarantine_kept_on_refetch():
    """隔離の本文がある件を取り直しても、今ある本文は消えず、書き直されない。"""
    names = ["同じ内容", "違う内容", "404", "ok になる", "毎回途中で切れる"]
    files = [{"size": 4000 + n} for n in range(len(names))]
    root, rows = real_wsl_fixture("t73-quar-keep", files, rows_prefix="qk")
    for row, one in zip(rows, files):
        row["declared_size"] = one["size"] + 1  # 大きさが合わないので隔離になる
    write_worklist(root, rows)
    code, _ = run_real_wsl(root, {})
    folder = os.path.join(root, "quarantine")
    for name in os.listdir(folder):
        os.utime(os.path.join(folder, name), (1_700_000_000, 1_700_000_000))  # 書き直せば時刻が変わる
    before = snapshot(folder)
    rows_before = manifest(root)
    check("T73 準備: 5 件が隔離され、本文が 5 つある",
          code == 0 and count_results(root) == {"quarantined": 5} and len(before) == 5, str(count_results(root)))
    spec = {r["file_id"]: dict(f) for r, f in zip(rows, files)}
    spec[rows[1]["file_id"]]["size"] += 500
    spec[rows[2]["file_id"]]["status"] = 404
    rows[3]["declared_size"] = files[3]["size"]
    spec[rows[4]["file_id"]]["cut"] = 100
    write_worklist(root, rows)
    with open(os.path.join(root, "fake-files.json"), "w", encoding="utf-8") as f:
        json.dump(spec, f)
    ids = os.path.join(root, "input", "ids.txt")
    with open(ids, "w", encoding="utf-8") as f:
        f.write("".join(r["file_id"] + "\n" for r in rows))
    run_real_wsl(root, {}, extra=["--refetch-file-ids", ids])
    after = snapshot(folder)
    lt = latest(root)
    got = [(lt[r["file_id"]]["result"], lt[r["file_id"]].get("error_kind")) for r in rows]
    check("T73 取り直しの結果: 隔離（同じ内容・違う内容）、404、ok、切断は失敗のまま",
          got[0] == ("quarantined", "size_mismatch") and got[1] == ("quarantined", "size_mismatch")
          and got[2] == ("failed", "http_404") and got[3] == ("ok", None) and got[4][0] != "ok", str(got))
    check("T73 前からある隔離の本文は、消えず、書き直されない（inode・時刻・大きさ・内容が同じ）",
          all(after.get(k) == v for k, v in before.items()), "before=%d after=%d" % (len(before), len(after)))
    added = {k: v for k, v in after.items() if k not in before}
    # 隔離の行の manifest には sha256 が無い。本文との対応は attempts.jsonl にある
    changed = [a["sha256"] for a in attempt_rows(root) if a["file_id"] == rows[1]["file_id"]]
    check("T73 増えるのは、内容が変わった 1 件の新しい本文だけ（名前は内容の SHA-256）",
          len(changed) == 2 and list(added) == [changed[-1]] and all(k == v[3] for k, v in after.items()),
          "added=%d attempts=%d" % (len(added), len(changed)))
    check("T73 manifest の前からの行は変わらない", manifest(root)[:len(rows_before)] == rows_before)


def t_url_appears_later():
    root = fresh("t71-url-later")
    rows = make_rows("nu", 4)
    good = [r["url"] for r in rows]
    for r, reason in zip(rows[:3], ["network", "api_hidden_by_limit", "api_file_not_found"]):
        r["url"], r["skip_reason"] = None, reason
    write_worklist(root, rows)
    code, _ = run_fetcher(root)
    check("T71 準備: URL の無い 3 件は skipped、1 件は ok",
          code == 0 and count_results(root) == {"skipped": 3, "ok": 1}, "exit=%d %s" % (code, count_results(root)))
    before = len(manifest(root))
    run_fetcher(root)
    check("T71 URL が無いままなら、行は増えない", len(manifest(root)) == before)
    rows[0]["url"], rows[1]["url"] = good[0], good[1]
    rows[2]["url"] = "https://docs.google.com/document/d/x"
    write_worklist(root, rows)
    code, _ = run_fetcher(root)
    lt = latest(root)
    check("T71 後の一覧で files.slack.com の URL が出た 2 件を取る",
          code == 0 and len(manifest(root)) == before + 2
          and all(lt[r["file_id"]]["result"] == "ok" for r in rows[:2]), "exit=%d %s" % (code, count_results(root)))
    check("T71 ほかのホストの URL が出た件は skipped のまま", lt[rows[2]["file_id"]]["result"] == "skipped")
    run_fetcher(root)
    check("T71 取った後は、行は増えない", len(manifest(root)) == before + 2)


# ---------- 07PC 側の本物の fetch_wsl.py（偽の接続）と、取り直し ----------

WSL_SOURCE = os.path.join(HERE, "..", "wsl", "fetch_wsl.py")
FAKE_FILES_WSL = os.path.join(HERE, "fake_files_wsl.py")


def real_wsl_fixture(name, files, limits=None, rows_prefix="w"):
    """files: [(file_id の番号, 偽のファイルの指定)]。worklist の宣言サイズは指定の size。"""
    root = fresh(name)
    rows = make_rows(rows_prefix, len(files))
    spec = {}
    for row, one in zip(rows, files):
        row["declared_size"] = one["size"]
        row["declared_mime"] = "application/pdf"
        spec[row["file_id"]] = one
    write_worklist(root, rows)
    with open(os.path.join(root, "fake-files.json"), "w", encoding="utf-8") as f:
        json.dump(spec, f)
    return root, rows


def run_real_wsl(root, limits, extra=None, worklist=None, use_http=False):
    wl = worklist or os.path.join(root, "input", "worklist.jsonl")
    env = env_for(root, wl)
    env["SLACK_ATTACH_TRANSPORT"] = json.dumps([PY, FAKE_FILES_WSL])
    env["FAKE_FILES"] = os.path.join(root, "fake-files.json")
    env["FAKE_LIMITS"] = json.dumps(limits)
    env["FAKE_TRACE"] = os.path.join(root, "fake-trace.jsonl")
    env["FAKE_STATE"] = os.path.join(root, "fake-state")
    env["FAKE_HTTP"] = "1" if use_http else ""
    p = subprocess.run(fetcher_args(root, ["--worklist", wl] + (extra or [])), env=env,
                       capture_output=True, timeout=300)
    return p.returncode, p.stderr.decode("utf-8", "replace")


def reads(root, fid):
    path = os.path.join(root, "fake-trace.jsonl")
    if not os.path.exists(path):
        return []
    with open(path, encoding="utf-8") as f:
        return [r["n"] for r in map(json.loads, f) if r["fid"] == fid]


def t_real_wsl_streaming():
    import fake_files_wsl as FF
    limits = {"STREAM_MIN": 256 * 1024, "CHUNK": 64 * 1024}
    big = 5 * 1024 * 1024 + 123
    files = [{"size": big}, {"size": 1000}, {"size": 256 * 1024}, {"size": 256 * 1024 + 1}]
    root, rows = real_wsl_fixture("t60-wsl-stream", files)
    code, err = run_real_wsl(root, limits)
    lt = latest(root)
    ids = [r["file_id"] for r in rows]
    check("T60 本物の fetch_wsl.py: 全件 ok（大きい分は逐次、小さい分と境目は従来の読み方）",
          code == 0 and all(lt[i]["result"] == "ok" for i in ids), "exit=%d %s" % (code, count_results(root)))
    same = all(lt[i]["sha256"] == FF.expected_sha256(i, f["size"]) and lt[i]["size_bytes"] == f["size"]
               for i, f in zip(ids, files) if i in lt and lt[i]["result"] == "ok")
    check("T60 sha256 と大きさは、偽のファイルの内容と一致する", same)
    check("T60 逐次の本体は 1 回の読み取りが CHUNK 以下（全体をメモリに溜めない）",
          max(reads(root, ids[0])) <= 64 * 1024 and sum(reads(root, ids[0])) == big
          and max(reads(root, ids[3])) <= 64 * 1024, "max=%d" % max(reads(root, ids[0])))
    check("T60 境目（STREAM_MIN ちょうど）は 1 回で読む", reads(root, ids[2])[0] == 256 * 1024, str(reads(root, ids[2])[:3]))
    check("T60 blob の内容と tmp の後始末", len(blob_files(root)) == 4 and os.listdir(os.path.join(root, "tmp")) == [])

    # 途中で切れる: 続きのフレームを書かずに終了し、取得担当が取り直す
    root, rows = real_wsl_fixture("t61-wsl-cut", [{"size": big, "cut": 1024 * 1024, "cut_times": 1}, {"size": 2000}])
    code, err = run_real_wsl(root, limits)
    lt = latest(root)
    kinds = [a["error_kind"] for a in attempt_rows(root) if a["file_id"] == rows[0]["file_id"]]
    check("T61 逐次の途中で 1 回切れる: truncated_stream で取り直して ok。全件に効く不具合にはしない",
          code == 0 and count_results(root) == {"ok": 2} and kinds == ["truncated_stream", None]
          and "systemic" not in err, "exit=%d kinds=%s" % (code, kinds))
    check("T61 取り直した本体の sha256 は一致し、tmp に残骸がない",
          lt[rows[0]["file_id"]]["sha256"] == FF.expected_sha256(rows[0]["file_id"], big)
          and os.listdir(os.path.join(root, "tmp")) == [])

    # 毎回切れる: ok にしない。上限の回数で失敗として記録するか、接続の失敗として止める
    root, rows = real_wsl_fixture("t62-wsl-cut-always", [{"size": big, "cut": 1024 * 1024}])
    code, err = run_real_wsl(root, limits)
    done = latest(root).get(rows[0]["file_id"])
    check("T62 毎回途中で切れる: ok にせず、blob を作らない",
          code != 0 and (done is None or done["result"] != "ok") and not blob_files(root),
          "exit=%d result=%s" % (code, done and done["result"]))

    # 宣言の長さが上限を超える: 本体を読まずに too_large。同じバッチの次の件は取れる
    root, rows = real_wsl_fixture("t63-wsl-over", [{"size": big}, {"size": 3000}])
    code, err = run_real_wsl(root, dict(limits, MAX_BODY=1024 * 1024))
    lt = latest(root)
    check("T63 Content-Length が上限を超える: 本体を読まずに too_large、次の件は ok",
          code == 0 and lt[rows[0]["file_id"]]["error_kind"] == "too_large"
          and lt[rows[1]["file_id"]]["result"] == "ok" and sum(reads(root, rows[0]["file_id"])) == 0,
          "exit=%d read=%d" % (code, sum(reads(root, rows[0]["file_id"]))))

    # Content-Length が無い: メモリに読む上限まで
    root, rows = real_wsl_fixture("t64-wsl-nolen", [{"size": 600 * 1024, "cl": False}, {"size": 3 * 1024 * 1024, "cl": False}])
    code, err = run_real_wsl(root, dict(limits, BUFFER_MAX=1024 * 1024))
    lt = latest(root)
    check("T64 Content-Length が無い: BUFFER_MAX 以下は ok、超えれば too_large",
          code == 0 and lt[rows[0]["file_id"]]["result"] == "ok"
          and lt[rows[1]["file_id"]]["error_kind"] == "too_large", "exit=%d %s" % (code, count_results(root)))

    # 逐次でない本体が短く切れる: 07PC 側の中で取り直す（従来の動作）
    root, rows = real_wsl_fixture("t65-wsl-short", [{"size": 4000, "cut": 100, "cut_times": 1}])
    code, err = run_real_wsl(root, limits)
    a = attempt_rows(root)
    check("T65 小さい本体が短く切れる: 07PC 側の中で取り直して ok（取得担当の試行は 1 回）",
          code == 0 and count_results(root) == {"ok": 1} and len(a) == 1 and a[0]["retries"] == 1,
          "exit=%d attempts=%d" % (code, len(a)))

    w = FF.load_wsl()
    import fetcher as F
    check("T66 本物の定数: 07PC の 1 件の上限は NixOS の --max-file-bytes の既定と同じ",
          w.MAX_BODY == F.parse_args([]).max_file_bytes == 2 * 1024 * 1024 * 1024
          and w.STREAM_MIN <= w.BUFFER_MAX <= w.MAX_BODY and w.CHUNK <= w.STREAM_MIN)


def t_real_wsl_over_http():
    """標準の http.client と手元の HTTP サーバーで、逐次の読み取りと接続の使い回しを確かめる。"""
    import fake_files_wsl as FF
    limits = {"STREAM_MIN": 256 * 1024, "CHUNK": 64 * 1024, "BUFFER_MAX": 1024 * 1024, "MAX_BODY": 16 * 1024 * 1024}
    files = [{"size": 5 * 1024 * 1024 + 7}, {"size": 1000},
             {"size": 3 * 1024 * 1024, "cut": 1024 * 1024, "cut_times": 1}, {"size": 2000, "cut": 100, "cut_times": 1},
             {"size": 17 * 1024 * 1024}, {"size": 600 * 1024, "cl": False}, {"size": 2 * 1024 * 1024, "cl": False},
             {"size": 4 * 1024 * 1024}, {"size": 800}]
    root, rows = real_wsl_fixture("t70-wsl-http", files, rows_prefix="h")
    code, err = run_real_wsl(root, limits, use_http=True)
    lt = latest(root)
    ids = [r["file_id"] for r in rows]
    got = [(lt.get(i) or {}).get("result") if (lt.get(i) or {}).get("result") == "ok"
           else (lt.get(i) or {}).get("error_kind") for i in ids]
    check("T70 http.client で通し: 大きい・小さい・途中の切断は ok、上限超え（長さあり・なし）は too_large",
          code == 0 and got == ["ok", "ok", "ok", "ok", "too_large", "ok", "too_large", "ok", "ok"],
          "exit=%d %s" % (code, got))
    check("T70 ok の全件の sha256 と大きさが一致し、tmp に残骸がない",
          all(lt[i]["sha256"] == FF.expected_sha256(i, f["size"]) and lt[i]["size_bytes"] == f["size"]
              for i, f in zip(ids, files) if lt[i]["result"] == "ok")
          and os.listdir(os.path.join(root, "tmp")) == [])
    check("T70 逐次で読み切った接続は使い回す", len(reads(root, "-conn-reused")) >= 1,
          "reused=%d" % len(reads(root, "-conn-reused")))
    return root


def t_retry_worklist():
    import fake_files_wsl as FF
    import make_retry_worklist as MR
    import contextlib
    import io
    limits = {"STREAM_MIN": 256 * 1024, "CHUNK": 64 * 1024}
    files = [{"size": 3 * 1024 * 1024}, {"size": 2 * 1024 * 1024}, {"size": 1500}, {"size": 1700}]
    root, rows = real_wsl_fixture("t67-retry", files, rows_prefix="rt")
    code, _ = run_real_wsl(root, dict(limits, MAX_BODY=1024 * 1024))
    before = manifest(root)
    check("T67 準備: 小さい上限では大きい 2 件が too_large",
          code == 0 and count_results(root) == {"ok": 2, "failed": 2}, str(count_results(root)))
    code, _ = run_real_wsl(root, limits)
    check("T67 同じ一覧を流し直しても too_large は飛ばす（恒久的な失敗）",
          code == 0 and len(manifest(root)) == len(before), "rows=%d->%d" % (len(before), len(manifest(root))))
    # 1 件は日次の一覧にもあり、そちらの URL を優先する。確認用ファイル（ok の件）も一覧に入る
    daily = dict(rows[0], url=rows[0]["url"] + "?from=daily")
    with open(os.path.join(root, "input", "worklist-db-20261126-050000.jsonl"), "w", encoding="utf-8") as f:
        f.write(json.dumps(daily) + "\n")
    write_canary_config(root, rows[2]["file_id"])
    buf = io.StringIO()
    with contextlib.redirect_stdout(buf):
        rc = MR.main(["--root", root, "--kind", "too_large", "--label", "t"])
    out = buf.getvalue()
    wl = os.path.join(root, "input", "worklist.retry-too_large-t.jsonl")
    ids = os.path.join(root, "input", "refetch-ids.too_large-t.txt")
    with open(wl, encoding="utf-8") as f:
        made = [json.loads(line) for line in f]
    with open(ids, encoding="utf-8") as f:
        listed = [s for s in f.read().split("\n") if s and not s.startswith("#")]
    check("T68 取り直しの一覧: too_large の 2 件（小さい順）と確認用の 1 行。ID の一覧は 2 件",
          rc == 0 and [r["file_id"] for r in made] == [rows[1]["file_id"], rows[0]["file_id"], rows[2]["file_id"]]
          and listed == [rows[1]["file_id"], rows[0]["file_id"]] and "targets=2 listed=2 without_url=0" in out
          and "canary_row=yes latest_canary=ok" in out, out.strip())
    check("T68 日次の一覧の URL を優先し、出力は 0600、標準出力に ID と URL を出さない",
          made[1]["url"].endswith("?from=daily") and stat.S_IMODE(os.stat(wl).st_mode) == 0o600
          and stat.S_IMODE(os.stat(ids).st_mode) == 0o600 and rows[0]["file_id"] not in out and "https://" not in out)
    with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
        rc2 = MR.main(["--root", root, "--kind", "too_large", "--label", "t"])
    check("T68 同じ名前の出力は置き換えない", rc2 == 1)
    code, _ = run_real_wsl(root, limits, extra=["--refetch-file-ids", ids, "--workers", "1"], worklist=wl)
    lt = latest(root)
    m = manifest(root)
    check("T69 取り直し: 指定の 2 件だけを足して ok。確認用の行は取らない",
          code == 0 and len(m) == len(before) + 2 and m[:len(before)] == before
          and all(lt[i]["result"] == "ok" for i in listed), "exit=%d rows=%d->%d" % (code, len(before), len(m)))
    check("T69 取り直した 2 件の sha256 が一致し、索引を作り直せる",
          all(lt[r["file_id"]]["sha256"] == FF.expected_sha256(r["file_id"], f["size"])
              for r, f in zip(rows[:2], files[:2])) and RI.main(["--root", root]) in (0, None))
    return root


def main():
    assert os.path.realpath(TEST_BASE).startswith(os.path.realpath(HOME))
    os.makedirs(TEST_BASE, mode=0o700, exist_ok=True)
    root01 = t_normal_and_resume()
    t_power_cut(root01)
    t_sigterm_resume()
    t_429_streak()
    t_quarantine_and_truncation()
    t_eof_mid_recovers()
    t_transport_repeat()
    t_repeated_404()
    t_repeated_503_stops()
    t_permanent_302_host()
    t_legacy_302_is_retried()
    t_401_systemic()
    t_html_repeated_no_stop()
    t_quarantine_100_no_stop()
    t_quarantine_limit_500()
    t_quarantine_streak_reset()
    t_transient_still_stops()
    t_max_items()
    t_canary()
    t_canary_async()
    t_disk_low()
    t_pause_and_stop()
    t_double_start()
    t_prefail()
    t_network_and_retry_on_rerun()
    root_recon = t_reconcile()
    t_suspect_ok()
    t_notice_ok()
    t_index_export_verify(root_recon)
    t_manifest_corrupt_middle()
    t_parallel_same_result()
    t_parallel_range()
    t_parallel_stop_401()
    t_parallel_repeat_503()
    t_parallel_429_global_wait()
    t_parallel_integrity()
    t_refetch_listed_only()
    t_empty_and_html_not_ok()
    t_monitor_permanent()
    t_attempts_kinds()
    t_attempts_parallel()
    t_attempts_resume_and_tail()
    t_keep_body_guards()
    t_url_appears_later()
    t_index_dict_source_ref()
    if os.path.exists(WSL_SOURCE):
        t_quarantine_kept_on_refetch()
        t_real_wsl_streaming()
        t_real_wsl_over_http()
        t_retry_worklist()
    else:
        print("SKIP T60-T69: wsl/fetch_wsl.py が無い配置（リポジトリの scripts/attachments/ で実行する）")
    n_pass = sum(1 for _, ok, _ in RESULTS if ok)
    n_fail = len(RESULTS) - n_pass
    print("\n合計 %d 件: 合格 %d、不合格 %d" % (len(RESULTS), n_pass, n_fail))
    return 0 if n_fail == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
