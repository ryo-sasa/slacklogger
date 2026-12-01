#!/usr/bin/env python3
"""テスト用の偽の取得先（fetch_wsl.py の代わり）。Slackには接続しない。

標準入力のJSON行 {"file_id","url"} を読み、fetch_wsl.py と同じフレーム形式で返す:
  1行のJSONヘッダー（file_id, http_status, content_type, content_length, redirects,
  retries, stop, body_len, ms）の後に body_len バイト。

環境変数:
  MOCK_WORKLIST  宣言サイズ（declared_size）を file_id から引くための worklist.jsonl
  MOCK_SCENARIO  file_id ごとの振る舞い（JSON。無ければ全件 ok）
  MOCK_STATE     試行回数を数えるファイル（times 指定の振る舞いに使う）
  MOCK_DELAY     件ごとの遅延（秒）
  MOCK_TRACE     指定があれば、起動と429の時刻を1行ずつ追記する（並列の試験の照合に使う）
  MOCK_ONCE_FLAG http429_once の印。最初に作れた1回だけ 429 を返す（O_EXCL で原子的）
"""
import hashlib
import json
import os
import random
import sys
import time


def load_json(path, default):
    if not path or not os.path.exists(path):
        return default
    with open(path, encoding="utf-8") as f:
        return json.load(f)


def declared_sizes():
    sizes = {}
    path = os.environ.get("MOCK_WORKLIST")
    if path and os.path.exists(path):
        with open(path, encoding="utf-8") as f:
            for line in f:
                if line.strip():
                    r = json.loads(line)
                    sizes[r["file_id"]] = r.get("declared_size")
    return sizes


def make_body(seed_key, size):
    """決まったバイト列。seed_key が同じなら、常に同じ内容になる（重複の再現に使う）。"""
    seed = int(hashlib.sha256(seed_key.encode("utf-8")).hexdigest()[:16], 16)
    rnd = random.Random(seed)
    kind = seed % 3
    if kind == 0:
        head = b"\x89PNG\r\n\x1a\n"
    elif kind == 1:
        head = b"%PDF-1.4\n"
    else:
        head = b""
    if size <= len(head):
        return head[:size]
    if kind == 2:
        filler = bytes(rnd.choice(b"abcdefghijklmnopqrstuvwxyz \n") for _ in range(size - len(head)))
    else:
        filler = bytes(rnd.randrange(1, 256) for _ in range(size - len(head)))
    return head + filler


def text_body(size):
    """宣言サイズどおりの、ASCII の文字だけの本文（CSV 風の行）。"""
    unit = b"id,name,value\r\n1,alpha,100\r\n"
    return (unit * (size // len(unit) + 1))[:size]


def html_body():
    return b"<!DOCTYPE html><html><head><title>login</title></head><body>sign in</body></html>"


def trace(ev):
    path = os.environ.get("MOCK_TRACE")
    if path:
        with open(path, "a", encoding="utf-8") as f:
            f.write(json.dumps({"ev": ev, "t": time.time()}) + "\n")


def next_canary_call(base):
    """確認（1件だけの処理）の回数を、印のファイルで数える（1から。並列の mock と状態ファイルを共有しない）。"""
    n = 1
    while True:
        try:
            os.close(os.open("%s.canary-%d" % (base, n), os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600))
            return n
        except FileExistsError:
            n += 1


def take_once():
    flag = os.environ.get("MOCK_ONCE_FLAG")
    if not flag:
        return False
    try:
        os.close(os.open(flag, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600))
    except FileExistsError:
        return False
    return True


def first_kind_of(body):
    """fetch_wsl.py の first_kind と同じ区分（empty・zip・html・json・text・binary）。"""
    head = bytes(body[:512])
    if not head:
        return "empty"
    lead = head.lstrip()
    if head.startswith(b"PK\x03\x04"):
        return "zip"
    if lead[:15].lower().startswith((b"<!doctype", b"<html")):
        return "html"
    if lead[:1] in (b"{", b"["):
        return "json"
    if b"\x00" not in head:
        try:
            head.decode("utf-8")
            return "text"
        except UnicodeDecodeError:
            pass
    return "binary"


def frame(out, fid, status=None, stop=None, ctype=None, clen=None, body=b"", retry_after=None, **extra):
    # 診断の項目は fetch_wsl.py の新しい版と同じ形（既定は空）。script_sha12 は試験用の固定値
    hdr = {"file_id": fid, "http_status": status, "content_type": ctype, "content_length": clen,
           "redirects": 0, "retries": 0, "stop": stop, "body_len": len(body), "ms": 1,
           "hops": extra.get("hops", []), "refused_by": extra.get("refused_by"),
           "n429": extra.get("n429", 0), "retry_after_hdr": retry_after,
           "seen_bytes": extra.get("seen_bytes", len(body)),
           "first_kind": first_kind_of(body) if (status == 200 or body) else None,
           "err_body_suppressed": extra.get("err_body_suppressed"),
           "script_sha12": "0123456789ab"}
    if retry_after is not None:
        hdr["retry_after"] = retry_after
    out.write((json.dumps(hdr, ensure_ascii=False) + "\n").encode("utf-8"))
    out.write(body)
    out.flush()


def main():
    sizes = declared_sizes()
    scenario = load_json(os.environ.get("MOCK_SCENARIO"), {})
    state_path = os.environ.get("MOCK_STATE")
    state = load_json(state_path, {})
    delay = float(os.environ.get("MOCK_DELAY", "0") or 0)
    out = sys.stdout.buffer
    rows = [json.loads(line) for line in sys.stdin if line.strip()]
    trace("start")
    for row in rows:
        fid = row["file_id"]
        spec = scenario.get(fid, {"kind": "ok"})
        kind = spec.get("kind", "ok")
        times = int(spec.get("times", 10 ** 9))
        count = state.get(fid, 0)
        active = count < times
        if active:
            state[fid] = count + 1
        if state_path:
            # 並列の mock が同じ状態ファイルを読むので、一時ファイルに書いてから rename する（途中の内容を読ませない）
            tmp_state = "%s.%d.tmp" % (state_path, os.getpid())
            with open(tmp_state, "w", encoding="utf-8") as f:
                json.dump(state, f)
            os.replace(tmp_state, state_path)
        if delay:
            time.sleep(delay)
        size = sizes.get(fid) or 0
        if kind == "ok" and active or kind == "ok":
            src = spec.get("same_as", fid)
            body = make_body(src, size)
            frame(out, fid, 200, None, "application/octet-stream", str(len(body)), body)
        elif kind == "canary":
            # 確認用ファイル。1件だけの処理（確認）の n 回目が ok_calls を超えたら、bad の振る舞い
            #（fail: 404 を返す / slow: sleep 秒待ってから成功）。複数件の処理（取得）は常に成功する。
            body = make_body(fid, size)
            if len(rows) == 1:
                n = next_canary_call(state_path or "mock")
                if n > int(spec.get("ok_calls", 0)) and spec.get("bad") == "fail":
                    frame(out, fid, 404, "http_error")
                else:
                    if n > int(spec.get("ok_calls", 0)):
                        time.sleep(float(spec.get("sleep", 0)))
                    frame(out, fid, 200, None, "application/octet-stream", str(len(body)), body)
            else:
                frame(out, fid, 200, None, "application/octet-stream", str(len(body)), body)
        elif kind == "dup":
            body = make_body(spec["same_as"], size)
            frame(out, fid, 200, None, "application/octet-stream", str(len(body)), body)
        elif kind == "http429":
            frame(out, fid, 429, "retry_exhausted:429")
        elif kind == "http429_once":
            if take_once():
                trace("429")
                frame(out, fid, 429, "retry_exhausted:429", retry_after=int(spec.get("retry_after", 3)), n429=1)
            else:
                body = make_body(fid, size)
                frame(out, fid, 200, None, "application/octet-stream", str(len(body)), body)
        elif kind == "http503":
            frame(out, fid, 503, "retry_exhausted:503")
        elif kind == "http404":
            frame(out, fid, 404, "http_error")
        elif kind == "html":
            body = html_body()
            frame(out, fid, 200, None, "text/html; charset=utf-8", str(len(body)), body)
        elif kind == "empty":
            # 200 だが本文が 0 バイト（2026-10-16 の空本文の再現）。ctype は spec で指定（既定は text/html）
            frame(out, fid, 200, None, spec.get("ctype", "text/html; charset=utf-8"), "0", b"")
        elif kind == "text_body":
            # 宣言サイズどおりの、本文が文字だけのテキスト（CSV 風）。ctype は spec で指定
            body = text_body(size)
            frame(out, fid, 200, None, spec.get("ctype", "text/plain"), str(len(body)), body)
        elif kind == "size_mismatch":
            # 通信は完結しているが、宣言サイズと実サイズが違う（ヘッダーとは一致）
            body = make_body(fid, max(size - 5, 0))
            frame(out, fid, 200, None, "application/octet-stream", str(len(body)), body)
        elif kind == "truncated_header":
            body = make_body(fid, size // 2)
            frame(out, fid, 200, None, "application/octet-stream", str(size), body)
        elif kind == "eof_mid":
            if active:
                full = make_body(fid, size)
                hdr = {"file_id": fid, "http_status": 200, "content_type": "application/octet-stream",
                       "content_length": str(size), "redirects": 0, "retries": 0, "stop": None,
                       "body_len": size, "ms": 1}
                out.write((json.dumps(hdr) + "\n").encode("utf-8"))
                out.write(full[: size // 2])
                out.flush()
                sys.stdout.flush()
                os._exit(0)
            body = make_body(fid, size)
            frame(out, fid, 200, None, "application/octet-stream", str(len(body)), body)
        elif kind == "network":
            if active:
                frame(out, fid, None, "network_error:TimeoutError")
            else:
                body = make_body(fid, size)
                frame(out, fid, 200, None, "application/octet-stream", str(len(body)), body)
        elif kind == "err_body":
            # 404 で本文が小さい（診断用に本文の先頭を送る）
            frame(out, fid, 404, "http_error", "text/plain; charset=utf-8", None, b"nope-missing")
        elif kind == "refused_path":
            # 転送先のホストは許可、パスが許可外（ws の /other/）。送らずに停止
            frame(out, fid, 302, "non_slack_host",
                  hops=[{"h": "files", "p": "other", "s": 302}, {"h": "ws", "p": "other", "s": "refused"}],
                  refused_by="path")
        elif kind == "refused_host":
            # 転送先のホストが許可外（その他）。送らずに停止
            frame(out, fid, 302, "non_slack_host",
                  hops=[{"h": "files", "p": "other", "s": 302}, {"h": "other", "p": "/files-pri/", "s": "refused"}],
                  refused_by="host")
        elif kind == "token_err":
            # トークンらしい文字列を含む応答。本文は送られない（WSL側で抑止）
            frame(out, fid, 404, "http_error", None, None, b"", err_body_suppressed="token_like")
        elif kind == "err_big":
            # 404 で本文が大きい。送るのは先頭 2048 バイトだけ、受信は 5000 バイト
            frame(out, fid, 404, "http_error", "text/plain", None, b"E" * 2048, seen_bytes=5000)
        elif kind == "non_slack_host":
            # 実際のWSL側と同じく、リダイレクト先のホストを追わず、302と停止理由を返す
            frame(out, fid, 302, "non_slack_host")
        elif kind == "http401":
            frame(out, fid, 401, "http_error")
        elif kind == "exit_rc1":
            sys.stderr.write(json.dumps({"stop": "token_file_permission_refused"}) + "\n")
            sys.stderr.flush()
            sys.exit(1)
        else:
            frame(out, fid, 500, "retry_exhausted:500")
    sys.stderr.write(json.dumps({"items_processed": len(rows)}) + "\n")


if __name__ == "__main__":
    main()
