"""slack-attachments の共通部品（標準ライブラリのみ）。

fetcher.py / rebuild_index.py / reconcile.py / export_mapping.py / verify_blobs.py から使う。
manifest.jsonl は追記専用の正本。最新の結果は同じ file_id の最後の行。
"""
import codecs
import hashlib
import json
import os
import zipfile
from datetime import datetime, timezone
from urllib.parse import urlsplit

SCHEMA = "attachment-manifest/1"
FORMAT_VERSION = "1"
ALLOWED_HOST = "files.slack.com"

MIME = {
    "png": "image/png",
    "jpeg": "image/jpeg",
    "gif": "image/gif",
    "pdf": "application/pdf",
    "ooxml": "application/vnd.openxmlformats-officedocument (zip)",
    "zip": "application/zip",
    "zip_broken": "application/zip",
    "ole_cfb": "application/x-ole-storage",
    "text": "text/plain",
    "html": "text/html",
    "binary_unknown": "application/octet-stream",
}

PERMANENT_EXTRA = {"non_slack_host", "too_large", "too_large_declared", "redirect_limit", "no_url"}


class ManifestError(Exception):
    pass


def now_iso():
    return datetime.now(timezone.utc).isoformat(timespec="seconds")


def root_dir():
    env = os.environ.get("SLACK_ATTACH_ROOT")
    if env:
        return os.path.abspath(env)
    return os.path.join(os.path.expanduser("~"), "slack-attachments")


class Layout:
    def __init__(self, root):
        j = os.path.join
        self.root = root
        self.code = j(root, "code")
        self.blobs = j(root, "blobs")
        self.tmp = j(root, "tmp")
        self.control = j(root, "control")
        self.logs = j(root, "logs")
        self.monitor = j(root, "monitor")
        self.reports = j(root, "reports")
        self.exports = j(root, "exports")
        self.input = j(root, "input")
        self.worklist = j(self.input, "worklist.jsonl")
        self.worklist_meta = j(self.input, "worklist.meta.json")
        self.manifest = j(root, "manifest.jsonl")
        self.failures = j(root, "failures.jsonl")
        self.status = j(root, "status.json")
        self.index = j(root, "index.sqlite")
        self.version = j(root, "VERSION")
        self.pause = j(self.control, "PAUSE")
        self.stop = j(self.control, "STOP")
        self.lock = j(self.control, "fetcher.lock")
        self.stopped = j(self.control, "STOPPED_reason.json")
        # 診断用（2026-10-16 追加）。試行ごとの記録と、失敗・隔離・エラー応答の本文（blobs とは別、0600）
        self.attempts = j(self.logs, "attempts.jsonl")
        self.error_bodies = j(root, "error_bodies")
        self.quarantine = j(root, "quarantine")


def ensure_dirs(lay):
    for d in (lay.root, lay.blobs, lay.tmp, lay.control, lay.logs, lay.monitor,
              lay.reports, lay.exports, lay.input, lay.error_bodies, lay.quarantine):
        os.makedirs(d, mode=0o700, exist_ok=True)
        os.chmod(d, 0o700)


def blob_rel(sha):
    return "blobs/%s/%s" % (sha[:2], sha)


def write_bytes_atomic(path, data):
    tmp = "%s.%d.part" % (path, os.getpid())
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        with os.fdopen(fd, "wb") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def write_json_atomic(path, obj):
    data = (json.dumps(obj, ensure_ascii=False, indent=2, sort_keys=True) + "\n").encode("utf-8")
    write_bytes_atomic(path, data)


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, "rb") as f:
        for chunk in iter(lambda: f.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


# ---------- manifest（追記専用） ----------

def repair_manifest_tail(path):
    """末尾の不完全な行（改行で終わらない部分）を取り除く。取り除いたバイト数を返す。"""
    if not os.path.exists(path):
        return 0
    size = os.path.getsize(path)
    if size == 0:
        return 0
    with open(path, "rb+") as f:
        f.seek(size - 1)
        if f.read(1) == b"\n":
            return 0
        chunk_end = size
        keep = 0
        while True:
            start = max(0, chunk_end - 65536)
            f.seek(start)
            chunk = f.read(chunk_end - start)
            idx = chunk.rfind(b"\n")
            if idx >= 0:
                keep = start + idx + 1
                break
            if start == 0:
                keep = 0
                break
            chunk_end = start
        f.truncate(keep)
        f.flush()
        os.fsync(f.fileno())
    return size - keep


def load_rows(path):
    rows = []
    if not os.path.exists(path):
        return rows
    with open(path, "rb") as f:
        for n, line in enumerate(f, 1):
            if not line.endswith(b"\n"):
                raise ManifestError("tail_incomplete")
            try:
                rows.append(json.loads(line))
            except ValueError:
                raise ManifestError("bad_line:%d" % n)
    return rows


def append_row(path, row):
    data = (json.dumps(row, ensure_ascii=False, sort_keys=True, separators=(",", ":")) + "\n").encode("utf-8")
    fd = os.open(path, os.O_WRONLY | os.O_APPEND | os.O_CREAT, 0o600)
    try:
        view = memoryview(data)
        while view:
            n = os.write(fd, view)
            view = view[n:]
        os.fsync(fd)
    finally:
        os.close(fd)


def last_field(path, field):
    """追記ファイルの末尾の行の、数値の項目（無ければ 0）。末尾だけを読む（大きくならない）。"""
    if not os.path.exists(path):
        return 0
    size = os.path.getsize(path)
    if size == 0:
        return 0
    with open(path, "rb") as f:
        f.seek(max(0, size - 65536))
        lines = f.read().splitlines()
    for line in reversed(lines):
        try:
            return int(json.loads(line).get(field) or 0)
        except (ValueError, AttributeError, TypeError):
            continue
    return 0


def latest_map(rows):
    latest = {}
    for r in rows:
        latest[r.get("file_id")] = r
    return latest


# ---------- worklist（別の作業員が作る。読むだけ） ----------

def load_worklist(path):
    with open(path, "rb") as f:
        data = f.read()
    items = []
    seen = set()
    for n, line in enumerate(data.splitlines(), 1):
        if not line.strip():
            continue
        r = json.loads(line)
        if r.get("file_id") is None or r.get("priority") is None:
            raise ValueError("worklist_row_missing_key:%d" % n)
        fid = r["file_id"]
        if fid in seen:
            continue
        seen.add(fid)
        r["_line"] = n
        r["_wrid"] = r.get("worklist_row_id") or ("line:%d" % n)
        items.append(r)
    items.sort(key=lambda r: (int(r["priority"]), r["_line"]))
    return items, hashlib.sha256(data).hexdigest()


# ---------- 種別判定（先頭バイトとUTF-8の妥当性） ----------

def is_utf8_text(path):
    dec = codecs.getincrementaldecoder("utf-8")()
    with open(path, "rb") as f:
        while True:
            chunk = f.read(1 << 20)
            if not chunk:
                break
            if b"\x00" in chunk:
                return False
            try:
                dec.decode(chunk)
            except UnicodeDecodeError:
                return False
        try:
            dec.decode(b"", final=True)
        except UnicodeDecodeError:
            return False
    return True


def detect_magic(path):
    with open(path, "rb") as f:
        head = f.read(8192)
    low = head.lstrip()[:256].lower()
    if head.startswith(b"\x89PNG\r\n\x1a\n"):
        return "png"
    if head.startswith(b"\xff\xd8\xff"):
        return "jpeg"
    if head[:6] in (b"GIF87a", b"GIF89a"):
        return "gif"
    if head.startswith(b"%PDF-"):
        return "pdf"
    if head.startswith(b"PK\x03\x04"):
        try:
            with zipfile.ZipFile(path) as z:
                names = z.namelist()
            return "ooxml" if "[Content_Types].xml" in names else "zip"
        except (zipfile.BadZipFile, OSError, RuntimeError):
            return "zip_broken"
    if head.startswith(b"\xd0\xcf\x11\xe0\xa1\xb1\x1a\xe1"):
        return "ole_cfb"
    if low.startswith(b"<!doctype html") or low.startswith(b"<html"):
        return "html"
    if is_utf8_text(path):
        return "text"
    return "binary_unknown"


# ---------- 失敗の種別（再試行の判断） ----------

def _http_code(kind):
    if kind and kind.startswith("http_") and kind[5:].isdigit():
        return int(kind[5:])
    return None


def is_permanent(kind):
    """そのファイルだけの問題で、同じ URL を取り直しても結果が変わらないもの（再試行しない）。
    3xx は、WSL 側がリダイレクトを追わないため、取り直しても同じ結果になる。"""
    if not kind:
        return False
    code = _http_code(kind)
    if code is not None:
        if code == 401:
            return False  # 認証の問題は、システム全体の不具合（is_systemic）
        if 300 <= code < 400:
            return True
        return 400 <= code < 500 and code not in (408, 425, 429)
    return kind in PERMANENT_EXTRA


SYSTEMIC_KINDS = {"invalid_auth", "token_revoked", "missing_scope", "token_env_missing"}


def is_systemic(kind):
    """トークン・WSL接続・認証など、全件に効く不具合。1件でも出たら、直ちに止める。"""
    if not kind:
        return False
    return kind == "http_401" or kind in SYSTEMIC_KINDS or kind.startswith(("wsl_", "exception:"))


def is_transient(kind):
    if not kind:
        return False
    code = _http_code(kind)
    if code is not None:
        return code in (408, 425, 429) or 500 <= code < 600
    return kind.startswith(("network_error", "retry_exhausted", "transport_",
                            "truncated_stream", "size_mismatch_header"))


def url_host(url):
    if not url:
        return None
    return urlsplit(url).hostname
