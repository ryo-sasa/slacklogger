"""Browser-level checks for the static D0 UI using synthetic localhost APIs.

Requires the already-installed Python Playwright package and a local Chrome
installation. This test never contacts a database, WSL, Slack, or an external
host; it does not install or download browser dependencies.
"""

from __future__ import annotations

import json
import re
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import parse_qs, urlsplit

from playwright.sync_api import Browser, Page, sync_playwright


ASSET_ROOT = Path(__file__).resolve().parents[1]
TOKEN_A = "synthetic-local-token-a"
TOKEN_B = "synthetic-local-token-b"
WORKSPACE_A = "workspace-synthetic-a"
WORKSPACE_A2 = "workspace-synthetic-a2"
WORKSPACE_B = "workspace-synthetic-b"
CHANNEL_A1 = "channel-synthetic-a1"
CHANNEL_A2 = "channel-synthetic-a2"
CHANNEL_A2_WORKSPACE = "channel-synthetic-a2-workspace"
CHANNEL_B1 = "channel-synthetic-b1"
REPLY_ID = "message-synthetic-reply"

CONTENT_SECURITY_POLICY = (
    "default-src 'self'; script-src 'self'; style-src 'self'; connect-src 'self'; "
    "img-src 'self'; font-src 'self'; media-src 'none'; object-src 'none'; "
    "frame-src 'none'; worker-src 'none'; manifest-src 'none'; base-uri 'none'; "
    "form-action 'self'; frame-ancestors 'none'"
)


def synthetic_message(
    message_id: str,
    workspace_id: str,
    channel_id: str,
    text: str,
    *,
    files: list[dict[str, object]] | None = None,
    stored_reply_count: int = 0,
    thread_ts: str | None = None,
) -> dict[str, object]:
    return {
        "id": message_id,
        "workspace_id": workspace_id,
        "channel_id": channel_id,
        "source": {
            "team_id": "T_SYNTHETIC",
            "channel_id": f"C_{channel_id}",
            "ts": "1700000000.123456",
            "thread_ts": thread_ts,
        },
        "author": {"slack_user_id": "U_SYNTHETIC", "display_name": "合成テスト利用者"},
        "body": {"text": text, "format": "slack_mrkdwn"},
        "thread": {"parent_missing": thread_ts is not None, "stored_reply_count": stored_reply_count},
        "files": files or [],
        "state": "visible",
        "content_version": "synthetic-browser-v1",
    }


FILE_A = {
    "id": "file-synthetic-a1",
    "name": "unsafe.html",
    "mime_type": "text/html",
    "size": 44,
    "state": "ready",
}

MESSAGE_A1 = synthetic_message(
    "message-synthetic-a1",
    WORKSPACE_A,
    CHANNEL_A1,
    "Synthetic A1 timeline body",
    files=[FILE_A],
    stored_reply_count=2,
)
MESSAGE_A2 = synthetic_message("message-synthetic-a2", WORKSPACE_A, CHANNEL_A2, "Synthetic A2 channel body")
MESSAGE_A2_WORKSPACE = synthetic_message(
    "message-synthetic-a2-workspace",
    WORKSPACE_A2,
    CHANNEL_A2_WORKSPACE,
    "Synthetic A2 workspace body",
)
MESSAGE_B = synthetic_message("message-synthetic-b1", WORKSPACE_B, CHANNEL_B1, "Synthetic B workspace body")
SEARCH_REPLY = synthetic_message(
    REPLY_ID,
    WORKSPACE_A,
    CHANNEL_A1,
    "Synthetic reply returned by search",
    stored_reply_count=2,
    thread_ts="1700000000.000001",
)


class MockState:
    def __init__(self) -> None:
        self.lock = threading.Lock()
        self.reset()

    def reset(self) -> None:
        with self.lock:
            self.requests: list[dict[str, object]] = []
            self.hold_next_channels = False
            self.channels_arrived = threading.Event()
            self.release_channels = threading.Event()
            self.hold_next_timeline = False
            self.timeline_arrived = threading.Event()
            self.release_timeline = threading.Event()
            self.hold_next_file = False
            self.file_arrived = threading.Event()
            self.release_file = threading.Event()
            self.stale_thread_page = False
            self.status_override: int | None = None

    def record(self, request: dict[str, object]) -> None:
        with self.lock:
            self.requests.append(request)

    def records(self, method: str | None = None, path: str | None = None) -> list[dict[str, object]]:
        with self.lock:
            result = list(self.requests)
        return [
            item
            for item in result
            if (method is None or item["method"] == method)
            and (path is None or item["path"] == path)
        ]

    def consume_flag(self, name: str) -> bool:
        with self.lock:
            value = bool(getattr(self, name))
            if value:
                setattr(self, name, False)
            return value

    def take_status_override(self) -> int | None:
        with self.lock:
            result = self.status_override
            self.status_override = None
            return result


class MockHandler(BaseHTTPRequestHandler):
    server: ThreadingHTTPServer

    def log_message(self, _format: str, *_args: object) -> None:
        # Avoid writing request paths, bodies, or authorization metadata to logs.
        return

    def _profile(self) -> str | None:
        bearer = self.headers.get("Authorization", "")
        if bearer == f"Bearer {TOKEN_A}":
            return "A"
        if bearer == f"Bearer {TOKEN_B}":
            return "B"
        return None

    def _record(self, path: str, query: dict[str, list[str]], body: object = None) -> str | None:
        profile = self._profile()
        self.server.mock_state.record(
            {
                "method": self.command,
                "path": path,
                "query": query,
                "body": body,
                "profile": profile,
            }
        )
        return profile

    def _send(
        self,
        status: int,
        body: bytes = b"",
        content_type: str = "application/json; charset=utf-8",
        extra_headers: dict[str, str] | None = None,
    ) -> None:
        self.send_response(status)
        self.send_header("Content-Type", content_type)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("Cache-Control", "no-store")
        self.send_header("Pragma", "no-cache")
        self.send_header("X-Content-Type-Options", "nosniff")
        self.send_header("Content-Security-Policy", CONTENT_SECURITY_POLICY)
        self.send_header("Referrer-Policy", "no-referrer")
        self.send_header("Cross-Origin-Resource-Policy", "same-origin")
        for name, value in (extra_headers or {}).items():
            self.send_header(name, value)
        self.end_headers()
        if body:
            try:
                self.wfile.write(body)
            except (BrokenPipeError, ConnectionResetError):
                # A deliberately delayed response can be cancelled by a session switch.
                pass

    def _json(self, status: int, value: object) -> None:
        self._send(status, json.dumps(value, ensure_ascii=False).encode("utf-8"))

    def _error(self, status: int, code: str = "mock_error") -> None:
        self._json(
            status,
            {"error": {"code": code, "message": "SENTINEL_UNTRUSTED_ERROR_BODY", "request_id": "synthetic"}},
        )

    def _asset(self, name: str) -> None:
        paths = {
            "/": (ASSET_ROOT / "index.html", "text/html; charset=utf-8"),
            "/app.js": (ASSET_ROOT / "app.js", "application/javascript; charset=utf-8"),
            "/style.css": (ASSET_ROOT / "style.css", "text/css; charset=utf-8"),
        }
        path, content_type = paths[name]
        self._send(200, path.read_bytes(), content_type)

    def do_GET(self) -> None:
        parsed = urlsplit(self.path)
        path = parsed.path
        query = parse_qs(parsed.query, keep_blank_values=True)

        if path in {"/", "/app.js", "/style.css"}:
            self._asset(path)
            return
        if path == "/favicon.ico":
            self._send(204, b"", "image/x-icon")
            return

        profile = self._record(path, query)
        if profile is None:
            self._error(401, "authentication_required")
            return

        state: MockState = self.server.mock_state
        if path == "/api/v1/me":
            workspaces = (
                [
                    {"id": WORKSPACE_A, "display_name": "Synthetic workspace A"},
                    {"id": WORKSPACE_A2, "display_name": "Synthetic workspace A2"},
                ]
                if profile == "A"
                else [{"id": WORKSPACE_B, "display_name": "Synthetic workspace B"}]
            )
            self._json(200, {"id": f"principal-{profile}", "display_name": f"Synthetic {profile}", "workspaces": workspaces})
            return

        if path.endswith("/status"):
            override = state.take_status_override()
            if override:
                self._error(override, "status_override")
                return
            self._json(
                200,
                {
                    "channel_count": 2 if profile == "A" else 1,
                    "message_count": 3,
                    "pending_jobs": 0,
                    "semantic_ready": False,
                    "mode": "literal",
                },
            )
            return

        if path.endswith("/channels"):
            if state.consume_flag("hold_next_channels"):
                state.channels_arrived.set()
                state.release_channels.wait(10)
            workspace_id = path.split("/")[4]
            if workspace_id == WORKSPACE_A:
                items = [
                    {"id": CHANNEL_A1, "name": "alpha", "kind": "public"},
                    {"id": CHANNEL_A2, "name": "beta", "kind": "public"},
                ]
            elif workspace_id == WORKSPACE_A2:
                items = [{"id": CHANNEL_A2_WORKSPACE, "name": "gamma", "kind": "public"}]
            else:
                items = [{"id": CHANNEL_B1, "name": "bravo", "kind": "public"}]
            self._json(200, {"items": items, "next_cursor": None})
            return

        if "/channels/" in path and path.endswith("/messages"):
            if state.consume_flag("hold_next_timeline") and profile == "A":
                state.timeline_arrived.set()
                state.release_timeline.wait(10)
            if query.get("cursor") == ["synthetic-stale-timeline-cursor"]:
                self._error(409, "cursor_stale")
                return
            if CHANNEL_A1 in path:
                message = MESSAGE_A1
                next_cursor = "synthetic-stale-timeline-cursor"
            elif CHANNEL_A2_WORKSPACE in path:
                message = MESSAGE_A2_WORKSPACE
                next_cursor = None
            elif CHANNEL_A2 in path:
                message = MESSAGE_A2
                next_cursor = None
            elif CHANNEL_B1 in path:
                message = MESSAGE_B
                next_cursor = None
            else:
                message = MESSAGE_A2
                next_cursor = None
            self._json(200, {"items": [message], "next_cursor": next_cursor})
            return

        if "/messages/" in path and path.endswith("/thread"):
            if query.get("cursor") == ["synthetic-stale-thread-cursor"]:
                self._error(409, "cursor_stale")
                return
            if query.get("cursor") == ["synthetic-reply-cursor"]:
                self._json(
                    200,
                    {
                        "parent": None,
                        "parent_missing": True,
                        "replies": {
                            "items": [
                                synthetic_message(
                                    "message-synthetic-reply-2",
                                    WORKSPACE_A,
                                    CHANNEL_A1,
                                    "Synthetic second reply page",
                                    thread_ts="1700000000.000001",
                                )
                            ],
                            "next_cursor": None,
                        },
                    },
                )
                return
            next_cursor = (
                "synthetic-stale-thread-cursor"
                if state.consume_flag("stale_thread_page")
                else "synthetic-reply-cursor"
            )
            self._json(
                200,
                {
                    "parent": None,
                    "parent_missing": True,
                    "replies": {"items": [SEARCH_REPLY], "next_cursor": next_cursor},
                },
            )
            return

        if "/files/" in path and path.endswith("/content"):
            if state.consume_flag("hold_next_file"):
                state.file_arrived.set()
                state.release_file.wait(10)
            # The UI must never preview this hostile MIME/body; production API
            # already forces application/octet-stream before the browser sees it.
            self._send(
                200,
                b"<script>window.__hostileInlineExecuted = true</script>",
                "text/html; charset=utf-8",
                {"Content-Disposition": "inline; filename=\"unsafe.html\""},
            )
            return

        self._error(404, "resource_not_found")

    def do_POST(self) -> None:
        parsed = urlsplit(self.path)
        path = parsed.path
        query = parse_qs(parsed.query, keep_blank_values=True)
        length = int(self.headers.get("Content-Length", "0"))
        raw_body = self.rfile.read(length)
        try:
            body = json.loads(raw_body) if raw_body else None
        except json.JSONDecodeError:
            self._error(400, "invalid_query")
            return

        profile = self._record(path, query, body)
        if profile is None:
            self._error(401, "authentication_required")
            return
        if not path.endswith("/search"):
            self._error(404, "resource_not_found")
            return
        if body.get("cursor") == "synthetic-stale-search-cursor":
            self._error(409, "cursor_stale")
            return
        if body.get("query") == "search-404":
            self._error(404, "resource_not_found")
            return
        if body.get("mode") == "semantic":
            self._error(503, "semantic_unavailable")
            return
        if body.get("query") == "search-xss":
            result = synthetic_message(
                "message-synthetic-xss",
                WORKSPACE_A,
                CHANNEL_A1,
                '<img src="https://external.invalid/track" onerror="window.__hostileInlineExecuted=true">',
            )
        else:
            result = SEARCH_REPLY
        self._json(
            200,
            {
                "items": [{"message": result, "score": None}],
                "next_cursor": "synthetic-stale-search-cursor" if body.get("query") == "search-reply" else None,
                "executed_modes": ["literal"],
                "partial": False,
            },
        )


class MockServer(ThreadingHTTPServer):
    daemon_threads = True
    allow_reuse_address = True

    def __init__(self) -> None:
        super().__init__(("127.0.0.1", 0), MockHandler)
        self.mock_state = MockState()


class DevUiBrowserMockTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls) -> None:
        cls.server = MockServer()
        cls.server_thread = threading.Thread(target=cls.server.serve_forever, daemon=True)
        cls.server_thread.start()
        cls.origin = f"http://127.0.0.1:{cls.server.server_address[1]}"
        cls.playwright = sync_playwright().start()
        cls.browser: Browser = cls.playwright.chromium.launch(channel="chrome", headless=True)

    @classmethod
    def tearDownClass(cls) -> None:
        cls.browser.close()
        cls.playwright.stop()
        cls.server.shutdown()
        cls.server.server_close()
        cls.server_thread.join(timeout=5)

    def setUp(self) -> None:
        self.server.mock_state.reset()
        self.page: Page = self.browser.new_page(viewport={"width": 1440, "height": 1000}, accept_downloads=True)
        self.page.set_default_timeout(7_000)
        self.page.set_default_navigation_timeout(10_000)
        self.page.add_init_script(
            """
            window.__createdBlobUrls = [];
            window.__createdBlobTypes = [];
            window.__revokedBlobUrls = [];
            window.__hostileInlineExecuted = false;
            const originalCreateObjectURL = URL.createObjectURL.bind(URL);
            const originalRevokeObjectURL = URL.revokeObjectURL.bind(URL);
            URL.createObjectURL = (blob) => {
              const value = originalCreateObjectURL(blob);
              window.__createdBlobUrls.push(value);
              window.__createdBlobTypes.push(blob.type);
              return value;
            };
            URL.revokeObjectURL = (value) => {
              window.__revokedBlobUrls.push(value);
              return originalRevokeObjectURL(value);
            };
            """
        )
        self.page.goto(self.origin + "/", wait_until="load")

    def tearDown(self) -> None:
        self.server.mock_state.release_channels.set()
        self.server.mock_state.release_timeline.set()
        self.server.mock_state.release_file.set()
        self.page.close()

    def upload_token(self, profile: str, token: str) -> None:
        self.page.locator("#profileSelect").select_option(profile)
        self.page.locator("#tokenFile").set_input_files(
            {"name": f"synthetic-{profile}.token", "mimeType": "text/plain", "buffer": token.encode("ascii")}
        )

    def wait_for_profile(self, profile: str, first_message: str) -> None:
        self.page.wait_for_function(
            "(profile) => document.querySelector('#authStatus').textContent.includes(`利用者 ${profile} として認証済み`)",
            arg=profile.upper(),
        )
        self.page.get_by_text(first_message, exact=True).wait_for()

    def load_profile_a(self) -> None:
        self.upload_token("a", TOKEN_A)
        self.wait_for_profile("a", "Synthetic A1 timeline body")

    def submit_search(self, query: str, mode: str = "literal") -> None:
        self.page.locator("#searchFilters").evaluate("node => { node.open = true; }")
        self.page.locator("#searchQuery").fill(query)
        self.page.locator("#searchMode").select_option(mode)
        self.page.get_by_role("button", name="検索する").click()

    def test_csp_assets_run_and_delayed_channel_load_survives_search(self) -> None:
        response = self.page.goto(self.origin + "/", wait_until="networkidle")
        self.assertIsNotNone(response)
        assert response is not None
        self.assertIn("default-src 'self'", response.headers.get("content-security-policy", ""))
        self.assertEqual(
            self.page.evaluate("getComputedStyle(document.body).backgroundColor"),
            "rgb(247, 246, 248)",
        )

        state = self.server.mock_state
        state.hold_next_channels = True
        self.upload_token("a", TOKEN_A)
        self.assertTrue(state.channels_arrived.wait(5), "workspace channel request should be held")

        # A workspace-wide search is valid while its channel list is pending.
        # It must not invalidate the channel-list request or leave its spinner stuck.
        self.submit_search("search-reply")
        self.page.get_by_text("Synthetic reply returned by search", exact=True).wait_for()
        state.release_channels.set()
        self.page.get_by_role("button", name="alpha").wait_for()
        self.page.get_by_text("Synthetic A1 timeline body", exact=True).wait_for()
        self.assertEqual(self.page.locator("#channelStatus").inner_text(), "")
        self.assertFalse(self.page.locator("#moreChannels").is_disabled())

    def test_mobile_panels_are_hidden_and_keyboard_focus_is_visible(self) -> None:
        self.page.set_viewport_size({"width": 390, "height": 844})
        self.page.keyboard.press("Tab")
        self.assertTrue(self.page.evaluate("document.activeElement.classList.contains('skip-link')"))
        self.assertNotEqual(
            self.page.evaluate("getComputedStyle(document.activeElement).outlineStyle"),
            "none",
        )
        columns = self.page.evaluate(
            "getComputedStyle(document.querySelector('.app-grid')).gridTemplateColumns.trim().split(/\\s+/).length"
        )
        self.assertEqual(columns, 1)
        self.assertTrue(self.page.locator("#navigationPane").is_hidden())
        self.assertTrue(self.page.locator("#detailPane").is_hidden())
        self.assertTrue(self.page.evaluate("document.querySelector('#navigationPane').inert"))

    def test_a_b_switch_discards_delayed_principal_response(self) -> None:
        self.load_profile_a()
        self.upload_token("b", TOKEN_B)
        self.wait_for_profile("b", "Synthetic B workspace body")
        visible_text = self.page.locator("body").inner_text()
        self.assertNotIn(TOKEN_A, visible_text)
        self.assertNotIn(TOKEN_B, visible_text)
        self.assertNotIn(TOKEN_A, self.page.url)
        self.assertNotIn(TOKEN_B, self.page.url)
        self.assertEqual(self.page.evaluate("Object.keys(localStorage)"), [])
        self.assertEqual(self.page.evaluate("Object.keys(sessionStorage)"), [])
        self.page.locator("#profileSelect").select_option("a")
        self.wait_for_profile("a", "Synthetic A1 timeline body")

        state = self.server.mock_state
        state.hold_next_timeline = True
        self.page.get_by_role("button", name="先頭から再読込").click()
        self.assertTrue(state.timeline_arrived.wait(5), "A timeline response should be held")

        self.page.locator("#profileSelect").select_option("b")
        self.page.get_by_text("Synthetic B workspace body", exact=True).wait_for()
        state.release_timeline.set()
        self.page.wait_for_timeout(150)
        self.assertIn("Synthetic B workspace body", self.page.locator("#messageList").inner_text())
        self.assertNotIn("Synthetic A1 timeline body", self.page.locator("body").inner_text())

    def test_workspace_switch_discards_delayed_old_timeline(self) -> None:
        self.load_profile_a()
        state = self.server.mock_state
        state.hold_next_timeline = True
        self.page.get_by_role("button", name="先頭から再読込").click()
        self.assertTrue(state.timeline_arrived.wait(5), "A1 timeline response should be held")

        self.page.get_by_role("button", name="Synthetic workspace A2").click()
        self.page.get_by_text("Synthetic A2 workspace body", exact=True).wait_for()
        state.release_timeline.set()
        self.page.wait_for_timeout(150)
        self.assertIn("Synthetic A2 workspace body", self.page.locator("#messageList").inner_text())
        self.assertNotIn("Synthetic A1 timeline body", self.page.locator("body").inner_text())

    def test_channel_switch_discards_delayed_old_timeline(self) -> None:
        self.load_profile_a()
        state = self.server.mock_state
        state.hold_next_timeline = True
        self.page.get_by_role("button", name="先頭から再読込").click()
        self.assertTrue(state.timeline_arrived.wait(5), "alpha timeline response should be held")

        self.page.get_by_role("button", name="beta").click()
        self.page.get_by_text("Synthetic A2 channel body", exact=True).wait_for()
        state.release_timeline.set()
        self.page.wait_for_timeout(150)
        self.assertIn("Synthetic A2 channel body", self.page.locator("#messageList").inner_text())
        self.assertNotIn("Synthetic A1 timeline body", self.page.locator("body").inner_text())

    def test_invalid_token_replaces_old_token_and_logout_clears_both_profiles(self) -> None:
        self.load_profile_a()
        state = self.server.mock_state
        me_count = len(state.records("GET", "/api/v1/me"))
        self.page.locator("#tokenFile").set_input_files(
            {"name": "invalid.token", "mimeType": "text/plain", "buffer": f"{TOKEN_A}\n".encode("ascii")}
        )
        self.page.get_by_text("空白・改行のない ASCII token", exact=False).wait_for()
        visible_text = self.page.locator("body").inner_text()
        self.assertNotIn("Synthetic A1 timeline body", visible_text)
        self.assertNotIn(TOKEN_A, visible_text)
        self.assertEqual(self.page.locator("#tokenFile").input_value(), "")
        self.page.locator("#profileSelect").select_option("b")
        self.page.locator("#profileSelect").select_option("a")
        self.page.wait_for_timeout(100)
        self.assertEqual(len(state.records("GET", "/api/v1/me")), me_count)

        # Load both test principals, then explicitly end the whole in-memory session set.
        self.page.locator("#tokenFile").set_input_files(
            {"name": "synthetic-a.token", "mimeType": "text/plain", "buffer": TOKEN_A.encode("ascii")}
        )
        self.wait_for_profile("a", "Synthetic A1 timeline body")
        self.upload_token("b", TOKEN_B)
        self.wait_for_profile("b", "Synthetic B workspace body")
        self.page.locator("#searchQuery").fill("not retained after logout")
        self.page.get_by_role("button", name="全tokenを解除").click()
        self.assertEqual(self.page.locator("#searchQuery").input_value(), "")
        self.assertNotIn("Synthetic B workspace body", self.page.locator("body").inner_text())
        after_logout_me_count = len(state.records("GET", "/api/v1/me"))
        self.page.locator("#profileSelect").select_option("a")
        self.page.locator("#profileSelect").select_option("b")
        self.page.wait_for_timeout(100)
        self.assertEqual(len(state.records("GET", "/api/v1/me")), after_logout_me_count)
        self.assertTrue(self.page.locator("#clearToken").is_disabled())

    def test_period_search_thread_from_reply_cursor_stale_and_static_errors(self) -> None:
        self.load_profile_a()
        self.page.locator("#searchFilters summary").click()
        start_local = "2026-09-27T09:00"
        end_local = "2026-09-27T10:15"
        expected_from = self.page.evaluate("(value) => new Date(value).toISOString()", start_local)
        expected_to = self.page.evaluate("(value) => new Date(value).toISOString()", end_local)
        self.page.locator("#searchQuery").fill("search-reply")
        self.page.locator("#fromTime").fill(start_local)
        self.page.locator("#toTime").fill(end_local)
        self.page.get_by_role("button", name="検索する").click()
        self.page.get_by_text("Synthetic reply returned by search", exact=True).wait_for()

        state = self.server.mock_state
        searches = state.records("POST", f"/api/v1/workspaces/{WORKSPACE_A}/search")
        self.assertEqual(len(searches), 1)
        request = searches[0]
        self.assertEqual(request["body"]["query"], "search-reply")
        self.assertEqual(request["body"]["from"], expected_from)
        self.assertEqual(request["body"]["to"], expected_to)
        self.assertEqual(request["query"], {}, "search terms must not be placed in the URL")
        self.assertEqual(request["profile"], "A")
        self.assertIn("終了時刻は含まない", self.page.locator("fieldset.date-filter").inner_text())
        for recorded in state.records():
            self.assertNotIn(TOKEN_A, recorded["path"])
            self.assertNotIn(TOKEN_A, str(recorded["query"]))

        self.page.get_by_role("button", name=re.compile("スレッドを見る")).click()
        self.page.get_by_text("親投稿は保存されていません。認可済みの返信を表示しています。", exact=True).wait_for()
        self.page.locator("#threadView").get_by_text("Synthetic reply returned by search", exact=True).wait_for()
        self.page.get_by_role("button", name="次の返信を読み込む").click()
        self.page.get_by_text("Synthetic second reply page", exact=True).wait_for()
        thread_requests = [item for item in state.records("GET") if item["path"].endswith(f"/{REPLY_ID}/thread")]
        self.assertEqual(len(thread_requests), 2)
        self.assertEqual(thread_requests[1]["query"].get("cursor"), ["synthetic-reply-cursor"])

        state.stale_thread_page = True
        self.page.get_by_role("button", name=re.compile("スレッドを見る")).click()
        self.page.get_by_role("button", name="次の返信を読み込む").wait_for()
        self.page.get_by_role("button", name="次の返信を読み込む").click()
        self.page.get_by_text(
            "返信のページ情報が古くなりました。中央の「スレッドを見る」から読み直してください。",
            exact=True,
        ).wait_for()
        self.assertTrue(self.page.locator("#moreReplies").is_hidden())
        self.page.get_by_role("button", name=re.compile("スレッドを見る")).click()
        self.page.get_by_text("親投稿は保存されていません。認可済みの返信を表示しています。", exact=True).wait_for()

        # Literal cursor expiration can be recovered by the existing first-page refresh action.
        self.page.locator("#searchMode").select_option("literal")
        self.page.get_by_role("button", name="先頭から再読込").click()
        self.page.get_by_role("button", name="次の検索結果").wait_for()
        self.page.get_by_role("button", name="次の検索結果").click()
        self.page.get_by_text("ページ情報が古くなりました。先頭から読み直してください。", exact=True).wait_for()
        self.page.get_by_role("button", name="先頭から再読込").click()
        self.page.get_by_text("文字列検索", exact=False).wait_for()
        self.assertFalse(self.page.evaluate("window.__hostileInlineExecuted"))

        # 404 and 503 bodies are never surfaced; semantic 503 has a static Japanese message.
        self.submit_search("search-404")
        self.page.get_by_text("対象は存在しないか、現在の利用者には表示できません。", exact=True).wait_for()
        self.submit_search("semantic-down", mode="semantic")
        self.page.get_by_text("意味検索は現在利用できません。文字列検索を試してください。", exact=True).wait_for()
        body_text = self.page.locator("body").inner_text()
        self.assertNotIn("SENTINEL_UNTRUSTED_ERROR_BODY", body_text)

        state.status_override = 401
        self.page.get_by_role("button", name="アーカイブ状態を更新").click()
        self.page.get_by_text("認証に失敗しました。選択中の利用者の token ファイルを読み込み直してください。", exact=True).wait_for()
        self.assertNotIn("SENTINEL_UNTRUSTED_ERROR_BODY", self.page.locator("body").inner_text())
        self.assertNotIn("Synthetic reply returned by search", self.page.locator("body").inner_text())
        self.assertEqual(self.page.locator("#tokenFile").input_value(), "")

    def test_xss_is_literal_text_and_stale_attachment_does_not_create_blob(self) -> None:
        self.load_profile_a()
        self.submit_search("search-xss")
        xss_text = '<img src="https://external.invalid/track" onerror="window.__hostileInlineExecuted=true">'
        self.page.get_by_text(xss_text, exact=True).wait_for()
        self.assertEqual(self.page.locator("img, iframe, object").count(), 0)
        self.assertFalse(self.page.evaluate("window.__hostileInlineExecuted"))
        requested_hosts = self.page.evaluate("performance.getEntriesByType('resource').map((entry) => new URL(entry.name).host)")
        self.assertTrue(all(host == urlsplit(self.origin).netloc for host in requested_hosts))

        # Return to the timeline, start a file request, then change channel while
        # its same-principal response is pending. The detached message must not
        # acquire a late Blob URL or a download link.
        self.page.get_by_role("button", name="alpha").click()
        self.page.get_by_text("Synthetic A1 timeline body", exact=True).wait_for()
        state = self.server.mock_state
        state.hold_next_file = True
        self.page.get_by_role("button", name="添付ファイルを認証付きで取得して保存").click()
        self.assertTrue(state.file_arrived.wait(5), "attachment fetch should be held")
        self.page.get_by_role("button", name="beta").click()
        self.page.get_by_text("Synthetic A2 channel body", exact=True).wait_for()
        state.release_file.set()
        self.page.wait_for_timeout(150)
        self.assertEqual(self.page.evaluate("window.__createdBlobUrls.length"), 0)
        self.assertEqual(self.page.locator("a[download]").count(), 0)

        # A current-view download is still authenticated, forced to a download,
        # and its object URL is revoked when all in-memory sessions are cleared.
        self.page.get_by_role("button", name="alpha").click()
        self.page.get_by_text("Synthetic A1 timeline body", exact=True).wait_for()
        self.page.get_by_role("button", name="添付ファイルを認証付きで取得して保存").click()
        download_link = self.page.get_by_role("link", name="取得済み添付ファイルを保存")
        download_link.wait_for()
        self.assertEqual(self.page.evaluate("window.__createdBlobUrls.length"), 1)
        self.assertEqual(self.page.evaluate("window.__createdBlobTypes[0]"), "application/octet-stream")
        self.assertEqual(download_link.get_attribute("download"), "unsafe.html")
        with self.page.expect_download() as download_info:
            download_link.click()
        download = download_info.value
        self.assertEqual(download.suggested_filename, "unsafe.html")
        download.cancel()

        object_url = self.page.evaluate("window.__createdBlobUrls[0]")
        self.page.get_by_role("button", name="全tokenを解除").click()
        self.assertIn(object_url, self.page.evaluate("window.__revokedBlobUrls"))
        self.assertEqual(self.page.locator("a[download]").count(), 0)


if __name__ == "__main__":
    unittest.main(verbosity=2)
