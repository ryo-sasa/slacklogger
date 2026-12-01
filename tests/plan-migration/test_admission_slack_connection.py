"""admission_auto_renew.py の Slack への接続（合成のサーバーだけを使う）。

SYN に応答が無い状態は loopback で作る。Linux は listen の待ち行列が満ちている間、新しい SYN を捨てる。
"""
import http.server
import importlib.util
import socket
import sys
import threading
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
_spec = importlib.util.spec_from_file_location('admission_connection', ROOT / 'scripts' / 'admission_auto_renew.py')
ADM = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(ADM)


class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def __init__(self, listener, silent=False):
        super().__init__(listener.getsockname(), Handler, bind_and_activate=False)
        self.socket.close()
        self.socket = listener
        self.silent = silent
        self.requests = 0
        self.peers = set()
        self.thread = threading.Thread(target=self.serve_forever, kwargs={'poll_interval': 0.05}, daemon=True)

    def handle_error(self, request, client_address):
        pass  # 待ち行列を埋めた接続の後始末


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'

    def do_GET(self):
        self.server.requests += 1
        self.server.peers.add(self.client_address)
        if self.server.silent:  # 受け取った後、応答せずに閉じる
            self.close_connection = True
            return
        body = b'{"ok":true}'
        self.send_response(200)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *args):
        pass


def listener(backlog):
    sock = socket.socket()
    sock.bind(('127.0.0.1', 0))
    sock.listen(backlog)
    return sock


def unanswering():
    sock = listener(0)
    held = []
    for _ in range(8):
        try:
            held.append(socket.create_connection(sock.getsockname(), timeout=0.1))
        except TimeoutError:
            return sock, held
    raise AssertionError('the accept queue did not fill')


@unittest.skipUnless(sys.platform == 'linux', 'Linux の待ち行列の動きを使う')
class SlackConnectionTests(unittest.TestCase):
    def setUp(self):
        self._saved = (ADM.CONNECT_TIMEOUT, ADM.SLACK_CONNECTION)
        ADM.CONNECT_TIMEOUT = 0.4
        ADM.SLACK_CONNECTION = ADM.SlackConnection()
        self.servers = []
        self.sockets = []

    def tearDown(self):
        ADM.SLACK_CONNECTION.close()
        ADM.CONNECT_TIMEOUT, ADM.SLACK_CONNECTION = self._saved
        for sock in self.sockets:
            sock.close()
        for server in self.servers:
            if server.thread.is_alive():
                server.shutdown()
            server.server_close()

    def serve(self, sock, silent=False):
        server = Server(sock, silent)
        self.servers.append(server)
        server.thread.start()
        return server

    def url(self, sock):
        return 'http://127.0.0.1:%d/api' % sock.getsockname()[1]

    def test_requests_reuse_one_connection(self):
        sock = listener(8)
        server = self.serve(sock)
        for _ in range(5):
            status, body, attempts = ADM.fetch_info(self.url(sock), 'synthetic', 'C0SYNTH')
            self.assertEqual((status, body, attempts), (200, b'{"ok":true}', 1))
        self.assertEqual((server.requests, len(server.peers)), (5, 1))
        self.assertEqual(ADM.SLACK_CONNECTION.opened, 1)

    def test_unanswered_syn_is_cut_and_a_new_connection_succeeds(self):
        sock, held = unanswering()
        self.sockets += held
        server = Server(sock)
        self.servers.append(server)
        # 1 回目を打ち切った後、2 回目の前に受け付けを始める
        timer = threading.Timer(0.5, server.thread.start)
        timer.start()
        self.addCleanup(timer.join)
        started = time.monotonic()
        status, _, _ = ADM.SLACK_CONNECTION.get(self.url(sock) + '/x', 'synthetic')
        elapsed = time.monotonic() - started
        self.assertEqual(status, 200)
        self.assertEqual(server.requests, 1)
        self.assertGreaterEqual(ADM.SLACK_CONNECTION.connect_failures, 1)
        self.assertLess(elapsed, 0.98)  # 最初の SYN の送り直し（1 秒後）より早い

    def test_attempts_are_bounded(self):
        sock, held = unanswering()
        self.sockets += held + [sock]
        started = time.monotonic()
        with self.assertRaises(OSError):
            ADM.SLACK_CONNECTION.get(self.url(sock) + '/x', 'synthetic')
        elapsed = time.monotonic() - started
        self.assertEqual(ADM.SLACK_CONNECTION.connect_failures, ADM.CONNECT_ATTEMPTS)
        self.assertGreaterEqual(elapsed, 1.9)
        self.assertLess(elapsed, 4)

    def test_a_sent_request_is_not_resent_by_the_connection(self):
        sock = listener(8)
        server = self.serve(sock, silent=True)
        with self.assertRaises(Exception):
            ADM.SLACK_CONNECTION.get(self.url(sock) + '/x', 'synthetic')
        time.sleep(0.2)
        self.assertEqual(server.requests, 1)


if __name__ == '__main__':
    unittest.main()
