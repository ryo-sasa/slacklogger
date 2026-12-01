"""scripts/ai_search_mcp.py の試験。合成データを返す偽の API だけを使う（本番・Slack には接続しない）。

実行: python3 -B -m unittest discover -s tests/ai-search -p 'test_*.py'
"""

from __future__ import annotations

import importlib.util
import json
import os
import stat
import subprocess
import sys
import tempfile
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "ai_search_mcp.py"

COOKIE = "synthetic-session-VALUE_0123456789"
BROWSER_COOKIE = "c" * 64
EXTENDED = "e" * 64
EXPIRES = "2027-02-06T08:00:00Z"
WS = "11111111-1111-4111-8111-111111111111"
CH1 = "22222222-2222-4222-8222-222222222222"
CH2 = "33333333-3333-4333-8333-333333333333"
MSG1 = "44444444-4444-4444-8444-444444444444"
MSG2 = "55555555-5555-4555-8555-555555555555"
MSG3 = "66666666-6666-4666-8666-666666666666"
SECRET_QUERY = "合成の検索語ABC"
SHORT_TEXT = "お知らせ <@U0TEST2> さん、<https://example.invalid/doc|資料> を確認 &amp; 返信して"
LONG_TEXT = "長い本文。" * 400
USER_NAMES = {"U0TEST1": "テスト太郎", "U0TEST2": "テスト花子"}


def load_module():
    spec = importlib.util.spec_from_file_location("ai_search_mcp", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    assert spec.loader is not None
    spec.loader.exec_module(module)
    return module


MODULE = load_module()


def message(message_id, channel_id, text, ts, author_id, display_name=None, replies=0, thread_ts=None):
    return {
        "id": message_id,
        "workspace_id": WS,
        "channel_id": channel_id,
        "source": {"team_id": "T0TEST", "channel_id": "C0TEST", "ts": ts, "thread_ts": thread_ts},
        "author": {"slack_user_id": author_id, "display_name": display_name},
        "body": {"text": text, "format": "mrkdwn"},
        "thread": {"parent_missing": False, "stored_reply_count": replies},
        "files": [],
        "state": "visible",
        "content_version": "v1",
    }


class FakeApi:
    """SlackLogger の公開経路（Worker と Rust の認証）のふるまいを、合成データで真似る。"""

    def __init__(self, mode="ok", redirect_to=None):
        self.mode = mode
        self.redirect_to = redirect_to
        self.requests = []
        self.valid = {COOKIE, EXTENDED}
        self.revoked = []
        api = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_GET(self):
                api.handle(self, "GET")

            def do_POST(self):
                api.handle(self, "POST")

        self.httpd = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.httpd.serve_forever, daemon=True)
        self.thread.start()

    @property
    def base(self):
        return f"http://127.0.0.1:{self.httpd.server_address[1]}"

    def close(self):
        self.httpd.shutdown()
        self.httpd.server_close()

    def send(self, handler, status, payload, headers=None):
        data = json.dumps(payload, ensure_ascii=False).encode("utf-8")
        handler.send_response(status)
        handler.send_header("Content-Type", "application/json")
        handler.send_header("Content-Length", str(len(data)))
        for key, value in (headers or {}).items():
            handler.send_header(key, value)
        handler.end_headers()
        handler.wfile.write(data)

    def send_empty(self, handler, status):
        handler.send_response(status)
        handler.send_header("Content-Length", "0")
        handler.end_headers()

    def handle(self, handler, method):
        url = urlsplit(handler.path)
        length = int(handler.headers.get("Content-Length") or 0)
        body = handler.rfile.read(length) if length else b""
        self.requests.append(
            {
                "method": method,
                "path": url.path,
                "query": parse_qs(url.query),
                "headers": {key.lower(): value for key, value in handler.headers.items()},
                "body": json.loads(body) if body else None,
                "raw_body": body,
            }
        )
        if self.mode == "redirect":
            return self.send(handler, 302, {}, {"Location": self.redirect_to + "/api/v1/me"})
        if handler.headers.get("Authorization") is not None:
            return self.send(handler, 401, {"error": {"code": "unauthorized"}})
        cookie = (handler.headers.get("Cookie") or "").removeprefix("__Host-slacklogger-session=")
        if method == "POST" and url.path in ("/api/v1/me/ai-session", "/auth/slack/logout"):
            if handler.headers.get("Origin") != self.base or body:
                return self.send(handler, 403, {"error": {"code": "forbidden"}})
            if url.path == "/auth/slack/logout":
                self.revoked.append(cookie)
                self.valid.discard(cookie)
                return self.send_empty(handler, 204)
            if self.mode in ("ai_forbidden", "ai_absent"):
                status = 403 if self.mode == "ai_forbidden" else 404
                return self.send(handler, status, {"error": {"code": "refused"}})
            if cookie != BROWSER_COOKIE:
                return self.send(handler, 401, {"error": {"code": "unauthorized"}})
            self.valid.add(EXTENDED)
            return self.send(
                handler, 200, {"cookie": "__Host-slacklogger-session", "session": EXTENDED, "expires_at": EXPIRES}
            )
        if self.mode == "expired" or cookie not in self.valid:
            return self.send(handler, 401, {"error": {"code": "unauthorized"}})
        if method == "POST":
            if handler.headers.get("Origin") != self.base:
                return self.send(handler, 403, {"error": {"code": "forbidden"}})
            if (handler.headers.get("Content-Type") or "").split(";")[0].strip() != "application/json":
                return self.send(handler, 415, {"error": {"code": "unsupported"}})
        prefix = f"/api/v1/workspaces/{WS}"
        query = parse_qs(url.query)
        if method == "GET" and url.path == "/api/v1/me":
            return self.send(
                handler, 200, {"id": "p", "display_name": "合成の利用者", "workspaces": [{"id": WS, "display_name": "合成"}]}
            )
        if method == "GET" and url.path == prefix + "/channels":
            if query.get("cursor") == ["page2"]:
                items = [{"id": CH2, "workspace_id": WS, "slack_channel_id": "C2", "name": "test-private", "kind": "private_channel"}]
                return self.send(handler, 200, {"items": items, "next_cursor": None})
            items = [{"id": CH1, "workspace_id": WS, "slack_channel_id": "C1", "name": "test-general", "kind": "public_channel"}]
            return self.send(handler, 200, {"items": items, "next_cursor": "page2"})
        if method == "POST" and url.path == prefix + "/search":
            hits = [
                {"message": message(MSG1, CH1, SHORT_TEXT, "1789887600.000100", "U0TEST1"), "score": None},
                {"message": message(MSG2, CH2, LONG_TEXT, "1789801200.000200", "U0TEST2", "テスト花子", replies=3), "score": None},
            ]
            payload = {
                "items": hits,
                "next_cursor": "next-1",
                "executed_modes": ["literal"],
                "partial": False,
                "user_names": USER_NAMES,
                "user_names_truncated": False,
            }
            return self.send(handler, 200, payload)
        if method == "GET" and url.path == prefix + f"/channels/{CH1}/messages":
            items = [message(MSG1, CH1, SHORT_TEXT, "1789887600.000100", "U0TEST1")]
            return self.send(handler, 200, {"items": items, "next_cursor": None, "user_names": USER_NAMES})
        if method == "GET" and url.path == prefix + f"/messages/{MSG1}/thread":
            replies = {
                "items": [message(MSG3, CH1, "返信の本文", "1789887700.000000", "U0TEST2", thread_ts="1789887600.000100")],
                "next_cursor": None,
            }
            payload = {
                "parent": message(MSG1, CH1, SHORT_TEXT, "1789887600.000100", "U0TEST1", replies=1),
                "parent_missing": False,
                "replies": replies,
                "user_names": USER_NAMES,
            }
            return self.send(handler, 200, payload)
        return self.send(handler, 404, {"error": {"code": "not_found"}})


INITIALIZE = {
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}},
}
INITIALIZED = {"jsonrpc": "2.0", "method": "notifications/initialized"}


def call(request_id, name, arguments):
    return {"jsonrpc": "2.0", "id": request_id, "method": "tools/call", "params": {"name": name, "arguments": arguments}}


class McpCase(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.home = Path(self.temp.name)
        self.config = self.home / "cfg"
        self.state = self.home / "state"
        self.api = FakeApi()
        self.base = self.api.base

    def tearDown(self):
        self.api.close()
        self.temp.cleanup()

    def write_cookie(self, value=COOKIE, mode=0o600):
        self.config.mkdir(parents=True, exist_ok=True)
        path = self.config / "session"
        path.write_text(value, encoding="ascii")
        os.chmod(path, mode)
        return path

    def env(self, base=None):
        return {
            "PATH": os.environ.get("PATH", ""),
            "HOME": str(self.home),
            "SLACKLOGGER_BASE_URL": base if base is not None else self.base,
            "SLACKLOGGER_AI_SEARCH_HOME": str(self.config),
            "SLACKLOGGER_AI_SEARCH_STATE": str(self.state),
        }

    def run_script(self, args, stdin="", base=None):
        return subprocess.run(
            [sys.executable, "-I", "-B", str(SCRIPT), *args],
            input=stdin,
            capture_output=True,
            text=True,
            encoding="utf-8",
            env=self.env(base),
            timeout=60,
        )

    def mcp(self, messages, base=None):
        stdin = "".join(json.dumps(item, ensure_ascii=False) + "\n" for item in messages)
        process = self.run_script(["serve"], stdin=stdin, base=base)
        self.assertEqual(process.returncode, 0, process.stderr)
        responses = [json.loads(line) for line in process.stdout.splitlines() if line.strip()]
        self.assertEqual(len({response.get("id") for response in responses}), len(responses))
        self.assertNotIn(COOKIE, process.stdout + process.stderr)
        return process, {response.get("id"): response for response in responses}

    def tool_text(self, response):
        result = response["result"]
        self.assertEqual(result["content"][0]["type"], "text")
        return result["content"][0]["text"], result["isError"]

    def usage_log(self):
        path = self.state / "usage.jsonl"
        return path.read_text(encoding="utf-8") if path.exists() else ""


class ProtocolTests(McpCase):
    def test_handshake_tools_and_errors(self):
        unknown_version = dict(INITIALIZE, id=2, params=dict(INITIALIZE["params"], protocolVersion="1999-01-01"))
        _, responses = self.mcp(
            [
                INITIALIZE,
                INITIALIZED,
                unknown_version,
                {"jsonrpc": "2.0", "id": 3, "method": "tools/list"},
                {"jsonrpc": "2.0", "id": 4, "method": "ping"},
                {"jsonrpc": "2.0", "id": 5, "method": "resources/list"},
                call(6, "drop_table", {}),
                {"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {}},
            ]
        )
        self.assertEqual(set(responses), {1, 2, 3, 4, 5, 6})
        self.assertEqual(responses[1]["result"]["protocolVersion"], "2025-06-18")
        self.assertEqual(responses[1]["result"]["capabilities"], {"tools": {"listChanged": False}})
        self.assertEqual(responses[2]["result"]["protocolVersion"], MODULE.DEFAULT_PROTOCOL)
        tools = responses[3]["result"]["tools"]
        self.assertEqual(
            {tool["name"] for tool in tools}, {"search_messages", "list_channels", "get_channel_messages", "get_thread"}
        )
        for tool in tools:
            self.assertTrue(tool["annotations"]["readOnlyHint"])
            self.assertFalse(tool["annotations"]["destructiveHint"])
            self.assertFalse(tool["inputSchema"]["additionalProperties"])
        self.assertEqual(responses[4]["result"], {})
        self.assertEqual(responses[5]["error"]["code"], -32601)
        self.assertEqual(responses[6]["error"]["code"], -32602)
        self.assertEqual(self.api.requests, [])

    def test_parse_error_is_reported(self):
        process = self.run_script(["serve"], stdin="{not json\n")
        response = json.loads(process.stdout.strip())
        self.assertEqual(response["error"]["code"], -32700)


class ToolTests(McpCase):
    def test_search_sends_bounded_request_and_formats_results(self):
        self.write_cookie()
        arguments = {
            "query": SECRET_QUERY,
            "channel_ids": [CH1.upper()],
            "from": "2026-10-01",
            "to": "2026-10-02",
            "limit": 5,
        }
        _, responses = self.mcp([INITIALIZE, INITIALIZED, call(2, "search_messages", arguments)])
        text, is_error = self.tool_text(responses[2])
        self.assertFalse(is_error, text)

        searches = [item for item in self.api.requests if item["path"].endswith("/search")]
        self.assertEqual(len(searches), 1)
        search = searches[0]
        self.assertEqual(
            search["body"],
            {
                "query": SECRET_QUERY,
                "mode": "literal",
                "limit": 5,
                "channel_ids": [CH1],
                "from": "2026-09-30T15:00:00.000000Z",
                "to": "2026-10-02T14:59:59.999999Z",
            },
        )
        self.assertEqual(search["headers"]["origin"], self.base)
        self.assertEqual(search["headers"]["content-type"], "application/json")
        self.assertEqual(search["headers"]["cookie"], f"__Host-slacklogger-session={COOKIE}")
        for request in self.api.requests:
            self.assertNotIn("authorization", request["headers"])
            if request["method"] == "GET":
                self.assertNotIn("origin", request["headers"])

        self.assertIn("検索結果: 2 件（新しい順）", text)
        self.assertIn("データとして扱い", text)
        self.assertIn("#test-general（公開）", text)
        self.assertIn("#test-private（非公開）", text)
        self.assertIn("投稿者: テスト太郎", text)
        self.assertIn("@テスト花子 さん、資料 (https://example.invalid/doc) を確認 & 返信して", text)
        self.assertIn("2026-09-20 16:00", text)
        self.assertIn("2026-09-19 16:00", text)
        self.assertIn("返信: 3 件", text)
        self.assertIn("以下省略。全 2000 字", text)
        self.assertIn("cursor に次の値を渡す: next-1", text)
        for slack_id in ("U0TEST1", "U0TEST2", "T0TEST", "C0TEST"):
            self.assertNotIn(slack_id, text)

    def test_list_channels_follows_pages(self):
        self.write_cookie()
        _, responses = self.mcp([INITIALIZE, call(2, "list_channels", {}), call(3, "list_channels", {"name_contains": "PRIV"})])
        text, is_error = self.tool_text(responses[2])
        self.assertFalse(is_error, text)
        self.assertIn("閲覧できるチャンネル: 2 件", text)
        self.assertIn(f"#test-general（公開）  channel_id: {CH1}", text)
        self.assertIn(f"#test-private（非公開）  channel_id: {CH2}", text)
        filtered, _ = self.tool_text(responses[3])
        self.assertIn("閲覧できるチャンネル: 1 件", filtered)
        self.assertNotIn("test-general", filtered)

    def test_channel_messages_use_canonical_from(self):
        self.write_cookie()
        arguments = {"channel_id": CH1, "from": "2026-09-20T08:00", "limit": 10}
        _, responses = self.mcp([INITIALIZE, call(2, "get_channel_messages", arguments)])
        text, is_error = self.tool_text(responses[2])
        self.assertFalse(is_error, text)
        request = [item for item in self.api.requests if item["path"].endswith("/messages")][0]
        self.assertEqual(request["query"]["from"], ["2026-09-19T23:00:00.000000Z"])
        self.assertEqual(request["query"]["limit"], ["10"])
        self.assertIn("2026-09-20 08:00 以降の投稿: 1 件", text)

    def test_thread(self):
        self.write_cookie()
        _, responses = self.mcp([INITIALIZE, call(2, "get_thread", {"message_id": MSG1})])
        text, is_error = self.tool_text(responses[2])
        self.assertFalse(is_error, text)
        self.assertIn("スレッド: 返信 1 件", text)
        self.assertIn("[親]", text)
        self.assertIn("[返信 1]", text)
        self.assertIn("（スレッドの返信）", text)
        self.assertIn("返信の本文", text)

    def test_invalid_arguments_are_rejected_before_any_request(self):
        self.write_cookie()
        _, responses = self.mcp(
            [
                INITIALIZE,
                call(2, "search_messages", {"query": "x", "sql": "drop"}),
                call(3, "search_messages", {"query": "  "}),
                call(4, "search_messages", {"query": "x", "limit": 500}),
                call(5, "search_messages", {"query": "x", "channel_ids": ["C123"]}),
                call(6, "search_messages", {"query": "x", "from": "2026-10-02", "to": "2026-10-01"}),
                call(7, "get_thread", {"message_id": "../../me"}),
                call(8, "search_messages", {"query": "x", "from": "来週"}),
            ]
        )
        for request_id in range(2, 9):
            text, is_error = self.tool_text(responses[request_id])
            self.assertTrue(is_error, (request_id, text))
        self.assertEqual(self.api.requests, [])


class BoundaryTests(McpCase):
    def test_expired_session_is_reported_without_leaking(self):
        self.write_cookie()
        self.api.mode = "expired"
        process, responses = self.mcp([INITIALIZE, call(2, "search_messages", {"query": SECRET_QUERY})])
        text, is_error = self.tool_text(responses[2])
        self.assertTrue(is_error)
        self.assertIn("login", text)
        log = self.usage_log()
        self.assertIn('"http_status": 401', log)
        for secret in (COOKIE, SECRET_QUERY):
            self.assertNotIn(secret, process.stdout + process.stderr + log)

    def test_usage_log_has_no_query_body_or_ids(self):
        self.write_cookie()
        self.mcp([INITIALIZE, call(2, "search_messages", {"query": SECRET_QUERY})])
        log = self.usage_log()
        record = json.loads(log.strip().splitlines()[-1])
        self.assertEqual(set(record), {"at", "tool", "ok", "items", "http_status", "ms"})
        self.assertEqual((record["tool"], record["ok"], record["items"]), ("search_messages", True, 2))
        for secret in (COOKIE, SECRET_QUERY, "お知らせ", MSG1, CH1, WS):
            self.assertNotIn(secret, log)
        self.assertEqual(stat.S_IMODE((self.state / "usage.jsonl").stat().st_mode), 0o600)

    def test_redirect_is_not_followed(self):
        target = FakeApi()
        try:
            self.api.mode = "redirect"
            self.api.redirect_to = target.base
            self.write_cookie()
            _, responses = self.mcp([INITIALIZE, call(2, "list_channels", {})])
            text, is_error = self.tool_text(responses[2])
            self.assertTrue(is_error)
            self.assertIn("転送", text)
            self.assertEqual(target.requests, [])
        finally:
            target.close()

    def test_cookie_file_must_be_private(self):
        self.write_cookie(mode=0o644)
        _, responses = self.mcp([INITIALIZE, call(2, "list_channels", {})])
        text, is_error = self.tool_text(responses[2])
        self.assertTrue(is_error)
        self.assertIn("chmod 600", text)
        self.assertEqual(self.api.requests, [])

    def test_missing_cookie_file(self):
        _, responses = self.mcp([INITIALIZE, call(2, "list_channels", {})])
        text, is_error = self.tool_text(responses[2])
        self.assertTrue(is_error)
        self.assertIn("login", text)
        self.assertEqual(self.api.requests, [])

    def test_base_url_must_be_https_or_local(self):
        self.write_cookie()
        for base in ("http://example.invalid", "https://example.invalid/path", "ftp://example.invalid", ""):
            _, responses = self.mcp([INITIALIZE, call(2, "list_channels", {})], base=base)
            text, is_error = self.tool_text(responses[2])
            self.assertTrue(is_error, base)
            self.assertIn("SLACKLOGGER_BASE_URL", text)
        self.assertEqual(self.api.requests, [])

    def test_base_url_file_is_used_when_env_is_empty(self):
        self.write_cookie()
        (self.config / "base_url").write_text(self.base + "\n", encoding="utf-8")
        _, responses = self.mcp([INITIALIZE, call(2, "list_channels", {})], base="")
        text, is_error = self.tool_text(responses[2])
        self.assertFalse(is_error, text)
        self.assertIn("閲覧できるチャンネル: 2 件", text)


class CommandTests(McpCase):
    def test_set_session_writes_private_file_without_echo(self):
        process = self.run_script(["set-session"], stdin=f"__Host-slacklogger-session={COOKIE}\n")
        self.assertEqual(process.returncode, 0, process.stderr)
        path = self.config / "session"
        self.assertEqual(path.read_text(encoding="ascii"), COOKIE)
        self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(self.config.stat().st_mode), 0o700)
        self.assertNotIn(COOKIE, process.stdout + process.stderr)

    def test_set_session_rejects_malformed_value(self):
        process = self.run_script(["set-session"], stdin="abc def; x=1\n")
        self.assertEqual(process.returncode, 1)
        self.assertFalse((self.config / "session").exists())
        self.assertNotIn("abc def", process.stdout + process.stderr)

    def test_check(self):
        self.write_cookie()
        process = self.run_script(["check"])
        self.assertEqual(process.returncode, 0, process.stderr)
        self.assertIn("ログインは有効です（閲覧できるチャンネル 2 件）", process.stdout)
        self.api.mode = "expired"
        process = self.run_script(["check"])
        self.assertEqual(process.returncode, 1)
        self.assertIn("login", process.stderr)

    def test_login_exchanges_browser_cookie_for_extended_session(self):
        process = self.run_script(["login"], stdin=f"__Host-slacklogger-session={BROWSER_COOKIE}\n")
        self.assertEqual(process.returncode, 0, process.stderr)
        self.assertIn("期限 2027-02-06 17:00", process.stdout)
        self.assertEqual((self.config / "session").read_text(encoding="ascii"), EXTENDED)
        self.assertEqual((self.config / "session_expires_at").read_text(encoding="ascii"), EXPIRES)
        for name in ("session", "session_expires_at"):
            self.assertEqual(stat.S_IMODE((self.config / name).stat().st_mode), 0o600)
        request = [item for item in self.api.requests if item["path"] == "/api/v1/me/ai-session"][0]
        self.assertEqual(request["method"], "POST")
        self.assertEqual(request["headers"]["origin"], self.base)
        self.assertEqual(request["headers"]["cookie"], f"__Host-slacklogger-session={BROWSER_COOKIE}")
        self.assertNotIn("content-type", request["headers"])
        self.assertEqual(request["raw_body"], b"")
        for secret in (BROWSER_COOKIE, EXTENDED):
            self.assertNotIn(secret, process.stdout + process.stderr)
        self.assertNotIn(BROWSER_COOKIE, "".join(p.read_text() for p in self.config.iterdir() if p.is_file()))
        process = self.run_script(["check"])
        self.assertEqual(process.returncode, 0, process.stderr)
        self.assertIn("期限 2027-02-06 17:00", process.stdout)
        self.assertNotIn("近いうちに", process.stdout)

    def test_login_refusals_write_nothing(self):
        for mode, words in (("ai_forbidden", "許可"), ("ai_absent", "まだ対応")):
            self.api.mode = mode
            process = self.run_script(["login"], stdin=BROWSER_COOKIE + "\n")
            self.assertEqual(process.returncode, 1)
            self.assertIn(words, process.stderr)
            self.assertFalse((self.config / "session").exists())
        self.api.mode = "ok"
        process = self.run_script(["login"], stdin=COOKIE + "\n")
        self.assertEqual(process.returncode, 1)
        self.assertIn("ブラウザのログインが切れています", process.stderr)
        self.assertFalse((self.config / "session").exists())

    def test_logout_revokes_then_removes_local_files(self):
        self.write_cookie(EXTENDED)
        (self.config / "session_expires_at").write_text(EXPIRES, encoding="ascii")
        process = self.run_script(["logout"])
        self.assertEqual(process.returncode, 0, process.stderr)
        self.assertEqual(self.api.revoked, [EXTENDED])
        request = [item for item in self.api.requests if item["path"] == "/auth/slack/logout"][0]
        self.assertEqual(request["headers"]["origin"], self.base)
        self.assertEqual(request["raw_body"], b"")
        self.assertFalse((self.config / "session").exists())
        self.assertFalse((self.config / "session_expires_at").exists())
        process = self.run_script(["logout"])
        self.assertEqual(process.returncode, 0)
        self.assertIn("ありません", process.stdout)

    def test_check_warns_before_expiry(self):
        self.write_cookie()
        import datetime as dt

        soon = (dt.datetime.now(dt.timezone.utc) + dt.timedelta(days=3)).strftime("%Y-%m-%dT%H:%M:%SZ")
        (self.config / "session_expires_at").write_text(soon, encoding="ascii")
        process = self.run_script(["check"])
        self.assertEqual(process.returncode, 0, process.stderr)
        self.assertIn("近いうちに login", process.stdout)


class HelperTests(unittest.TestCase):
    def test_parse_when(self):
        cases = [
            ("2026-10-01", False, "2026-09-30T15:00:00.000000Z"),
            ("2026-10-01", True, "2026-10-01T14:59:59.999999Z"),
            ("2026-10-01T09:00", False, "2026-10-01T00:00:00.000000Z"),
            ("2026-10-01 09:00", False, "2026-10-01T00:00:00.000000Z"),
            ("2026-10-01T09:00:00Z", False, "2026-10-01T09:00:00.000000Z"),
            ("2026-10-01T09:00:00+00:00", False, "2026-10-01T09:00:00.000000Z"),
        ]
        for value, end, expected in cases:
            self.assertEqual(MODULE.canonical_utc(MODULE.parse_when(value, end)), expected, value)
        for value in ("来週", "2026/10/01", "1999-12-31T00:00:00Z", "2026-13-01"):
            with self.assertRaises(MODULE.ToolError, msg=value):
                MODULE.parse_when(value, False)

    def test_render_text(self):
        names = {"U1AAA": "山田"}
        rendered = MODULE.render_text(
            "<@U1AAA> <@U9ZZZ> <#C1AAA|general> <#C2BBB> <!here> <https://a.invalid|リンク> <https://b.invalid> &lt;x&gt; &amp;",
            names,
        )
        self.assertEqual(
            rendered,
            "@山田 @(不明な利用者) #general #(チャンネル) @here リンク (https://a.invalid) https://b.invalid <x> &",
        )

    def test_rate_limiter(self):
        now = [100.0]
        slept = []
        limiter = MODULE.RateLimiter(3, 0.5, clock=lambda: now[0], sleep=lambda seconds: slept.append(seconds))
        limiter.acquire()
        limiter.acquire()
        self.assertEqual(slept, [0.5])
        limiter.acquire()
        with self.assertRaises(MODULE.ToolError):
            limiter.acquire()
        now[0] += 61
        limiter.acquire()

    def test_cookie_normalization(self):
        self.assertEqual(MODULE.normalize_cookie_value(" __Host-slacklogger-session=abc.DEF-123 \n"), "abc.DEF-123")
        for value in ("", "a b", "a;b", 'a"b', "a,b", "a\\b", "x" * 4097):
            with self.assertRaises(MODULE.ToolError, msg=value):
                MODULE.normalize_cookie_value(value)


if __name__ == "__main__":
    unittest.main()
