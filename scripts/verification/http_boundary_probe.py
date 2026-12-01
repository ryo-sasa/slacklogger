#!/usr/bin/env python3
"""Probe the API's bounded HTTP/1.1 error boundary on loopback only.

The probe intentionally uses three short-lived TCP connections.  Each
connection receives one request, verifies a safe JSON error envelope and the
matching correlation header, then attempts a second request on that same
socket.  The second request must not be processed after ``Connection: close``.

This is a D0 verification helper.  It uses only numeric ``127.0.0.1`` and the
API ports 8080/8081, ignores proxy settings by using sockets directly, reads
one validated off-repository 0600 token file, and prints fixed summaries only.
It never prints request bodies, response bodies, bearer tokens, or exception
details.
"""

from __future__ import annotations

import argparse
import json
import socket
import stat
import time
import uuid
from pathlib import Path
from typing import Any


HOST = "127.0.0.1"
ALLOWED_PORTS = (8080, 8081)
DEFAULT_PORT = 8080
DEFAULT_TOKEN_FILE = Path("/srv/slacklogger/dev/secrets/principal-a.token")
WORKSPACE_A = "11111111-1111-4111-8111-111111111111"
SEARCH_PATH = f"/api/v1/workspaces/{WORKSPACE_A}/search"
MAX_CONNECTIONS = 3
MAX_WALL_SECONDS = 29.0
CONNECT_TIMEOUT_SECONDS = 3.0
IO_TIMEOUT_SECONDS = 3.0
SLOW_RESPONSE_TIMEOUT_SECONDS = 18.0
FOLLOWUP_TIMEOUT_SECONDS = 2.0
MAX_TOKEN_BYTES = 4096
MAX_HEADER_BYTES = 64 * 1024
MAX_RESPONSE_BYTES = 64 * 1024
REQUEST_TOO_LARGE = 1_048_577
REQUEST_TIMEOUT_BODY_LENGTH = 2
BODY_MARKER = b'{' + b'"query":"boundary-probe-body"}'
FOLLOWUP = (
    b"GET /internal/health/live HTTP/1.1\r\n"
    b"Host: 127.0.0.1\r\n"
    b"Accept: application/json\r\n"
    b"\r\n"
)


class ProbeError(RuntimeError):
    """A fixed, non-sensitive probe failure."""


SAFE_FAILURE_CODES = {
    "token_file_invalid",
    "token_invalid",
    "port_invalid",
    "time_limit",
    "connect_failed",
    "request_write_failed",
    "response_timeout",
    "response_read_failed",
    "response_incomplete",
    "response_headers_too_large",
    "response_invalid",
    "response_length_invalid",
    "error_boundary_invalid",
    "error_json_invalid",
    "request_id_invalid",
    "request_id_mismatch",
    "response_secret_echo",
    "followup_write_timeout",
    "followup_processed_or_open",
    "connection_budget_exhausted",
}


def read_token(path: Path, repository_root: Path) -> str:
    """Read a bearer token only from an exact-0600 regular file off-repo."""

    if not path.is_absolute():
        raise ProbeError("token_file_invalid")
    try:
        metadata = path.lstat()
        if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
            raise ProbeError("token_file_invalid")
        if stat.S_IMODE(metadata.st_mode) != 0o600:
            raise ProbeError("token_file_invalid")
        resolved = path.resolve(strict=False)
        if resolved == repository_root or repository_root in resolved.parents:
            raise ProbeError("token_file_invalid")
        with path.open("rb") as stream:
            raw = stream.read(MAX_TOKEN_BYTES + 1)
    except (OSError, RuntimeError):
        raise ProbeError("token_file_invalid") from None

    if raw.endswith(b"\n"):
        raw = raw[:-1]
        if raw.endswith(b"\r"):
            raw = raw[:-1]
    if not raw or len(raw) > MAX_TOKEN_BYTES:
        raise ProbeError("token_invalid")
    try:
        token = raw.decode("ascii")
    except UnicodeDecodeError:
        raise ProbeError("token_invalid") from None
    if any(character.isspace() for character in token):
        raise ProbeError("token_invalid")
    return token


def _remaining(deadline: float, maximum: float = IO_TIMEOUT_SECONDS) -> float:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise ProbeError("time_limit")
    return min(remaining, maximum)


def _request_bytes(
    method: str,
    path: str,
    headers: dict[str, str],
    body: bytes | None = None,
) -> bytes:
    lines = [f"{method} {path} HTTP/1.1", "Host: 127.0.0.1"]
    lines.extend(f"{name}: {value}" for name, value in headers.items())
    return ("\r\n".join(lines) + "\r\n\r\n").encode("ascii") + (body or b"")


def _recv_until(
    sock: socket.socket,
    delimiter: bytes,
    deadline: float,
    maximum_timeout: float,
) -> bytes:
    data = bytearray()
    while delimiter not in data:
        sock.settimeout(_remaining(deadline, maximum_timeout))
        try:
            chunk = sock.recv(4096)
        except socket.timeout:
            raise ProbeError("response_timeout") from None
        except OSError:
            raise ProbeError("response_read_failed") from None
        if not chunk:
            raise ProbeError("response_incomplete")
        data.extend(chunk)
        if len(data) > MAX_HEADER_BYTES:
            raise ProbeError("response_headers_too_large")
    return bytes(data)


def _read_response(
    sock: socket.socket,
    deadline: float,
    maximum_timeout: float = IO_TIMEOUT_SECONDS,
) -> tuple[int, dict[str, str], bytes]:
    raw = _recv_until(sock, b"\r\n\r\n", deadline, maximum_timeout)
    head, body = raw.split(b"\r\n\r\n", 1)
    try:
        lines = head.decode("ascii").split("\r\n")
        status_parts = lines[0].split(" ", 2)
        if len(status_parts) < 2:
            raise ValueError
        status = int(status_parts[1], 10)
        headers: dict[str, str] = {}
        for line in lines[1:]:
            name, value = line.split(":", 1)
            key = name.strip().lower()
            if key in headers:
                raise ValueError
            headers[key] = value.strip()
        content_length = int(headers.get("content-length", "-1"), 10)
    except (ValueError, UnicodeError):
        raise ProbeError("response_invalid") from None
    if content_length < 0 or content_length > MAX_RESPONSE_BYTES:
        raise ProbeError("response_length_invalid")
    while len(body) < content_length:
        sock.settimeout(_remaining(deadline, maximum_timeout))
        try:
            chunk = sock.recv(min(4096, content_length - len(body)))
        except socket.timeout:
            raise ProbeError("response_timeout") from None
        except OSError:
            raise ProbeError("response_read_failed") from None
        if not chunk:
            raise ProbeError("response_incomplete")
        body += chunk
    return status, headers, body[:content_length]


def _assert_safe_error(
    response: tuple[int, dict[str, str], bytes],
    *,
    expected_status: int,
    expected_code: str,
    token: str,
) -> None:
    status, headers, body = response
    if (
        status != expected_status
        or headers.get("connection", "").lower() != "close"
        or not headers.get("content-type", "").lower().startswith("application/json")
    ):
        raise ProbeError("error_boundary_invalid")
    try:
        payload: Any = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError, RecursionError):
        raise ProbeError("error_json_invalid") from None
    if not isinstance(payload, dict) or set(payload) != {"error"}:
        raise ProbeError("error_json_invalid")
    error = payload.get("error")
    if not isinstance(error, dict) or set(error) != {"code", "message", "request_id"}:
        raise ProbeError("error_json_invalid")
    if error.get("code") != expected_code or not isinstance(error.get("message"), str):
        raise ProbeError("error_json_invalid")
    request_id = error.get("request_id")
    if not isinstance(request_id, str):
        raise ProbeError("request_id_invalid")
    try:
        uuid.UUID(request_id)
    except (ValueError, AttributeError):
        raise ProbeError("request_id_invalid") from None
    if headers.get("x-request-id") != request_id:
        raise ProbeError("request_id_mismatch")
    header_bytes = "\x00".join(headers.values()).encode("utf-8")
    for secret in (token.encode("ascii"), BODY_MARKER):
        if secret in header_bytes:
            raise ProbeError("response_secret_echo")
        if secret in body:
            raise ProbeError("response_secret_echo")


def _assert_socket_closed(sock: socket.socket, deadline: float) -> None:
    """A response with Connection: close must reject a later same-socket request."""

    try:
        sock.settimeout(_remaining(deadline, FOLLOWUP_TIMEOUT_SECONDS))
        sock.sendall(FOLLOWUP)
    except socket.timeout:
        raise ProbeError("followup_write_timeout") from None
    except OSError:
        return
    try:
        data = sock.recv(1)
    except socket.timeout:
        raise ProbeError("followup_processed_or_open") from None
    except OSError:
        return
    if data:
        raise ProbeError("followup_processed_or_open")


class BoundaryProbe:
    def __init__(self, port: int, token: str) -> None:
        if port not in ALLOWED_PORTS:
            raise ProbeError("port_invalid")
        self.port = port
        self.token = token
        self.deadline = time.monotonic() + MAX_WALL_SECONDS
        self.connections = 0

    def _connect(self) -> socket.socket:
        if self.connections >= MAX_CONNECTIONS:
            raise ProbeError("connection_budget_exhausted")
        self.connections += 1
        try:
            sock = socket.create_connection(
                (HOST, self.port),
                timeout=_remaining(self.deadline, CONNECT_TIMEOUT_SECONDS),
            )
            sock.settimeout(_remaining(self.deadline))
            return sock
        except (OSError, ProbeError):
            raise ProbeError("connect_failed") from None

    def _run_case(
        self,
        request: bytes,
        *,
        expected_status: int,
        expected_code: str,
        response_timeout: float = IO_TIMEOUT_SECONDS,
    ) -> None:
        sock = self._connect()
        try:
            try:
                sock.sendall(request)
            except (OSError, socket.timeout):
                raise ProbeError("request_write_failed") from None
            response = _read_response(sock, self.deadline, response_timeout)
            _assert_safe_error(
                response,
                expected_status=expected_status,
                expected_code=expected_code,
                token=self.token,
            )
            _assert_socket_closed(sock, self.deadline)
        finally:
            sock.close()

    def run_unauthenticated_unread_body(self) -> None:
        request = _request_bytes(
            "POST",
            SEARCH_PATH,
            {
                "Accept": "application/json",
                "Content-Type": "application/json",
                "Content-Length": str(len(BODY_MARKER)),
            },
            BODY_MARKER,
        )
        self._run_case(
            request,
            expected_status=401,
            expected_code="authentication_required",
        )

    def run_declared_oversize(self) -> None:
        # The body is deliberately omitted.  Content-Length is enough to
        # exercise the request limit without allocating or sending a large
        # buffer, and the valid token makes the case independent of auth order.
        request = _request_bytes(
            "POST",
            SEARCH_PATH,
            {
                "Accept": "application/json",
                "Authorization": f"Bearer {self.token}",
                "Content-Type": "application/json",
                "Content-Length": str(REQUEST_TOO_LARGE),
            },
        )
        self._run_case(
            request,
            expected_status=413,
            expected_code="request_too_large",
        )

    def run_slow_authenticated_body(self) -> None:
        # Send headers and withhold the declared two-byte body.  The API's
        # bounded request timeout must produce a safe 408 and close the socket.
        request = _request_bytes(
            "POST",
            SEARCH_PATH,
            {
                "Accept": "application/json",
                "Authorization": f"Bearer {self.token}",
                "Content-Type": "application/json",
                "Content-Length": str(REQUEST_TIMEOUT_BODY_LENGTH),
            },
        )
        self._run_case(
            request,
            expected_status=408,
            expected_code="request_timeout",
            response_timeout=SLOW_RESPONSE_TIMEOUT_SECONDS,
        )


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Probe bounded HTTP/1.1 API error handling on loopback."
    )
    parser.add_argument("--port", type=int, choices=ALLOWED_PORTS, default=DEFAULT_PORT)
    parser.add_argument("--token-file", type=Path, default=DEFAULT_TOKEN_FILE)
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    results = {"401": "not-run", "413": "not-run", "408": "not-run"}
    setup_failure = "ok"
    try:
        repository_root = Path(__file__).resolve().parents[2]
        token = read_token(args.token_file, repository_root)
        probe = BoundaryProbe(args.port, token)
        cases = (
            ("401", probe.run_unauthenticated_unread_body),
            ("413", probe.run_declared_oversize),
            ("408", probe.run_slow_authenticated_body),
        )
        for name, case in cases:
            try:
                case()
            except ProbeError as error:
                code = str(error)
                results[name] = code if code in SAFE_FAILURE_CODES else "probe_failed"
            else:
                results[name] = "ok"
    except (ProbeError, OSError, ValueError) as error:
        # Keep diagnostics fixed and free of paths, tokens, response bodies,
        # request text, and exception details.
        code = str(error)
        setup_failure = code if code in SAFE_FAILURE_CODES else "probe_failed"
        for name in results:
            if results[name] == "not-run":
                results[name] = "fail"
    print(
        "http-boundary-probe: "
        f"setup={setup_failure} 401={results['401']} "
        f"413={results['413']} 408={results['408']}"
    )
    return 0 if all(value == "ok" for value in results.values()) else 1


if __name__ == "__main__":
    raise SystemExit(main())
