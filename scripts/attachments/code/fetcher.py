#!/usr/bin/env python3
"""添付の取得担当（NixOS側）。標準ライブラリのみ。

worklist.jsonl を priority 順に読み、ssh で WSL の fetch_wsl.py に JSON行を渡して
フレーム（ヘッダー行 + body_len バイト）を受け取り、blobs/ に sha256 名で保存し、
manifest.jsonl に1件ずつ追記する。終了コードは README を参照。
トークンは扱わない（WSL側が読む）。ログには通し番号とエラー種別だけを書く。
"""
import argparse
import fcntl
import hashlib
import json
import logging
import logging.handlers
import os
import queue as queue_mod
import re
import shutil
import signal
import subprocess
import sys
import threading
import time
import uuid
from collections import Counter, deque
from concurrent.futures import ThreadPoolExecutor
from urllib.parse import urlsplit

import attlib as L

EXIT_OK = 0
EXIT_FAIL = 1
EXIT_LOCKED = 73
EXIT_REPEAT = 70
EXIT_RATE = 71
EXIT_DISK = 75
EXIT_DEADLINE = 124
EXIT_SYSTEM = 72  # 全件に効く不具合（認証、WSLの設定、接続、カナリアの失敗）
FETCH_POLICY = "redirect-allowlist-v1"  # 転送の許可（WSL側）の版。manifest の行に記録する

REPEAT_LIMIT = 8  # 同じ一時的な種別がこの件数続いたら止める（ファイル単位の永続エラーは数えない）
QUARANTINE_LIMIT = 500  # 隔離（quarantined）がこの件数続いたら止める（2026-10-16: 8件では止めない。内容は残す）
TRANSPORT_LIMIT = 3  # WSLへの接続（ssh）が、この回数続けて失敗したら止める
CANARY_EVERY = 100  # この件数ごとに、正常に取れる確認用ファイルを1件取り直す
CANARY_TIMEOUT = 900.0  # 100件ごとの確認が、この秒数の内に終わらなければ確認の失敗（canary_timeout）として止める
RATIO_WINDOW = 500
RATIO_LIMIT = 0.98
RATE_LIMIT_429 = 5
MAX_ATTEMPTS = 5
GIB = 1 << 30
MIB = 1 << 20
MAX_WORKERS = 4  # --workers の上限（WSL への接続の数）
RETRY_AFTER_MAX = 3600.0  # 応答の Retry-After を守る上限（秒）
ATTEMPT_SCHEMA = "attachment-attempt/1"  # logs/attempts.jsonl の1行（試行ごと。2026-10-16 追加）
ERR_BODY_MAX_EACH = 4 * 1024  # エラー応答の本文を保存する上限（1件。WSL側は先頭2KBまで送る）
ERR_BODY_TOTAL_MAX = 256 * MIB  # error_bodies/ の合計の上限
QUAR_FILE_MAX = 2 * GIB  # 隔離の本文を保存する上限（1件。--max-file-bytes の既定と同じ。超えたらサイズと sha256 だけ残す）
QUAR_TOTAL_MAX = 10 * GIB  # quarantine/ の合計の上限
BODY_MIN_FREE_GIB = 20.0  # ディスクの空きがこれ未満なら、診断の本文は保存しない（サイズと sha256 だけ）
TOKEN_LIKE_RE = re.compile(rb"xox[a-z]-|xapp-|bearer\s|authorization:", re.IGNORECASE)
TOKEN_SCAN_OVERLAP = 64  # 分けて検査するときに重ねる幅（パターンの最長より長い）

DEFAULT_TRANSPORT = [
    "ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=20",
    "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=3",
    "slacklogger-wsl",
    r'''f=/home/slackdev/.config/slacklogger/public/public-collector.env; TF=$(sed -n "s/^SLACKLOGGER_SLACK_TOKEN_FILE=//p" "$f" | tr -d "\"'"); '''
    'env -i PATH="$PATH" HOME="$HOME" SLACKLOGGER_SLACK_TOKEN_FILE="$TF" python3 -I /home/slackdev/attachment-fetch-20261016/fetch_wsl.py',
]

REMEDY = {
    EXIT_REPEAT: "一時的なエラーが同じ種別で連続して止まった。WSL側の接続、Slack側の応答を確認する。"
                 "確認後、control/STOPPED_reason.json を削除して再開する。",
    EXIT_RATE: "429（レート制限）が、長めの待機後も続いた。時間をおいてから再開する。",
    EXIT_DISK: "ディスクの空きが閾値未満になった。空きを確保してから再開する。閾値は --disk-min-gib。",
    EXIT_DEADLINE: "全体の時間上限に達した。再起動すれば、完了分を飛ばして続きから再開する。",
    EXIT_SYSTEM: "全件に効く不具合で止まった（認証、WSLのトークン設定、接続、またはカナリアの失敗）。"
                 "原因を確認し、control/STOPPED_reason.json を削除して再開する。",
}
REMEDY_BY_REASON = {
    "quarantine_limit": "隔離（内容の確認が必要な取得）が同じ実行で %d 件続いた。隔離の種別と、WSL側の応答が"
                        "全件おかしくなっていないかを確認する。隔離の内容は残っている（削除していない）。"
                        "確認後、control/STOPPED_reason.json を削除して再開する。" % QUARANTINE_LIMIT,
}


def _own_sha12():
    """このスクリプト自体の SHA-256 の先頭12桁（版の識別用。秘密は含まない）。"""
    try:
        with open(os.path.abspath(__file__), "rb") as fh:
            return hashlib.sha256(fh.read()).hexdigest()[:12]
    except OSError:
        return None


FETCHER_SHA12 = _own_sha12()


def file_has_token_like(path, chunk_size=MIB):
    """ファイルを分けて読み、トークンらしい文字列があるかを調べる（全体をメモリに載せない）。"""
    tail = b""
    with open(path, "rb") as f:
        while True:
            chunk = f.read(chunk_size)
            if not chunk:
                return False
            data = tail + chunk
            if TOKEN_LIKE_RE.search(data):
                return True
            tail = data[-TOKEN_SCAN_OVERLAP:]


def free_gib(path):
    return shutil.disk_usage(path).free / GIB


def dir_bytes(path):
    total = 0
    for d, _, files in os.walk(path):
        for x in files:
            try:
                total += os.path.getsize(os.path.join(d, x))
            except OSError:
                pass
    return total


def worker_index():
    """取得の並列の番号（ThreadPoolExecutor のスレッド名 fetch_N の N）。"""
    tail = threading.current_thread().name.rsplit("_", 1)[-1]
    return int(tail) if tail.isdigit() else None


def url_classes(url):
    """診断用のホスト区分とパス区分（fetch_wsl.py と同じ区分。URL の値は返さない）。"""
    try:
        parts = urlsplit(url)
        host = parts.hostname or ""
        path = parts.path or "/"
    except ValueError:
        return "other", "other"
    if host == "files.slack.com":
        h = "files"
    elif re.match(r"^[a-z0-9-]+\.slack\.com$", host) and \
            host.split(".")[0] not in ("files", "app", "api", "www", "status", "slack"):
        h = "ws"
    else:
        h = "other"
    p = "/" if path == "/" else "other"
    for pre in ("/files-pri/", "/files-tmb/"):
        if path.startswith(pre):
            p = pre
    return h, p


class Stop(Exception):
    def __init__(self, code, reason, kind=None):
        super().__init__(reason)
        self.code = code
        self.reason = reason
        self.kind = kind


class Fetcher:
    def __init__(self, a):
        self.a = a
        self.lay = L.Layout(a.root)
        self.run_id = uuid.uuid4().hex[:12]
        self.t0 = time.time()
        self.sigterm = False
        self.locked = False
        self.state = "starting"
        self.reason = ""
        self.log = logging.getLogger("fetcher")
        self.seq_next = 1
        self.wl_sha = None
        self.total = 0
        self.done_before = 0
        self.queue = deque()
        self.attempts = {}
        self.run_n = 0
        self.res = Counter()
        self.kinds = Counter()
        self.recent_results = deque(maxlen=200)
        self.recent_kinds = deque(maxlen=200)
        self.ok_count = 0
        self.ok_bytes = 0
        self.ok_times = deque()
        self.err_kind = None
        self.err_streak = 0
        self.quar_streak = 0  # 隔離が連続している件数（ok・失敗・永続エラーで 0 に戻る。skipped は数えない）
        self.r429 = 0
        self.cooldown_used = False
        self.transport_kind = None
        self.transport_streak = 0
        self.transient_streak = 0
        self.cur_month = None
        self.last_status = 0.0
        self.perm_window = deque(maxlen=RATIO_WINDOW)  # 直近の結果が永続エラーなら1
        self.canary_item = None  # 確認用ファイル（control/canary.json の canary_file_id から引く）
        self.canary_last = None  # 直近の確認の結果（種別と時刻のみ）
        self.canary_ok = 0
        self.canary_fail = 0
        self.next_canary_at = CANARY_EVERY
        self.canary_pool = None  # 100件ごとの確認を行う、スレッド1本の枠
        self.canary_inflight = False  # 確認が実行中か（主スレッドだけが変える）
        self.canary_started_at = None
        self.canary_when = None
        self.canary_proc = None  # 実行中の確認の子プロセス（中止のときに止める）
        self.max_items = a.max_items
        self.sent = 0  # WSLへ送った件数（再試行を含む。上限の判定に使う）
        self.all_items = []
        self.workers = a.workers
        self.inflight = {}  # 投入済みで、まだ結果を記録していない件（file_id -> worklist の行）
        self.open_batches = 0  # ワーカーが処理中のバッチ数
        self.bid_seq = 0
        self.events = queue_mod.Queue()  # ワーカー -> 主スレッド（記録は主スレッドだけ）
        self.hold = threading.Event()  # 新規の受け取りを止める（一時停止・429・一時的エラーの待ち）
        self.abort = threading.Event()  # 停止（ワーカーは次の件の前に抜ける）
        self.gate_until = 0.0  # この時刻までは新規投入しない（time.time）
        self.next_submit_at = 0.0  # バッチ間の待ち（--interval）
        self.pool = None
        self.aseq_next = 1  # logs/attempts.jsonl の通し番号（起動時に末尾から続きを読む）
        self.quar_bytes = 0  # quarantine/ の合計（起動時に数え、保存のたびに足す）
        self.err_bytes = 0  # error_bodies/ の合計

    # ---------- 起動・終了 ----------

    def acquire_lock(self):
        fd = os.open(self.lay.lock, os.O_RDWR | os.O_CREAT, 0o600)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            os.close(fd)
            raise Stop(EXIT_LOCKED, "already_running")
        self._lockfd = fd
        self.locked = True

    def open_log(self):
        h = logging.handlers.TimedRotatingFileHandler(
            os.path.join(self.lay.logs, "fetcher.log"), when="midnight", backupCount=30, encoding="utf-8")
        fmt = logging.Formatter("%(asctime)s %(levelname)s %(message)s")
        h.setFormatter(fmt)
        sh = logging.StreamHandler(sys.stderr)
        sh.setFormatter(fmt)
        self.log.setLevel(logging.INFO)
        self.log.addHandler(h)
        self.log.addHandler(sh)

    def clean_tmp(self):
        for name in os.listdir(self.lay.tmp):
            p = os.path.join(self.lay.tmp, name)
            if os.path.isfile(p):
                os.unlink(p)

    def tmp_path(self):
        return os.path.join(self.lay.tmp, "%s-%s.part" % (self.run_id, uuid.uuid4().hex[:12]))

    # ---------- 制御（停止・一時停止・空き容量・時間上限） ----------

    def check_light(self):
        if self.sigterm:
            raise Stop(EXIT_OK, "sigterm")
        if os.path.exists(self.lay.stop):
            raise Stop(EXIT_OK, "stop_file")

    def check_control(self):
        self.check_light()
        if time.time() - self.t0 > self.a.max_hours * 3600:
            raise Stop(EXIT_DEADLINE, "deadline")
        free = shutil.disk_usage(self.lay.root).free
        if free < self.a.disk_min_gib * GIB:
            raise Stop(EXIT_DISK, "disk_low")

    def hold_until(self, sec):
        """全ワーカーの新規の受け取りを sec 秒止める（429・一時的エラー・接続の待ち）。"""
        if sec and sec > 0:
            self.gate_until = max(self.gate_until, time.time() + sec)

    def backoff_seconds(self):
        if self.transient_streak <= 0:
            return 0.0
        return min(self.a.backoff_max, self.a.backoff_base * (2 ** min(self.transient_streak, 8)))

    def retry_wait(self, hdr):
        """429・一時的エラーの待ち。WSL が Retry-After を返せばそれを守る（無ければ指数バックオフ）。"""
        ra = hdr.get("retry_after")
        if isinstance(ra, (int, float)) and not isinstance(ra, bool) and ra > 0:
            return min(float(ra), RETRY_AFTER_MAX)
        return self.backoff_seconds()

    # ---------- 状態の記録 ----------

    def status(self, force=False):
        now = time.time()
        if not force and now - self.last_status < self.a.status_interval:
            return
        self.last_status = now
        elapsed_min = max(now - self.t0, 1.0) / 60.0
        while self.ok_times and now - self.ok_times[0] > 3600:
            self.ok_times.popleft()
        per_min = self.ok_count / elapsed_min
        remaining = len(self.queue) + len(self.inflight)
        try:
            free = shutil.disk_usage(self.lay.root).free
        except OSError:
            free = None
        doc = {
            "schema": "attachment-status/1",
            "pid": os.getpid(),
            "run_id": self.run_id,
            "state": self.state,
            "reason": self.reason,
            "started_at": time.strftime("%Y-%m-%dT%H:%M:%S%z", time.localtime(self.t0)),
            "started_epoch": self.t0,
            "updated_at": time.strftime("%Y-%m-%dT%H:%M:%S%z", time.localtime(now)),
            "updated_epoch": now,
            "current_month": self.cur_month,
            "worklist_total": self.total,
            "done_before_run": self.done_before,
            "processed_this_run": self.run_n,
            "remaining": remaining,
            "results_this_run": dict(self.res),
            "error_kinds_this_run": dict(self.kinds.most_common(20)),
            "quarantine_streak": self.quar_streak,
            "quarantine_limit": QUARANTINE_LIMIT,
            "recent_results": list(self.recent_results),
            "recent_kinds": list(self.recent_kinds),
            "throughput": {
                "items_per_min": round(per_min, 2),
                "mb_per_min": round(self.ok_bytes / MIB / elapsed_min, 2),
                "items_per_min_last_hour": round(len(self.ok_times) / 60.0, 2),
                "eta_hours": round(remaining / per_min / 60.0, 2) if per_min > 0 else None,
            },
            "disk_free_gib": round(free / GIB, 2) if free is not None else None,
            "disk_min_gib": self.a.disk_min_gib,
            "last_exit_code": getattr(self, "exit_code", None),
            "canary": {
                "enabled": self.canary_item is not None,
                "ok": self.canary_ok,
                "fail": self.canary_fail,
                "inflight": self.canary_inflight,
                "last": self.canary_last,
            },
            "permanent_ratio_recent": round(sum(self.perm_window) / len(self.perm_window), 4)
            if self.perm_window else None,
        }
        L.write_json_atomic(self.lay.status, doc)

    def write_stopped(self, code, kind):
        doc = {
            "exit_code": code,
            "reason": self.reason,
            "error_kind": kind,
            "run_id": self.run_id,
            "at": L.now_iso(),
            "remedy": REMEDY_BY_REASON.get(self.reason, REMEDY.get(code, "")),
        }
        L.write_json_atomic(self.lay.stopped, doc)

    # ---------- 一件ごとの記録 ----------

    def next_seq(self):
        s = self.seq_next
        self.seq_next += 1
        return s

    def after_final(self, result, kind):
        self.run_n += 1
        self.res[result] += 1
        self.recent_results.append(result)
        if result == "ok":
            self.perm_window.append(0)
            self.recent_kinds.append("ok")
            self.err_kind, self.err_streak = None, 0
            self.quar_streak = 0
            self.r429 = 0
            self.cooldown_used = False
            self.transient_streak = 0
            return
        if result == "skipped":
            self.perm_window.append(1)
            self.recent_kinds.append("skipped")
            return
        key = kind or "unknown"
        self.kinds[key] += 1
        self.recent_kinds.append(key)
        if L.is_systemic(key):
            # 認証・WSLの設定など。1件でも出たら全件に効くので、直ちに止める
            raise Stop(EXIT_SYSTEM, "systemic_error", kind=key)
        if result == "quarantined":
            # 隔離は取得済みに数えない（ok にしない）。内容は残す。一時的エラーの連続とは別に数え、
            # 同じ実行で QUARANTINE_LIMIT 件続いたときだけ止める（全件が隔離になる不具合の上限）。
            self.perm_window.append(0)
            self.err_kind, self.err_streak = None, 0
            self.quar_streak += 1
            if self.quar_streak >= QUARANTINE_LIMIT:
                raise Stop(EXIT_REPEAT, "quarantine_limit", kind=key)
            return
        self.quar_streak = 0
        if L.is_permanent(key):
            # そのファイルだけの永続エラー。連続しても止めない（古い年に多数あり得る）
            self.perm_window.append(1)
            self.err_kind, self.err_streak = None, 0
            return
        self.perm_window.append(0)
        if self.err_kind == key:
            self.err_streak += 1
        else:
            self.err_kind, self.err_streak = key, 1
        if self.err_streak >= REPEAT_LIMIT:
            raise Stop(EXIT_REPEAT, "repeated_error", kind=key)

    def write_row(self, it, result, kind=None, attempts=0, status=None, ctype=None, clen=None,
                  sha=None, size=None, magic=None, bytes_match=None, blob=None):
        refs = it.get("refs") or []
        prim = refs[0] if refs else {}
        row = {
            "schema": L.SCHEMA,
            "seq": self.next_seq(),
            "run_id": self.run_id,
            "worklist_row_id": it["_wrid"],
            "worklist_sha256": self.wl_sha,
            "file_id": it["file_id"],
            "result": result,
            "error_kind": kind,
            "attempts": attempts,
            "sha256": sha,
            "size_bytes": size,
            "magic": magic,
            "mime": L.MIME.get(magic) if magic else None,
            "blob_path": blob,
            "original_name": it.get("declared_name"),
            "declared_size": it.get("declared_size"),
            "declared_mime": it.get("declared_mime"),
            "bytes_match_declared": bytes_match,
            "source": it.get("source"),
            "visibility": it.get("visibility"),
            "month": it.get("month"),
            "priority": it.get("priority"),
            "channel_id": prim.get("channel_id"),
            "channel_name": prim.get("channel_name"),
            "message_ts": prim.get("message_ts"),
            "thread_ts": prim.get("thread_ts"),
            "user": prim.get("user"),
            "permalink": prim.get("permalink"),
            "refs": refs,
            "url_host": L.url_host(it.get("url")),
            "downloaded_at": L.now_iso(),
            "http_status": status,
            "content_type": ctype,
            "content_length": clen,
            "fetch_policy": FETCH_POLICY,
        }
        L.append_row(self.lay.manifest, row)
        self.after_final(result, kind)
        self.log.info("item=%d result=%s kind=%s attempts=%d", self.run_n, result, kind or "-", attempts)

    def log_failure(self, it, kind, attempt, status, final):
        rec = {"ts": L.now_iso(), "run_id": self.run_id, "file_id": it["file_id"],
               "worklist_row_id": it["_wrid"], "error_kind": kind, "http_status": status,
               "attempt": attempt, "final": final}
        L.append_row(self.lay.failures, rec)

    def fail(self, it, kind, attempt, status, ctype, clen, transient):
        self.log_failure(it, kind, attempt, status, final=not (transient and attempt < MAX_ATTEMPTS))
        if transient and attempt < MAX_ATTEMPTS:
            self.transient_streak += 1
            self.queue.append(it)
            self.log.info("retry_later kind=%s attempt=%d", kind, attempt)
            return
        self.write_row(it, "failed", kind=kind, attempts=attempt, status=status, ctype=ctype, clen=clen)

    def prefail(self, it):
        """取得前に判定できるもの（URLなし、想定外のホスト、宣言サイズの上限超え）。"""
        url = it.get("url")
        if not url:
            self.note_attempt(it, "skipped", 0, "no_url")
            self.write_row(it, "skipped", kind="no_url")
            return True
        if L.url_host(url) != L.ALLOWED_HOST:
            h, pth = url_classes(url)
            hdr = {"stop": "non_slack_host", "refused_by": "host",
                   "hops": [{"h": h, "p": pth, "s": "refused_local"}]}
            self.note_attempt(it, "failed", 0, "non_slack_host", hdr)
            self.write_row(it, "failed", kind="non_slack_host")
            return True
        ds = it.get("declared_size")
        if ds is not None and int(ds) > self.a.max_file_bytes:
            self.note_attempt(it, "failed", 0, "too_large_declared", {"stop": "too_large_declared"})
            self.write_row(it, "failed", kind="too_large_declared")
            return True
        return False

    # ---------- 試行ごとの記録（診断用。manifest とは別の追記ファイル） ----------

    def next_aseq(self):
        s = self.aseq_next
        self.aseq_next += 1
        return s

    def note_attempt(self, it, outcome, attempt, kind, hdr=None, got=None, sha=None, body=None, worker=None):
        """試行を1行、logs/attempts.jsonl に追記する（主スレッドだけが呼ぶ）。
        本文そのもの・URL の値・クエリ・ヘッダーの値・トークンは含まない（区分と数だけ）。"""
        hdr = hdr or {}
        ct = (hdr.get("content_type") or "").split(";")[0].strip().lower()[:80] or None
        cl = hdr.get("content_length")
        ds = it.get("declared_size")
        row = {
            "schema": ATTEMPT_SCHEMA,
            "aseq": self.next_aseq(),
            "ts": L.now_iso(),
            "run_id": self.run_id,
            "worker": worker,
            "file_id": it["file_id"],
            "attempt": attempt,
            "outcome": outcome,
            "error_kind": kind,
            "http_status": hdr.get("http_status"),
            "stop": hdr.get("stop"),
            "hops": hdr.get("hops") or [],
            "refused_by": hdr.get("refused_by"),
            "redirects": hdr.get("redirects"),
            "retries": hdr.get("retries"),
            "conn_fail": hdr.get("conn_fail"),
            "connect_ms": hdr.get("connect_ms"),
            "reused": hdr.get("reused"),
            "ms": hdr.get("ms"),
            "n429": hdr.get("n429"),
            "retry_after_s": hdr.get("retry_after_hdr"),
            "ct": ct,
            "cl_declared": int(cl) if isinstance(cl, str) and cl.isdigit() else None,
            "declared_size": ds,
            "bytes_received": got,
            "sha256": sha if got else None,
            "size_diff": (got - int(ds)) if (got is not None and ds is not None) else None,
            "first_kind": hdr.get("first_kind"),
            "seen_bytes": hdr.get("seen_bytes"),
            "err_body_suppressed": hdr.get("err_body_suppressed"),
            "body": body,
            "script_sha12": hdr.get("script_sha12"),
            "fetcher_sha12": FETCHER_SHA12,
            "fetch_policy": FETCH_POLICY,
        }
        L.append_row(self.lay.attempts, row)

    def keep_body(self, tmp, sha, got, group):
        """診断用の本文を保存する: 隔離は quarantine/、エラー応答は error_bodies/（どちらも sha256 名・0600・blobs とは別）。
        保存しない場合は理由だけ返す。一時ファイルは必ず消す。返り値: {"store": 名前 か None, "reason": 理由}。"""
        if group == "quarantine":
            folder, each_cap, total_cap, total, name = (
                self.lay.quarantine, QUAR_FILE_MAX, QUAR_TOTAL_MAX, self.quar_bytes, "quarantine")
        else:
            folder, each_cap, total_cap, total, name = (
                self.lay.error_bodies, ERR_BODY_MAX_EACH, ERR_BODY_TOTAL_MAX, self.err_bytes, "error_bodies")
        try:
            if got == 0:
                return {"store": None, "reason": "not_received"}
            if got > each_cap:
                return {"store": None, "reason": "over_cap"}
            if free_gib(self.lay.root) < BODY_MIN_FREE_GIB:
                return {"store": None, "reason": "low_disk"}
            if file_has_token_like(tmp):
                return {"store": None, "reason": "token_like"}  # トークンらしい文字列を含む本文は残さない
            dst = os.path.join(folder, sha)
            if os.path.exists(dst):
                return {"store": name, "reason": "duplicate"}
            size = os.path.getsize(tmp)
            if total + size > total_cap:
                return {"store": None, "reason": "total_cap"}
            os.chmod(tmp, 0o600)
            os.replace(tmp, dst)  # tmp/ と同じファイルシステムなので、写さずに移す
            if group == "quarantine":
                self.quar_bytes += size
            else:
                self.err_bytes += size
            return {"store": name, "reason": "stored"}
        finally:
            self.discard_tmp(tmp)

    def keep_failed_body(self, tmp, sha, got, status, trunc):
        """失敗（種別あり）の本文の扱い。200 で届いた本文は隔離、200 以外の応答の本文はエラー応答として残す。"""
        if trunc:
            self.discard_tmp(tmp)
            return {"store": None, "reason": "truncated"}
        if status == 200:
            return self.keep_body(tmp, sha, got, "quarantine")
        return self.keep_body(tmp, sha, got, "error_bodies")

    @staticmethod
    def discard_tmp(tmp):
        try:
            os.unlink(tmp)
        except OSError:
            pass

    def count_429(self, is429):
        """429 の連続を数える。連続が上限に達したら、一度だけ冷却し、それでも続けば止める。"""
        if not is429:
            self.r429 = 0
            return
        self.r429 += 1
        if self.r429 >= RATE_LIMIT_429:
            if self.cooldown_used:
                raise Stop(EXIT_RATE, "rate_limited")
            self.log.info("rate_limit cooldown=%ds", self.a.cooldown_429)
            self.cooldown_used = True
            self.r429 = 0
            self.hold_until(self.a.cooldown_429)

    # ---------- WSL への送受信 ----------

    def read_body(self, f, n, tmp):
        h = hashlib.sha256()
        got = 0
        trunc = False
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
        with os.fdopen(fd, "wb") as out:
            remaining = n
            while remaining > 0:
                chunk = f.read(min(MIB, remaining))
                if not chunk:
                    trunc = True
                    break
                out.write(chunk)
                h.update(chunk)
                got += len(chunk)
                remaining -= len(chunk)
            out.flush()
            os.fsync(out.fileno())
        return got, h.hexdigest(), trunc

    @staticmethod
    def kind_from_stop(stop, status):
        """WSL側の停止理由（stop）を、manifest の error_kind に写す。
        未知の停止理由は全件に効く不具合（wsl_ 接頭辞。is_systemic）として扱う。"""
        stop = str(stop)
        if stop == "http_error" or stop.startswith("retry_exhausted"):
            return "http_%d" % status if status is not None else stop[:60]
        if stop.startswith("network_error"):
            return stop[:80]
        if stop in ("non_slack_host", "redirect_limit", "too_large"):
            return stop
        return "wsl_" + stop[:60]

    def finalize(self, it, hdr, tmp, got, sha, trunc, worker=None):
        fid = it["file_id"]
        status = hdr.get("http_status")
        stop = hdr.get("stop")
        ctype = hdr.get("content_type")
        clen = hdr.get("content_length")
        attempt = self.attempts.get(fid, 0) + 1
        self.attempts[fid] = attempt
        is429 = status == 429 or (stop or "") == "retry_exhausted:429"

        kind = None
        if trunc:
            kind = "truncated_stream"
        elif stop:
            # WSL 側が返した停止理由を、そのまま種別にする（http_302 に潰さない）
            kind = self.kind_from_stop(stop, status)
        elif status is not None and status != 200:
            kind = "http_%d" % status
        elif clen is not None and str(clen).isdigit() and int(clen) != got:
            kind = "size_mismatch_header"

        if kind is not None:
            transient = L.is_transient(kind)
            will_retry = transient and attempt < MAX_ATTEMPTS
            body = self.keep_failed_body(tmp, sha, got, status, trunc)
            self.note_attempt(it, "retry" if will_retry else "failed", attempt, kind, hdr,
                              got=got, sha=sha, body=body, worker=worker)
            self.count_429(is429)
            self.fail(it, kind, attempt, status, ctype, clen, transient)
            if transient or is429:
                # 一時的な失敗は、全ワーカーの新規の受け取りを待たせる（Retry-After があればそれを優先）
                self.hold_until(self.retry_wait(hdr))
            return

        self.count_429(False)
        size = got
        ds = it.get("declared_size")
        bytes_match = None if ds is None else (int(ds) == got)
        if got > self.a.max_file_bytes:
            self.discard_tmp(tmp)
            self.log_failure(it, "too_large", attempt, status, final=True)
            self.note_attempt(it, "failed", attempt, "too_large", hdr, got=got, sha=sha, worker=worker)
            self.write_row(it, "failed", kind="too_large", attempts=attempt, status=status,
                           ctype=ctype, clen=clen, size=size, bytes_match=bytes_match)
            return
        magic = L.detect_magic(tmp)
        declared_mime = (it.get("declared_mime") or "").lower()
        if magic == "html" and "html" not in declared_mime:
            body = self.keep_body(tmp, sha, got, "quarantine")
            self.note_attempt(it, "quarantined", attempt, "html_page", hdr, got=got, sha=sha,
                              body=body, worker=worker)
            self.write_row(it, "quarantined", kind="html_page", attempts=attempt, status=status,
                           ctype=ctype, clen=clen, size=size, magic=magic, bytes_match=bytes_match)
            return
        if ds is not None and int(ds) != got:
            body = self.keep_body(tmp, sha, got, "quarantine")
            self.note_attempt(it, "quarantined", attempt, "size_mismatch", hdr, got=got, sha=sha,
                              body=body, worker=worker)
            self.write_row(it, "quarantined", kind="size_mismatch", attempts=attempt, status=status,
                           ctype=ctype, clen=clen, size=size, bytes_match=False)
            return
        problem = body_problem(got, sha, ctype, declared_mime)
        if problem is not None:
            # 空本文・text/html の応答は ok にしない（2026-10-16: 空本文が ok で保存された件の対策）
            result, pkind = problem
            if result == "quarantined":
                body = self.keep_body(tmp, sha, got, "quarantine")
            else:
                self.discard_tmp(tmp)
                body = None
            if result == "failed":
                self.log_failure(it, pkind, attempt, status, final=True)
            self.note_attempt(it, result, attempt, pkind, hdr, got=got, sha=sha, body=body, worker=worker)
            self.write_row(it, result, kind=pkind, attempts=attempt, status=status,
                           ctype=ctype, clen=clen, size=size, magic=magic, bytes_match=bytes_match)
            return
        rel = L.blob_rel(sha)
        dst = os.path.join(self.lay.root, rel)
        os.makedirs(os.path.dirname(dst), mode=0o700, exist_ok=True)
        os.chmod(os.path.dirname(dst), 0o700)
        os.replace(tmp, dst)
        os.chmod(dst, 0o600)
        self.ok_count += 1
        self.ok_bytes += size
        self.ok_times.append(time.time())
        self.note_attempt(it, "ok", attempt, None, hdr, got=got, sha=sha, body=None, worker=worker)
        self.write_row(it, "ok", attempts=attempt, status=status, ctype=ctype, clen=clen,
                       sha=sha, size=size, magic=magic, bytes_match=bytes_match, blob=rel)

    def run_batch(self, bid, batch):
        """ワーカー側。WSL との通信と、本体の一時ファイルへの書き出しだけを行う。記録はしない。"""
        payload = b"".join(
            (json.dumps({"file_id": it["file_id"], "url": it["url"]}, ensure_ascii=False) + "\n").encode("utf-8")
            for it in batch)
        proc = subprocess.Popen(self.a.transport, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, close_fds=True)
        i = 0
        interrupted = False
        broken = None
        err = b""
        rc = None
        try:
            try:
                proc.stdin.write(payload)
            except BrokenPipeError:
                pass
            finally:
                try:
                    proc.stdin.close()
                except BrokenPipeError:
                    pass
            while i < len(batch):
                if self.abort.is_set() or self.hold.is_set():
                    interrupted = True
                    break
                it = batch[i]
                line = proc.stdout.readline(1 << 20)
                if not line:
                    break
                try:
                    hdr = json.loads(line)
                except ValueError:
                    raise Stop(EXIT_FAIL, "protocol_error")
                if hdr.get("file_id") != it["file_id"]:
                    raise Stop(EXIT_FAIL, "protocol_mismatch")
                n = int(hdr.get("body_len") or 0)
                tmp = self.tmp_path()
                got, sha, trunc = self.read_body(proc.stdout, n, tmp)
                self.events.put(("frame", bid, it, hdr, tmp, got, sha, trunc, worker_index()))
                i += 1
                if trunc:
                    broken = "truncated_stream"
                    break
        finally:
            if proc.poll() is None:
                proc.kill()
            rc = proc.wait()
            try:
                err = proc.stderr.read(1 << 16) or b""
            except (OSError, ValueError):
                err = b""
            for s in (proc.stdout, proc.stderr):
                try:
                    s.close()
                except OSError:
                    pass
        if broken is None and not interrupted and i < len(batch):
            broken = self.transport_kind_from(err, rc)
        return batch[i:], interrupted, broken

    def worker_batch(self, bid, batch):
        try:
            remaining, interrupted, broken = self.run_batch(bid, batch)
        except BaseException as e:  # Stop を含め、止め方は主スレッドが決める
            self.events.put(("error", bid, e))
            return
        self.events.put(("done", bid, remaining, interrupted, broken))

    @staticmethod
    def transport_kind_from(err, rc):
        for line in reversed(err.decode("utf-8", "replace").splitlines()):
            try:
                obj = json.loads(line)
            except ValueError:
                continue
            if isinstance(obj, dict) and "stop" in obj:
                return "wsl_" + str(obj["stop"])[:60]
        if rc not in (0, None):
            return "transport_rc%d" % rc
        return "transport_eof"

    def note_transport(self, kind):
        if kind == self.transport_kind:
            self.transport_streak += 1
        else:
            self.transport_kind, self.transport_streak = kind, 1
        self.transient_streak += 1
        self.log.info("transport_error kind=%s streak=%d", kind, self.transport_streak)
        if L.is_systemic(kind):
            # WSL側の設定（トークンの環境・権限）や例外。全件に効くので直ちに止める
            raise Stop(EXIT_SYSTEM, "systemic_transport", kind=kind)
        if self.transport_streak >= TRANSPORT_LIMIT:
            # WSLへの接続（ssh）が続けて失敗した。接続不可として止める
            raise Stop(EXIT_SYSTEM, "wsl_unreachable", kind=kind)

    # ---------- 本体 ----------

    def setup(self):
        L.ensure_dirs(self.lay)
        os.umask(0o077)
        self.open_log()
        self.acquire_lock()
        removed = L.repair_manifest_tail(self.lay.manifest)
        if removed:
            self.log.info("manifest_tail_repaired bytes=%d", removed)
        self.clean_tmp()
        removed_a = L.repair_manifest_tail(self.lay.attempts)
        if removed_a:
            self.log.info("attempts_tail_repaired bytes=%d", removed_a)
        self.aseq_next = L.last_field(self.lay.attempts, "aseq") + 1
        self.quar_bytes = dir_bytes(self.lay.quarantine)
        self.err_bytes = dir_bytes(self.lay.error_bodies)
        try:
            rows = L.load_rows(self.lay.manifest)
        except L.ManifestError as e:
            raise Stop(EXIT_FAIL, "manifest_corrupt:" + str(e))
        if rows:
            self.seq_next = max(int(r.get("seq", 0)) for r in rows) + 1
        latest = L.latest_map(rows)
        try:
            items, self.wl_sha = L.load_worklist(self.a.worklist or self.lay.worklist)
        except (OSError, ValueError) as e:
            raise Stop(EXIT_FAIL, "worklist_error:" + type(e).__name__)
        self.all_items = items
        self.load_canary()
        self.total = len(items)
        refetch = self.load_refetch_ids()
        n_refetch = 0
        for it in items:
            prev = latest.get(it["file_id"])
            forced = it["file_id"] in refetch
            if prev is not None and is_done(prev) and not forced and not url_appeared(prev, it):
                self.done_before += 1
                continue
            if forced:
                n_refetch += 1
            self.queue.append(it)
        if refetch:
            self.log.info("refetch requested=%d queued=%d", len(refetch), n_refetch)
        self.log.info("start run=%s total=%d done_before=%d queue=%d",
                      self.run_id, self.total, self.done_before, len(self.queue))

    def load_refetch_ids(self):
        """--refetch-file-ids の一覧（1行に1つの file_id。空行と # で始まる行は無視）を読む。
        一覧の件は、最新の結果が何であっても未完了として取り直す（manifest には新しい行を足す）。
        一覧にない件は従来どおり。worklist にない file_id が1つでもあれば、取得を始めない。"""
        path = self.a.refetch_file_ids
        if not path:
            return set()
        try:
            with open(path, encoding="utf-8") as f:
                ids = set()
                for line in f:
                    s = line.strip()
                    if s and not s.startswith("#"):
                        ids.add(s)
        except (OSError, UnicodeDecodeError):
            raise Stop(EXIT_FAIL, "refetch_file_error")
        if not ids:
            raise Stop(EXIT_FAIL, "refetch_empty")
        known = {it["file_id"] for it in self.all_items}
        if ids - known:
            raise Stop(EXIT_FAIL, "refetch_not_in_worklist")
        return ids

    # ---------- 確認用ファイル（カナリア） ----------

    def load_canary(self):
        """control/canary.json の canary_file_id を、worklist から引く（IDはコードやログに書かない）。"""
        if self.a.no_canary:
            return  # 試験専用。本番では必ず確認用ファイルを使う
        path = os.path.join(self.lay.control, "canary.json")
        try:
            st = os.lstat(path)
            if (st.st_mode & 0o077) != 0:
                raise Stop(EXIT_FAIL, "canary_config_permission")
            with open(path, encoding="utf-8") as f:
                fid = json.load(f)["canary_file_id"]
        except Stop:
            raise
        except (OSError, ValueError, KeyError, TypeError):
            raise Stop(EXIT_FAIL, "canary_config_missing")
        match = [it for it in self.all_items if it["file_id"] == fid]
        if not match or not match[0].get("url"):
            raise Stop(EXIT_FAIL, "canary_not_in_worklist")
        self.canary_item = match[0]
        self.log.info("canary configured")

    def probe_canary(self):
        """正常に取れる確認用ファイルを1件取り直し、結果の種別を返す（None は合格）。manifest にも状態にも書かない。
        開始時は主スレッド、100件ごとは確認用のスレッドから呼ばれる。記録と停止は record_canary が主スレッドで行う。"""
        it = self.canary_item
        payload = (json.dumps({"file_id": it["file_id"], "url": it["url"]}, ensure_ascii=False) + "\n").encode("utf-8")
        proc = subprocess.Popen(self.a.transport, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.PIPE, close_fds=True)
        self.canary_proc = proc
        kind = None
        hdr = {}
        body = b""
        err = b""
        try:
            try:
                proc.stdin.write(payload)
            except BrokenPipeError:
                pass
            finally:
                try:
                    proc.stdin.close()
                except BrokenPipeError:
                    pass
            line = proc.stdout.readline(1 << 20)
            if not line:
                kind = "canary_no_response"
            else:
                try:
                    hdr = json.loads(line)
                except ValueError:
                    kind = "canary_protocol"
            if kind is None:
                if hdr.get("file_id") != it["file_id"]:
                    kind = "canary_protocol"
                else:
                    n = int(hdr.get("body_len") or 0)
                    body = proc.stdout.read(n) if n > 0 else b""
                    if hdr.get("stop") or hdr.get("http_status") != 200:
                        kind = "canary_" + str(hdr.get("stop") or "http_%s" % hdr.get("http_status"))[:60]
                    elif len(body) != n:
                        kind = "canary_truncated"
                    elif it.get("declared_size") is not None and int(it["declared_size"]) != len(body):
                        kind = "canary_size"
                    elif body[:256].lstrip()[:15].lower().startswith((b"<!doctype", b"<html")):
                        kind = "canary_html"
        finally:
            if proc.poll() is None:
                proc.kill()
            rc = proc.wait()
            try:
                err = proc.stderr.read(1 << 16) or b""
            except (OSError, ValueError):
                err = b""
            for s in (proc.stdout, proc.stderr):
                try:
                    s.close()
                except OSError:
                    pass
        if kind is not None and not hdr:
            kind = "canary_" + self.transport_kind_from(err, rc)
        return kind

    def record_canary(self, when, kind):
        """確認の結果を記録する（主スレッドだけが呼ぶ）。失敗は全件に効く不具合として止める。"""
        self.canary_inflight = False
        self.canary_started_at = None
        self.canary_last = {"at": L.now_iso(), "when": when, "ok": kind is None, "kind": kind}
        if kind is None:
            self.canary_ok += 1
            self.log.info("canary ok when=%s", when)
            return
        self.canary_fail += 1
        self.log.info("canary failed when=%s kind=%s", when, kind)
        raise Stop(EXIT_SYSTEM, "canary_failed", kind=kind)

    def run_canary_sync(self, when):
        """開始時の確認。同期で行い、通らなければ取得を始めない。"""
        self.record_canary(when, self.probe_canary())

    def start_canary(self, when):
        """100件ごとの確認を、確認用のスレッドで始める。取得の投入は待たせない。結果は events で主スレッドへ渡す。"""
        self.canary_inflight = True
        self.canary_started_at = time.time()
        self.canary_when = when
        self.log.info("canary started when=%s", when)
        self.canary_pool.submit(self.canary_job, when)

    def canary_job(self, when):
        """確認用のスレッド側。確認の実行と、結果を events に渡すことだけを行う。"""
        try:
            kind = self.probe_canary()
        except BaseException as e:  # 想定外。主スレッドが上へ送る（worker_batch と同じ）
            self.events.put(("error", None, e))
            return
        self.events.put(("canary", when, kind))

    def check_canary_due(self):
        if self.canary_item is None or self.canary_inflight:
            return  # 実行中の確認が終わってから次を始める（確認は同時に1本だけ）
        if self.run_n >= self.next_canary_at:
            self.next_canary_at += CANARY_EVERY
            self.start_canary("every_%d" % CANARY_EVERY)

    def check_canary_timeout(self):
        if self.canary_inflight and time.time() - self.canary_started_at > self.a.canary_timeout:
            self.record_canary(self.canary_when, "canary_timeout")

    def kill_canary(self):
        """中止するとき、実行中の確認の子プロセスを止める（確認用のスレッドが速やかに終わるように）。"""
        proc = self.canary_proc
        if proc is not None:
            try:
                proc.kill()
            except OSError:
                pass

    def wait_canary(self):
        """正常な終了の前に、実行中の確認の結果を待って記録する（失敗なら止める）。"""
        while self.canary_inflight:
            self.check_light()
            self.check_canary_timeout()
            self.pump(0.2)

    def run(self):
        self.setup()
        self.check_light()
        self.state, self.reason = "running", ""
        self.status(force=True)
        if self.canary_item is not None:
            self.run_canary_sync("start")  # 開始時の確認は同期（通らなければ起動しない）
            self.canary_pool = ThreadPoolExecutor(max_workers=1, thread_name_prefix="canary")
        self.pool = ThreadPoolExecutor(max_workers=self.workers, thread_name_prefix="fetch")
        try:
            self.loop()
            self.wait_canary()
        except BaseException:
            self.abort.set()
            self.hold.set()
            self.kill_canary()
            raise
        finally:
            self.hold.set()
            # 実行中のワーカーが終わるのを待つ（次の件の前に抜けるので、長くはかからない）
            self.pool.shutdown(wait=True, cancel_futures=True)
            if self.canary_pool is not None:
                self.canary_pool.shutdown(wait=True, cancel_futures=True)
            self.drain_events()
        capped = bool(self.queue) and bool(self.max_items) and self.sent >= self.max_items
        self.state = "finished"
        self.reason = "max_items" if capped else "queue_empty"
        self.log.info("finished reason=%s processed=%d sent=%d", self.reason, self.run_n, self.sent)
        self.status(force=True)

    def loop(self):
        while self.queue or self.open_batches:
            self.check_control()
            self.process_events()  # 届いている結果（確認の失敗を含む）を、次の投入の前に記録する
            self.check_canary_timeout()
            self.check_canary_due()
            paused = os.path.exists(self.lay.pause)
            if paused and self.state != "paused":
                self.state, self.reason = "paused", "PAUSE"
                self.log.info("paused")
                self.status(force=True)
            elif not paused and self.state == "paused":
                self.state, self.reason = "running", ""
                self.log.info("resumed")
            now = time.time()
            closed = paused or now < self.gate_until
            if closed:
                self.hold.set()
            else:
                self.hold.clear()
            capped = bool(self.max_items) and self.sent >= self.max_items
            if capped and not self.open_batches:
                break
            if closed or capped or not self.queue or now < self.next_submit_at \
                    or self.open_batches >= self.workers:
                self.pump(0.2)
                continue
            self.submit_next()

    def submit_next(self):
        """キューの先頭から1バッチを取り出し、ワーカーへ渡す。主スレッドだけが呼ぶ。"""
        take = min(self.a.batch, len(self.queue))
        if self.max_items:
            take = min(take, self.max_items - self.sent)
        batch = [self.queue.popleft() for _ in range(take)]
        for it in batch:
            if it["file_id"] in self.inflight:
                raise Stop(EXIT_FAIL, "duplicate_dispatch")  # 同じ件を二重に投げない（起きれば実装の誤り）
        ready = [it for it in batch if not self.prefail(it)]
        if not ready:
            return
        self.sent += len(ready)
        self.bid_seq += 1
        for it in ready:
            self.inflight[it["file_id"]] = it
        self.open_batches += 1
        self.pool.submit(self.worker_batch, self.bid_seq, ready)
        self.next_submit_at = time.time() + max(self.a.interval, 0.0)

    def process_events(self):
        """届いている結果を、待たずに記録する（主スレッド）。"""
        got = False
        while True:
            try:
                ev = self.events.get_nowait()
            except queue_mod.Empty:
                break
            got = True
            self.handle(ev)
        if got:
            self.status()

    def pump(self, timeout):
        """ワーカーの結果を記録する（主スレッド）。待ちの間も、状態・停止の確認が回るように短く待つ。"""
        try:
            ev = self.events.get(timeout=timeout)
        except queue_mod.Empty:
            self.status()
            return
        self.handle(ev)
        while True:
            try:
                ev = self.events.get_nowait()
            except queue_mod.Empty:
                break
            self.handle(ev)
        self.status()

    def handle(self, ev):
        kind = ev[0]
        if kind == "frame":
            _, _bid, it, hdr, tmp, got, sha, trunc, wk = ev
            self.inflight.pop(it["file_id"], None)
            self.cur_month = it.get("month")
            self.finalize(it, hdr, tmp, got, sha, trunc, worker=wk)
            self.check_canary_due()
        elif kind == "done":
            _, _bid, remaining, interrupted, broken = ev
            self.open_batches -= 1
            for it in remaining:
                self.inflight.pop(it["file_id"], None)
            self.queue.extendleft(reversed(remaining))  # 届かなかった件は、先頭へ戻して次に投入する
            if broken:
                self.note_transport(broken)
                self.hold_until(self.backoff_seconds())
            elif not interrupted:
                self.transport_kind, self.transport_streak = None, 0
        elif kind == "canary":
            _, when, ck = ev
            self.record_canary(when, ck)
        else:  # "error": ワーカーの例外（Stop を含む）。そのまま上へ送る
            raise ev[2]

    def drain_events(self):
        while True:
            try:
                ev = self.events.get_nowait()
            except queue_mod.Empty:
                break
            if ev[0] == "frame":
                try:
                    os.unlink(ev[4])  # 記録しなかった本体は残さない（次回の再開で取り直す）
                except OSError:
                    pass

EMPTY_SHA256 = hashlib.sha256(b"").hexdigest()


def body_problem(got, sha, ctype, declared_mime):
    """成功にしてはいけない本文の判定（ok にする前に使う）。問題がなければ None、あれば (結果, 種別)。
    空本文（受信 0 バイト）と空の SHA-256 は、取り直し対象の失敗（failed）。
    text/html の応答で、宣言 MIME が HTML 系でないものは、HTML の隔離と同じく quarantined。
    どれも非一時的な種別なので、同じ run での即時の再試行はせず、次の実行で取り直す。"""
    if got == 0:
        return ("failed", "empty_body")
    if sha == EMPTY_SHA256:
        return ("failed", "empty_sha")  # 空の内容の SHA-256。0 バイトの受信でしか起きないが、念のため判定する
    mime = (ctype or "").split(";")[0].strip().lower()
    if mime == "text/html" and "html" not in (declared_mime or "").lower():
        return ("quarantined", "html_body")
    return None


REDIRECT_KINDS = {"non_slack_host", "redirect_limit"}


def is_redirect_kind(kind):
    return kind in REDIRECT_KINDS or (kind or "").startswith("http_3")


def is_done(row):
    r = row.get("result")
    if r in ("ok", "skipped"):
        return True
    if r == "failed" and L.is_permanent(row.get("error_kind") or ""):
        # 旧版（リダイレクトを追わない版）の転送系の失敗は、新しい転送の許可で取り直す。
        # 旧版の行には fetch_policy が無い。新版の永続エラーは、再試行しない。
        if row.get("fetch_policy") is None and is_redirect_kind(row.get("error_kind")):
            return False
        return True
    return False


def url_appeared(prev, item):
    """URL が無くて飛ばした件に、取得できるホストの URL が後の一覧で出たか。
    一覧を作るときの files.info が通信の失敗で終わった件や、90 日の制限で URL が返らなかった件を取りに行く。"""
    return (prev.get("result") == "skipped" and prev.get("error_kind") == "no_url"
            and bool(item.get("url")) and L.url_host(item["url"]) == L.ALLOWED_HOST)


def parse_args(argv):
    p = argparse.ArgumentParser(description="添付の取得担当（NixOS側）")
    p.add_argument("--root", default=L.root_dir())
    p.add_argument("--batch", type=int, default=50)
    p.add_argument("--interval", type=float, default=3.0, help="バッチ間の待ち（秒）。件の間隔はWSL側のINTERVAL_Sが担う")
    p.add_argument("--disk-min-gib", type=float, default=50.0)
    p.add_argument("--max-file-bytes", type=int, default=2 * GIB)
    p.add_argument("--max-hours", type=float, default=72.0)
    p.add_argument("--cooldown-429", type=int, default=600)
    p.add_argument("--backoff-base", type=float, default=10.0)
    p.add_argument("--backoff-max", type=float, default=120.0)
    p.add_argument("--status-interval", type=float, default=30.0)
    p.add_argument("--transport", default=None, help="テスト用。JSON配列で送信コマンドを置き換える")
    p.add_argument("--worklist", default=None, help="確認用。既定は input/worklist.jsonl")
    p.add_argument("--max-items", type=int, default=0,
                   help="確認用。WSLへ送る件数（再試行を含む）の上限。0 は無制限")
    p.add_argument("--workers", type=int, default=1,
                   help="取得の並列数（WSL への接続の数）。1 から %d まで。既定 1" % MAX_WORKERS)
    p.add_argument("--no-canary", action="store_true",
                   help="試験専用。本番では control/canary.json の確認用ファイルを必ず使う")
    p.add_argument("--canary-timeout", type=float, default=CANARY_TIMEOUT,
                   help="100件ごとの確認が完了するまでの上限（秒）。超えたら確認の失敗として止める。試験用。既定 %d" % CANARY_TIMEOUT)
    p.add_argument("--refetch-file-ids", default=None,
                   help="取り直す file_id の一覧（1行に1つ）。最新の結果が何でも未完了として取り直す。"
                        "未指定なら従来どおり（完了分は飛ばす）")
    a = p.parse_args(argv)
    if not 1 <= a.workers <= MAX_WORKERS:
        p.exit(EXIT_FAIL, "--workers は 1 から %d の範囲で指定する\n" % MAX_WORKERS)
    if not a.canary_timeout > 0:
        p.exit(EXIT_FAIL, "--canary-timeout は正の数で指定する\n")
    env = os.environ.get("SLACK_ATTACH_TRANSPORT")
    if a.transport:
        a.transport = json.loads(a.transport)
    elif env:
        a.transport = json.loads(env)
    else:
        a.transport = list(DEFAULT_TRANSPORT)
    return a


def main(argv=None):
    a = parse_args(sys.argv[1:] if argv is None else argv)
    f = Fetcher(a)
    signal.signal(signal.SIGTERM, lambda s, fr: setattr(f, "sigterm", True))
    signal.signal(signal.SIGINT, lambda s, fr: setattr(f, "sigterm", True))
    code = EXIT_OK
    try:
        f.run()
    except Stop as s:
        code = s.code
        f.state = "stopped"
        f.reason = s.reason
        if f.locked and f.log.handlers:
            f.log.info("stopped code=%d reason=%s kind=%s", code, s.reason, s.kind or "-")
        if code in (EXIT_REPEAT, EXIT_RATE, EXIT_DISK, EXIT_DEADLINE, EXIT_SYSTEM):
            f.write_stopped(code, s.kind)
    except Exception as e:  # 想定外。内容は出さず型名だけ残す
        code = EXIT_FAIL
        f.state, f.reason = "stopped", "exception:" + type(e).__name__
        if f.log.handlers:
            f.log.error("exception type=%s", type(e).__name__)
    finally:
        if f.locked:
            f.exit_code = code
            try:
                f.status(force=True)
            except OSError:
                pass
            try:
                f.clean_tmp()
            except OSError:
                pass
    return code


if __name__ == "__main__":
    sys.exit(main())
