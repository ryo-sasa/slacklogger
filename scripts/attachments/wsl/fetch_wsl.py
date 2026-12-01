# WSL側のダウンロード担当（標準ライブラリのみ）。
# 標準入力: JSON行 {"file_id": "...", "url": "..."} を1件ずつ受け取る。
# 標準出力: フレームを順に書く。1行目はJSONヘッダー（file_id, http_status, content_type,
#   content_length, redirects, retries, conn_fail, connect_ms, reused, stop, body_len, ms、
#   および診断用の hops, refused_by, n429, retry_after_hdr, seen_bytes, first_kind,
#   err_body_suppressed, script_sha12）、続けて本体のバイト列 body_len バイト。
#   200 以外の最終応答では、本体の先頭 ERR_HEAD バイトだけを送る（トークンらしい文字列があれば送らない）。
#   200 で Content-Length が STREAM_MIN を超える本体は、メモリに溜めずに CHUNK ずつ流す。ヘッダー行は最初の
#   CHUNK を読んだ後に書く（ms はそこまでの時間）。途中で切れたら、そこで終了する（受け側は本体が足りないと分かる）。
# 規則: 同時実行は1件。件数の間隔は INTERVAL_S 秒。429は Retry-After、5xxは指数バックオフ。
#   接続の確立や送受信の失敗（接続タイムアウト、拒否、リセット）は、長く待たず、短い待ちの後に
#   新しい接続で再試行する。1回の実行（1バッチ）の中では、同じホストへの接続を使い回す。
# トークンは SLACKLOGGER_SLACK_TOKEN_FILE が指すオーナー専用ファイルから読み、出力しない。
# WSLのディスクへは書かない。診断は件数のみ標準エラーへ出す（URL・ID・トークンは出さない）。
# 転送（3xx）: 許可リストのホストだけを追う（最大 MAX_REDIRECTS 回）。Authorization は、
#   許可リストを通ったリクエストにだけ付ける。許可されない先は、リクエストを送らず non_slack_host。
# hops は、各応答（転送の段）のホスト区分とパス区分だけを載せる（URL・クエリの値は載せない）。
#   h: files（files.slack.com）・ws（<ワークスペース>.slack.com）・other。
#   p: "/"・"/files-pri/"・"/files-tmb/"・other。s: HTTP ステータス、または refused（送らなかった）・conn（接続の失敗）。
import codecs
import hashlib
import http.client
import json
import os
import re
import ssl
import sys
import time
from urllib.parse import urlsplit, urljoin

INTERVAL_S = 3
MAX_BODY = 2 * 1024 * 1024 * 1024  # 1件の上限。NixOS 側の --max-file-bytes の既定と同じ
BUFFER_MAX = 300 * 1024 * 1024  # Content-Length が無い応答は、長さを先に送れないのでメモリに読む。その上限
STREAM_MIN = 32 * 1024 * 1024  # これを超える本体は逐次で流す
CHUNK = 1024 * 1024
MAX_REDIRECTS = 2
MAX_ATTEMPTS = 3  # 429・5xx の試行上限（Retry-After か指数バックオフで待つ）
CONNECT_TIMEOUT = 12  # 接続（名前解決・TCP・TLS）の上限秒。SYN が落ちたら、ここで打ち切って張り直す
READ_TIMEOUT = 120  # 読み取りの上限秒。大きいファイルがあるため据え置き
MAX_CONN_RETRIES = 4  # 接続の失敗の再試行上限（1件で最大5回まで接続する）
CONN_WAITS = (0, 1, 2, 4)  # 接続の失敗の後の待ち（秒）。1回目は待たずに張り直す
SMALL_BODY = 64 * 1024  # 200 以外の応答で、接続を使い回すために読み捨てる上限
ERR_HEAD = 2048  # 200 以外の最終応答で送る本体の先頭（バイト）。診断用
USER_AGENT = "Python-urllib/%d.%d" % sys.version_info[:2]  # 従来と同じ送信者表示
TLS_CONTEXT = ssl.create_default_context()
POOL = {}  # ホスト名 -> 使い回す接続（この実行の中だけ）

# 転送先の許可: https、ホスト名が files.slack.com か <ワークスペース名>.slack.com、
# パスが /files-pri/ か /files-tmb/ で始まるもの。ワークスペース名は設定に無いため、
# [a-z0-9-]+ の名前で、予約語（files, app, api, www, status, slack）以外に限る。
WS_HOST_RE = re.compile(r"^[a-z0-9-]+\.slack\.com$")
RESERVED_WS = {"files", "app", "api", "www", "status", "slack"}
REDIRECT_PATH_PREFIXES = ("/files-pri/", "/files-tmb/")

# トークンらしい文字列（Slack のトークンの接頭辞、Bearer、認証ヘッダー）。診断の本体に含まれていたら送らない
TOKEN_LIKE_RE = re.compile(rb"xox[a-z]-|xapp-|bearer\s|authorization:", re.IGNORECASE)


def _own_sha12():
    """このスクリプト自体の SHA-256 の先頭12桁（版の識別用。秘密は含まない）。"""
    try:
        with open(os.path.abspath(__file__), "rb") as fh:
            return hashlib.sha256(fh.read()).hexdigest()[:12]
    except OSError:
        return None


SCRIPT_SHA12 = _own_sha12()


def host_allowed(url, is_redirect):
    """リクエストしてよい URL か。Authorization ヘッダーを付けてよい先の判定にも使う。"""
    try:
        parts = urlsplit(url)
        host = parts.hostname or ""
        parts.port  # 不正なポートは ValueError
    except ValueError:
        return False
    # 認証情報・ポート・大文字混じりの表記を除き、ホスト名だけの形に限る
    if parts.scheme != "https" or not host or parts.netloc.lower() != host:
        return False
    if not is_redirect:
        return host == "files.slack.com"
    if ".." in parts.path or not parts.path.startswith(REDIRECT_PATH_PREFIXES):
        return False
    if host == "files.slack.com":
        return True
    if not WS_HOST_RE.match(host):
        return False
    return host.split(".")[0] not in RESERVED_WS


def host_class(host):
    """診断用のホスト区分（許可の判定には使わない）。"""
    host = host or ""
    if host == "files.slack.com":
        return "files"
    if WS_HOST_RE.match(host) and host.split(".")[0] not in RESERVED_WS:
        return "ws"
    return "other"


def path_class(path):
    """診断用のパス区分（許可の判定には使わない）。クエリは含めない。"""
    p = path or "/"
    for pre in REDIRECT_PATH_PREFIXES:
        if p.startswith(pre):
            return pre
    return "/" if p == "/" else "other"


def refused_by(url, is_redirect):
    """送らなかった理由の区分: host（ホスト・表記）か path（転送先のパス）。診断用。"""
    if not is_redirect:
        return "host"
    try:
        parts = urlsplit(url)
        host = parts.hostname or ""
    except ValueError:
        return "host"
    if parts.scheme != "https" or parts.netloc.lower() != host or host_class(host) == "other":
        return "host"
    return "path"


def load_token():
    path = os.environ.get("SLACKLOGGER_SLACK_TOKEN_FILE", "")
    if not path:
        raise SystemExit("token_env_missing")
    lst = os.lstat(path)
    if os.path.islink(path) or (lst.st_mode & 0o777) != 0o600 or lst.st_uid != os.getuid():
        raise SystemExit("token_file_permission_refused")
    with open(path, encoding="utf-8") as fh:
        return fh.read().strip()


def retry_after_int(headers):
    """Retry-After の値（秒の整数）。数字でなければ None。診断用（待ちには使わない。待ちは従来どおり）。"""
    value = headers.get("Retry-After", "") if headers is not None else ""
    return int(value) if value.isdigit() else None


def retry_wait(headers, attempt):
    value = headers.get("Retry-After", "") if headers is not None else ""
    if value.isdigit():
        return min(max(int(value), 1), 120)
    return min(10 * (2 ** attempt), 120)


def first_kind(data):
    """本体の先頭の種別だけ（内容は返さない）: empty, zip, html, json, text, binary。"""
    head = bytes(data[:512])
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
            codecs.getincrementaldecoder("utf-8")().decode(head, final=False)
            return "text"
        except UnicodeDecodeError:
            pass
    return "binary"


def token_like(data, token):
    if TOKEN_LIKE_RE.search(data):
        return True
    return bool(token) and token.encode("utf-8") in data


class StreamAborted(Exception):
    """逐次で流している途中で本体が切れた。続きのフレームを書くと区切りがずれるので、そこで終了する。"""


class Stream:
    """逐次で流す本体。first は読み取り済みの先頭、残りは copy_to で読む。"""

    def __init__(self, host, resp, length, first):
        self.host, self.resp, self.length, self.first = host, resp, length, first

    def copy_to(self, out):
        sent = 0
        chunk = self.first
        self.first = b""
        try:
            while chunk:
                chunk = chunk[:self.length - sent]
                out.write(chunk)
                sent += len(chunk)
                if sent >= self.length:
                    break
                chunk = self.resp.read(min(CHUNK, self.length - sent))
        except BrokenPipeError:
            raise
        except Exception as e:
            drop_conn(self.host)
            raise StreamAborted(type(e).__name__)
        if sent != self.length:
            drop_conn(self.host)
            raise StreamAborted("short_body")
        if self.resp.will_close or not self.resp.isclosed():
            drop_conn(self.host)


class ConnectFailure(Exception):
    """接続の確立・送信・応答の受け取りに失敗した。待ちは短くし、新しい接続で再試行する。"""

    def __init__(self, cause):
        super().__init__(type(cause).__name__)
        self.cause = cause


def drop_conn(host):
    conn = POOL.pop(host, None)
    if conn is not None:
        try:
            conn.close()
        except Exception:
            pass


def take_conn(host, rec):
    """使い回せる接続があれば返す。無ければ張る。返り値: (接続, 使い回したか)。"""
    conn = POOL.get(host)
    if conn is not None:
        return conn, True
    t0 = time.monotonic()
    conn = http.client.HTTPSConnection(host, 443, timeout=CONNECT_TIMEOUT, context=TLS_CONTEXT)
    try:
        conn.connect()
        conn.sock.settimeout(READ_TIMEOUT)
    except Exception as e:
        conn.close()
        rec["connect_ms"] += int((time.monotonic() - t0) * 1000)
        raise ConnectFailure(e)
    rec["connect_ms"] += int((time.monotonic() - t0) * 1000)
    POOL[host] = conn
    return conn, False


def get_once(host, path, token, rec):
    """GET を1回送り、応答の本体まで読む。返り値: (status, headers, data, complete)。
    大きい 200 の本体は読み切らず、data に Stream を返す。上限を超える長さが宣言された本体は読まない。
    使い回した接続が切れていた場合だけ、新しい接続で1回やり直す（失敗回数には数えない）。
    接続・送信・応答の失敗は ConnectFailure。complete は、本体を上限内で読み切れたか。"""
    req_headers = {"Authorization": "Bearer " + token, "User-Agent": USER_AGENT}
    retried_stale = False
    while True:
        conn, reused = take_conn(host, rec)
        try:
            conn.request("GET", path, headers=req_headers)
            resp = conn.getresponse()
        except Exception as e:
            drop_conn(host)
            if reused and not retried_stale:
                retried_stale = True
                continue
            raise ConnectFailure(e)
        break
    rec["reused"] = reused
    cl = resp.headers.get("Content-Length")
    length = int(cl) if cl and cl.isdigit() else None
    if resp.status == 200 and length is not None:
        if length > MAX_BODY:
            drop_conn(host)
            rec["declared_over_limit"] = length
            return resp.status, resp.headers, b"", False
        if length > STREAM_MIN:
            try:
                first = resp.read(CHUNK)
            except Exception as e:
                drop_conn(host)
                raise ConnectFailure(e)
            if not first:
                drop_conn(host)
                raise ConnectFailure(http.client.IncompleteRead(b""))
            return resp.status, resp.headers, Stream(host, resp, length, first), True
    if resp.status != 200:
        limit = SMALL_BODY
    elif length is not None:
        limit = length  # ここに来る長さは STREAM_MIN 以下
    else:
        limit = min(BUFFER_MAX, MAX_BODY)
    try:
        data = resp.read(limit + 1)
    except Exception as e:
        drop_conn(host)
        raise ConnectFailure(e)
    complete = len(data) <= limit
    if resp.status == 200 and complete and length is not None and len(data) < length:
        # 本体が宣言より短い（途中で切れた）。新しい接続で取りなおす
        drop_conn(host)
        raise ConnectFailure(http.client.IncompleteRead(data))
    if not complete or resp.will_close or not resp.isclosed():
        drop_conn(host)
    return resp.status, resp.headers, data, complete


def add_hop(rec, url, status):
    """転送の段を1つ記録する（区分とステータスだけ。URL の値は残さない）。"""
    try:
        parts = urlsplit(url)
        h, p = host_class(parts.hostname), path_class(parts.path)
    except ValueError:
        h, p = "other", "other"
    rec["hops"].append({"h": h, "p": p, "s": status})


def error_head(rec, data, token):
    """200 以外の最終応答の本体の先頭。トークンらしい文字列があれば送らない（理由だけ残す）。"""
    head = bytes(data[:ERR_HEAD])
    if not head:
        return b""
    if token_like(head, token):
        rec["err_body_suppressed"] = "token_like"
        return b""
    rec["first_kind"] = first_kind(head)
    return head


def fetch(file_id, url, token):
    rec = {"file_id": file_id, "http_status": None, "content_type": None,
           "content_length": None, "redirects": 0, "retries": 0, "conn_fail": 0,
           "connect_ms": 0, "reused": None, "stop": None, "body_len": 0,
           "hops": [], "refused_by": None, "n429": 0, "retry_after_hdr": None,
           "seen_bytes": None, "first_kind": None, "err_body_suppressed": None}
    body = b""
    cur = url
    attempt = 0
    conn_fail = 0
    while True:
        # リクエストの前に必ず判定する。許可されない先へは、ヘッダーも付けずに送らない
        is_redirect = rec["redirects"] > 0
        if not host_allowed(cur, is_redirect=is_redirect):
            rec["stop"] = "non_slack_host"
            rec["refused_by"] = refused_by(cur, is_redirect)
            add_hop(rec, cur, "refused")
            break
        parts = urlsplit(cur)
        path = (parts.path or "/") + ("?" + parts.query if parts.query else "")
        try:
            status, headers, data, complete = get_once(parts.hostname, path, token, rec)
        except ConnectFailure as e:
            conn_fail += 1
            rec["conn_fail"] += 1
            rec["retries"] += 1
            if conn_fail > MAX_CONN_RETRIES:
                rec["stop"] = "network_error:" + type(e.cause).__name__
                add_hop(rec, cur, "conn")
                break
            time.sleep(CONN_WAITS[conn_fail - 1])
            continue
        rec["http_status"] = status
        over = rec.pop("declared_over_limit", None)
        streaming = isinstance(data, Stream)
        rec["seen_bytes"] = data.length if streaming else (over if over is not None else len(data))
        if status == 200:
            rec["content_type"] = headers.get("Content-Type")
            rec["content_length"] = headers.get("Content-Length")
            add_hop(rec, cur, status)
            if complete:
                body = data
                rec["first_kind"] = first_kind(data.first if streaming else data)
            else:
                rec["stop"] = "too_large"
            break
        if status in (301, 302, 303, 307, 308):
            location = headers.get("Location")
            add_hop(rec, cur, status)
            if not location or rec["redirects"] >= MAX_REDIRECTS:
                rec["stop"] = "redirect_limit"
                break
            rec["redirects"] += 1
            cur = urljoin(cur, location)
            continue
        if status in (429, 500, 502, 503, 504):
            if status == 429:
                rec["n429"] += 1
            rec["retry_after_hdr"] = retry_after_int(headers)
            attempt += 1
            rec["retries"] += 1
            if attempt >= MAX_ATTEMPTS:
                rec["stop"] = "retry_exhausted:%d" % status
                add_hop(rec, cur, status)
                body = error_head(rec, data, token)
                break
            drop_conn(parts.hostname)  # 長く待つので、待つあいだの接続は使い回さない
            time.sleep(retry_wait(headers, attempt))
            continue
        rec["stop"] = "http_error"
        add_hop(rec, cur, status)
        body = error_head(rec, data, token)
        break
    rec["body_len"] = body.length if isinstance(body, Stream) else len(body)
    return rec, body


def main():
    token = load_token()
    out = sys.stdout.buffer
    items = [json.loads(line) for line in sys.stdin if line.strip()]
    for i, item in enumerate(items):
        if i:
            time.sleep(INTERVAL_S)
        t0 = time.monotonic()
        rec, body = fetch(item["file_id"], item["url"], token)
        rec["ms"] = int((time.monotonic() - t0) * 1000)
        rec["script_sha12"] = SCRIPT_SHA12
        out.write((json.dumps(rec, ensure_ascii=False) + "\n").encode("utf-8"))
        if isinstance(body, Stream):
            body.copy_to(out)
        else:
            out.write(body)
        out.flush()
    for host in list(POOL):
        drop_conn(host)
    sys.stderr.write(json.dumps({"items_processed": len(items)}) + "\n")


def cli():
    try:
        main()
    except StreamAborted as e:
        # "stop" の項目は書かない（受け側は、書くと全件に効く不具合として扱う）
        sys.stderr.write(json.dumps({"stream_aborted": str(e)}) + "\n")
        sys.stdout.flush()
        sys.exit(1)
    except SystemExit as e:
        sys.stderr.write(json.dumps({"stop": str(e.code)}) + "\n")
        sys.exit(1)
    except Exception as e:
        sys.stderr.write(json.dumps({"stop": "exception:" + type(e).__name__}) + "\n")
        sys.exit(1)


if __name__ == "__main__":
    cli()
