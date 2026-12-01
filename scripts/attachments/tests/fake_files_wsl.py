#!/usr/bin/env python3
"""試験用。本物の wsl/fetch_wsl.py を読み込み、files.slack.com への接続だけを偽物に差し替えて動かす。
Slack には接続しない。取得担当の --transport（SLACK_ATTACH_TRANSPORT）に指定して使う。

環境変数:
  FAKE_FILES   file_id ごとの偽のファイル（JSON ファイル）。
               {"size": バイト数, "cl": Content-Length を付けるか（既定 true）,
                "cut": このバイト数を送った所で接続を切る, "cut_times": 切る回数（既定は毎回）}
  FAKE_LIMITS  fetch_wsl の定数の上書き（JSON。例 {"STREAM_MIN": 65536}）
  FAKE_TRACE   本体の読み取りを1行ずつ追記するファイル（file_id、1回の読み取りで返したバイト数）
  FAKE_STATE   切った回数を数える印を置くファイル名の頭
  FAKE_HTTP    "1" なら、偽の応答オブジェクトではなく、127.0.0.1 の HTTP サーバーと標準の http.client を使う
               （応答の読み取り、接続の使い回し、途中の切断を実際の動きで確かめる）
"""
import hashlib
import http.client
import http.server
import importlib.util
import json
import os
import socket
import sys
import threading

HERE = os.path.dirname(os.path.abspath(__file__))
WSL_SOURCE = os.path.join(HERE, "..", "wsl", "fetch_wsl.py")
BLOCK = 64 * 1024


def load_wsl():
    spec = importlib.util.spec_from_file_location("fetch_wsl_under_test", WSL_SOURCE)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def block(fid, index):
    seed = hashlib.sha256(("%s:%d" % (fid, index)).encode()).digest()
    return seed * (BLOCK // len(seed))


def content(fid, offset, n):
    """file_id と位置で決まる内容。先頭は %PDF。大きくても、読んだ分だけを作る。"""
    out = bytearray()
    pos = offset
    while len(out) < n:
        index, skip = divmod(pos, BLOCK)
        piece = block(fid, index)[skip:skip + (n - len(out))]
        out += piece
        pos += len(piece)
    head = b"%PDF-1.4\n"
    if offset < len(head):
        part = head[offset:offset + n]
        out[:len(part)] = part
    return bytes(out)


def expected_sha256(fid, size):
    h = hashlib.sha256()
    pos = 0
    while pos < size:
        n = min(1 << 20, size - pos)
        h.update(content(fid, pos, n))
        pos += n
    return h.hexdigest()


def trace(fid, n):
    path = os.environ.get("FAKE_TRACE")
    if path:
        with open(path, "a", encoding="utf-8") as f:
            f.write(json.dumps({"fid": fid, "n": n}) + "\n")


def should_cut(fid, times):
    base = os.environ.get("FAKE_STATE", "")
    for i in range(1, times + 1):
        try:
            os.close(os.open("%s.%s.cut-%d" % (base, fid, i), os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600))
            return True
        except FileExistsError:
            continue
    return False


class Response:
    def __init__(self, fid, spec):
        self.fid = fid
        self.size = spec["size"]
        self.status = spec.get("status", 200)
        self.headers = {"Content-Type": "application/pdf"}
        if spec.get("cl", True):
            self.headers["Content-Length"] = str(self.size)
        self.pos = 0
        self.end = self.size
        cut = spec.get("cut")
        if cut is not None and (spec.get("cut_times") is None or should_cut(fid, spec["cut_times"])):
            self.end = cut
        self.will_close = False

    def read(self, amt=None):
        n = max(0, self.end - self.pos) if amt is None else max(0, min(amt, self.end - self.pos))
        data = content(self.fid, self.pos, n) if n else b""
        self.pos += n
        trace(self.fid, n)
        return data

    def isclosed(self):
        return self.pos >= self.size


class Connection:
    def __init__(self, files):
        self.files = files
        self.fid = None

    def request(self, method, path, headers=None):
        self.fid = path.split("?")[0].rsplit("/", 1)[-1].rsplit(".", 1)[0]

    def getresponse(self):
        return Response(self.fid, self.files[self.fid])

    def close(self):
        pass


def serve(files):
    """127.0.0.1 で偽のファイルを返すサーバーを起こし、ポート番号を返す。"""

    class Handler(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def log_message(self, *args):
            pass

        def do_GET(self):
            fid = self.path.split("?")[0].rsplit("/", 1)[-1].rsplit(".", 1)[0]
            source = Response(fid, files[fid])
            self.send_response(200)
            for key, value in source.headers.items():
                self.send_header(key, value)
            if "Content-Length" not in source.headers:
                self.send_header("Connection", "close")
                self.close_connection = True
            self.end_headers()
            try:
                while True:
                    data = source.read(256 * 1024)
                    if not data:
                        break
                    self.wfile.write(data)
                self.wfile.flush()
            except OSError:
                self.close_connection = True
                return
            if source.end < source.size:  # 途中で切る
                self.close_connection = True
                self.connection.shutdown(socket.SHUT_RDWR)

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    server.daemon_threads = True
    server.handle_error = lambda request, address: None
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server.server_address[1]


def main():
    m = load_wsl()
    with open(os.environ["FAKE_FILES"], encoding="utf-8") as f:
        files = json.load(f)
    for key, value in json.loads(os.environ.get("FAKE_LIMITS") or "{}").items():
        if not hasattr(m, key):
            raise SystemExit("unknown limit " + key)
        setattr(m, key, value)
    m.INTERVAL_S = 0
    m.CONN_WAITS = (0, 0, 0, 0)
    m.load_token = lambda: "fake-token"
    if os.environ.get("FAKE_HTTP") == "1":
        port = serve(files)

        def take_conn(host, rec):
            conn = m.POOL.get(host)
            if conn is not None:
                trace("-conn-reused", 0)
                return conn, True
            conn = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
            conn.connect()
            m.POOL[host] = conn
            return conn, False

        m.take_conn = take_conn
    else:
        m.take_conn = lambda host, rec: (Connection(files), False)
    m.cli()


if __name__ == "__main__":
    main()
