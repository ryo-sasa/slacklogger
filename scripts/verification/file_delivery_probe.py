#!/usr/bin/env python3
"""Bounded loopback proof for the synthetic encrypted-file API path.

The default mode is a dry run and never reads a token or opens a socket.  The
explicit ``--run --synthetic-only`` mode uses only numeric loopback and fixed
D0 fixture identifiers.  It first discovers the random internal file UUID from
one bounded messages page, then checks one authorized binary response, an
unauthenticated request, and two cross-scope requests.  No database, object
store, Slack, AWS, proxy, redirect, or external URL is used by this probe.

Only fixed JSON metrics and fixed failure categories are printed.  Tokens,
response bodies, filenames, paths, and exception details are never printed.
"""

from __future__ import annotations

import argparse
import hashlib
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
DEFAULT_OTHER_TOKEN_FILE = Path("/srv/slacklogger/dev/secrets/principal-b.token")

# SyntheticFixture::workspace_a/workspace_b. These are the only workspace
# paths accepted by the probe. The database file UUID is deliberately not
# fixed: PgStore creates it with UUID generation during fixture seeding.
WORKSPACE_A = "11111111-1111-4111-8111-111111111111"
WORKSPACE_B = "99999999-9999-4999-8999-999999999999"
CHANNEL_A = "22222222-2222-4222-8222-222222222222"
SYNTHETIC_FILE_NAME = "synthetic-note.txt"
SYNTHETIC_FILE_SOURCE_TS = "1700000004.000001"
SYNTHETIC_FILE_SOURCE_CHANNEL = "C_SYN_A"
DISCOVERY_PATH = f"/api/v1/workspaces/{WORKSPACE_A}/channels/{CHANNEL_A}/messages?limit=100"

SYNTHETIC_CONTENT_LENGTH = 42
SYNTHETIC_CONTENT_SHA256 = "b3f14320082b9e0da13a7ef76d95f55321d144977f92e13a8b84989846c3672a"
SYNTHETIC_BODY_MARKER = b"SLACKLOGGER D0 AGE FILE FIXTURE"

MAX_CONNECTIONS = 5
MAX_WALL_SECONDS = 29.0
CONNECT_TIMEOUT_SECONDS = 3.0
IO_TIMEOUT_SECONDS = 5.0
MAX_HEADER_BYTES = 64 * 1024
MAX_RESPONSE_BYTES = 1_048_576
MAX_TOKEN_BYTES = 4096


class ProbeFailure(RuntimeError):
    """A fixed, non-sensitive probe failure category."""


SAFE_FAILURES = {
    "synthetic_only_required",
    "port_invalid",
    "token_file_invalid",
    "token_invalid",
    "time_limit",
    "connection_budget_exhausted",
    "connect_failed",
    "request_write_failed",
    "response_timeout",
    "response_read_failed",
    "response_incomplete",
    "response_headers_too_large",
    "response_invalid",
    "response_length_invalid",
    "response_body_invalid",
    "error_envelope_invalid",
    "discovery_invalid",
    "fixture_missing",
    "request_id_invalid",
    "request_id_mismatch",
    "response_secret_echo",
}


def _repository_root() -> Path:
    return Path(__file__).resolve().parents[2]


def _read_token(path: Path) -> str:
    """Read one exact-0600 off-repository ASCII token without echoing it."""

    repository = _repository_root()
    if not path.is_absolute():
        raise ProbeFailure("token_file_invalid")
    try:
        metadata = path.lstat()
        if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
            raise ProbeFailure("token_file_invalid")
        if stat.S_IMODE(metadata.st_mode) != 0o600:
            raise ProbeFailure("token_file_invalid")
        resolved = path.resolve(strict=False)
        if resolved == repository or repository in resolved.parents:
            raise ProbeFailure("token_file_invalid")
        with path.open("rb") as stream:
            raw = stream.read(MAX_TOKEN_BYTES + 1)
    except ProbeFailure:
        raise
    except (OSError, RuntimeError):
        raise ProbeFailure("token_file_invalid") from None

    if raw.endswith(b"\n"):
        raw = raw[:-1]
        if raw.endswith(b"\r"):
            raw = raw[:-1]
    if not raw or len(raw) > MAX_TOKEN_BYTES:
        raise ProbeFailure("token_invalid")
    try:
        token = raw.decode("ascii")
    except UnicodeDecodeError:
        raise ProbeFailure("token_invalid") from None
    if any(character.isspace() for character in token):
        raise ProbeFailure("token_invalid")
    return token


def _remaining(deadline: float, maximum: float) -> float:
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        raise ProbeFailure("time_limit")
    return min(remaining, maximum)


def _request_bytes(path: str, token: str | None) -> bytes:
    headers = [
        f"GET {path} HTTP/1.1",
        "Host: 127.0.0.1",
        "Accept: application/octet-stream, application/json",
        "Connection: close",
    ]
    if token is not None:
        headers.append(f"Authorization: Bearer {token}")
    return ("\r\n".join(headers) + "\r\n\r\n").encode("ascii")


def _read_response(
    sock: socket.socket, deadline: float
) -> tuple[int, dict[str, str], bytes]:
    data = bytearray()
    while b"\r\n\r\n" not in data:
        sock.settimeout(_remaining(deadline, IO_TIMEOUT_SECONDS))
        try:
            chunk = sock.recv(4096)
        except socket.timeout:
            raise ProbeFailure("response_timeout") from None
        except OSError:
            raise ProbeFailure("response_read_failed") from None
        if not chunk:
            raise ProbeFailure("response_incomplete")
        data.extend(chunk)
        if len(data) > MAX_HEADER_BYTES:
            raise ProbeFailure("response_headers_too_large")

    head, body = bytes(data).split(b"\r\n\r\n", 1)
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
            if not key or key in headers:
                raise ValueError
            headers[key] = value.strip()
        content_length = int(headers.get("content-length", "-1"), 10)
    except (ValueError, UnicodeError):
        raise ProbeFailure("response_invalid") from None

    if content_length < 0 or content_length > MAX_RESPONSE_BYTES:
        raise ProbeFailure("response_length_invalid")
    while len(body) < content_length:
        sock.settimeout(_remaining(deadline, IO_TIMEOUT_SECONDS))
        try:
            chunk = sock.recv(min(4096, content_length - len(body)))
        except socket.timeout:
            raise ProbeFailure("response_timeout") from None
        except OSError:
            raise ProbeFailure("response_read_failed") from None
        if not chunk:
            raise ProbeFailure("response_incomplete")
        body += chunk
    return status, headers, body[:content_length]


def _request(
    port: int, path: str, token: str | None, deadline: float, connection_count: list[int]
) -> tuple[int, dict[str, str], bytes]:
    if connection_count[0] >= MAX_CONNECTIONS:
        raise ProbeFailure("connection_budget_exhausted")
    connection_count[0] += 1
    try:
        sock = socket.create_connection(
            (HOST, port), timeout=_remaining(deadline, CONNECT_TIMEOUT_SECONDS)
        )
    except (OSError, ProbeFailure):
        raise ProbeFailure("connect_failed") from None
    try:
        try:
            sock.sendall(_request_bytes(path, token))
        except (OSError, UnicodeError):
            raise ProbeFailure("request_write_failed") from None
        return _read_response(sock, deadline)
    finally:
        try:
            sock.close()
        except OSError:
            pass


def _request_id(headers: dict[str, str], payload: dict[str, Any]) -> str:
    header_id = headers.get("x-request-id")
    error = payload.get("error")
    body_id = error.get("request_id") if isinstance(error, dict) else None
    if not isinstance(header_id, str) or not isinstance(body_id, str):
        raise ProbeFailure("request_id_invalid")
    try:
        uuid.UUID(header_id)
        uuid.UUID(body_id)
    except (ValueError, AttributeError):
        raise ProbeFailure("request_id_invalid") from None
    if header_id != body_id:
        raise ProbeFailure("request_id_mismatch")
    return header_id


def _validate_success_request_id(headers: dict[str, str]) -> None:
    request_id = headers.get("x-request-id")
    if not isinstance(request_id, str):
        raise ProbeFailure("request_id_invalid")
    try:
        uuid.UUID(request_id)
    except (ValueError, AttributeError):
        raise ProbeFailure("request_id_invalid") from None


def _discover_file_id(
    response: tuple[int, dict[str, str], bytes], token: str
) -> str:
    """Find the one synthetic attachment without printing the page body."""

    status, headers, body = response
    if status != 200:
        raise ProbeFailure("fixture_missing")
    if not headers.get("content-type", "").lower().startswith("application/json"):
        raise ProbeFailure("discovery_invalid")
    _validate_success_request_id(headers)
    try:
        payload: Any = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError, RecursionError):
        raise ProbeFailure("discovery_invalid") from None
    if not isinstance(payload, dict) or set(payload) != {"items", "next_cursor"}:
        raise ProbeFailure("discovery_invalid")
    items = payload.get("items")
    if not isinstance(items, list):
        raise ProbeFailure("discovery_invalid")

    serialized = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    header_bytes = b"\x00".join(value.encode("utf-8") for value in headers.values())
    if token.encode("ascii") in serialized or token.encode("ascii") in header_bytes:
        raise ProbeFailure("response_secret_echo")

    matching_files: list[Any] = []
    for item in items:
        if not isinstance(item, dict):
            raise ProbeFailure("discovery_invalid")
        source = item.get("source")
        files = item.get("files")
        if not isinstance(source, dict) or not isinstance(files, list):
            raise ProbeFailure("discovery_invalid")
        if (
            source.get("ts") != SYNTHETIC_FILE_SOURCE_TS
            or source.get("channel_id") != SYNTHETIC_FILE_SOURCE_CHANNEL
        ):
            continue
        for file in files:
            if not isinstance(file, dict):
                raise ProbeFailure("discovery_invalid")
            if (
                file.get("name") == SYNTHETIC_FILE_NAME
                and file.get("size") == SYNTHETIC_CONTENT_LENGTH
                and file.get("state") == "ready"
            ):
                matching_files.append(file)

    if len(matching_files) != 1:
        raise ProbeFailure("fixture_missing")
    file_id = matching_files[0].get("id")
    if not isinstance(file_id, str):
        raise ProbeFailure("discovery_invalid")
    try:
        parsed = uuid.UUID(file_id)
    except (ValueError, AttributeError):
        raise ProbeFailure("discovery_invalid") from None
    if (
        str(parsed) != file_id
        or parsed.version != 4
        or parsed.variant != uuid.RFC_4122
    ):
        raise ProbeFailure("discovery_invalid")
    return file_id


def _assert_error(
    response: tuple[int, dict[str, str], bytes],
    expected_status: int,
    expected_code: str,
    token: str,
) -> None:
    status, headers, body = response
    if status != expected_status:
        raise ProbeFailure("error_envelope_invalid")
    if headers.get("connection", "").lower() != "close":
        raise ProbeFailure("error_envelope_invalid")
    if not headers.get("content-type", "").lower().startswith("application/json"):
        raise ProbeFailure("error_envelope_invalid")
    try:
        payload: Any = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError, RecursionError):
        raise ProbeFailure("error_envelope_invalid") from None
    if not isinstance(payload, dict) or set(payload) != {"error"}:
        raise ProbeFailure("error_envelope_invalid")
    error = payload["error"]
    if not isinstance(error, dict) or set(error) != {"code", "message", "request_id"}:
        raise ProbeFailure("error_envelope_invalid")
    if error.get("code") != expected_code or not isinstance(error.get("message"), str):
        raise ProbeFailure("error_envelope_invalid")
    _request_id(headers, payload)
    serialized = json.dumps(payload, ensure_ascii=False).encode("utf-8")
    header_bytes = b"\x00".join(value.encode("utf-8") for value in headers.values())
    if (
        token.encode("ascii") in serialized
        or token.encode("ascii") in header_bytes
        or SYNTHETIC_BODY_MARKER in serialized
    ):
        raise ProbeFailure("response_secret_echo")


def _assert_success(
    response: tuple[int, dict[str, str], bytes], token: str
) -> None:
    status, headers, body = response
    if status != 200:
        raise ProbeFailure("response_body_invalid")
    if headers.get("content-type", "").lower() != "application/octet-stream":
        raise ProbeFailure("response_body_invalid")
    if headers.get("content-disposition") != 'attachment; filename="attachment.bin"':
        raise ProbeFailure("response_body_invalid")
    if headers.get("x-content-type-options", "").lower() != "nosniff":
        raise ProbeFailure("response_body_invalid")
    if headers.get("cache-control", "").lower() != "no-store":
        raise ProbeFailure("response_body_invalid")
    try:
        length = int(headers.get("content-length", "-1"), 10)
    except ValueError:
        raise ProbeFailure("response_body_invalid") from None
    if length != SYNTHETIC_CONTENT_LENGTH or len(body) != SYNTHETIC_CONTENT_LENGTH:
        raise ProbeFailure("response_body_invalid")
    if hashlib.sha256(body).hexdigest() != SYNTHETIC_CONTENT_SHA256:
        raise ProbeFailure("response_body_invalid")
    if token.encode("ascii") in body or SYNTHETIC_BODY_MARKER not in body:
        raise ProbeFailure("response_secret_echo")
    header_bytes = b"\x00".join(value.encode("utf-8") for value in headers.values())
    if token.encode("ascii") in header_bytes:
        raise ProbeFailure("response_secret_echo")
    request_id = headers.get("x-request-id")
    if not isinstance(request_id, str):
        raise ProbeFailure("request_id_invalid")
    try:
        uuid.UUID(request_id)
    except (ValueError, AttributeError):
        raise ProbeFailure("request_id_invalid") from None


def _validate_args(args: argparse.Namespace) -> None:
    if args.port not in ALLOWED_PORTS:
        raise ProbeFailure("port_invalid")


def _file_content_path(workspace_id: str, file_id: str) -> str:
    return f"/api/v1/workspaces/{workspace_id}/files/{file_id}/content"


def run_probe(args: argparse.Namespace) -> dict[str, Any]:
    if not args.synthetic_only:
        raise ProbeFailure("synthetic_only_required")
    _validate_args(args)
    token_a = _read_token(Path(args.token_file))
    token_b = _read_token(Path(args.other_token_file))
    deadline = time.monotonic() + MAX_WALL_SECONDS
    connections = [0]
    file_id = _discover_file_id(
        _request(args.port, DISCOVERY_PATH, token_a, deadline, connections), token_a
    )
    file_path = _file_content_path(WORKSPACE_A, file_id)
    cross_workspace_path = _file_content_path(WORKSPACE_B, file_id)

    _assert_success(
        _request(args.port, file_path, token_a, deadline, connections), token_a
    )
    _assert_error(
        _request(args.port, file_path, None, deadline, connections),
        401,
        "authentication_required",
        token_a,
    )
    _assert_error(
        _request(args.port, file_path, token_b, deadline, connections),
        404,
        "resource_not_found",
        token_b,
    )
    _assert_error(
        _request(args.port, cross_workspace_path, token_a, deadline, connections),
        404,
        "resource_not_found",
        token_a,
    )
    return {
        "probe": "file_delivery",
        "mode": "run",
        "status": "ok",
        "port": args.port,
        "synthetic_file": "discovered_fixed_metadata",
        "discovery": "ok",
        "authorized_200": "ok",
        "unauthenticated_401": "ok",
        "cross_principal_404": "ok",
        "cross_workspace_404": "ok",
        "connections": connections[0],
    }


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run", action="store_true", help="perform loopback requests")
    parser.add_argument(
        "--synthetic-only",
        action="store_true",
        help="required with --run; enable the fixed D0 fixture contract",
    )
    parser.add_argument("--port", type=int, default=DEFAULT_PORT)
    parser.add_argument("--token-file", type=Path, default=DEFAULT_TOKEN_FILE)
    parser.add_argument("--other-token-file", type=Path, default=DEFAULT_OTHER_TOKEN_FILE)
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    if not args.run:
        print(
            json.dumps(
                {
                    "probe": "file_delivery",
                    "mode": "dry_run",
                    "status": "not_run",
                    "allowed_ports": list(ALLOWED_PORTS),
                    "synthetic_file": "discovery_required",
                },
                sort_keys=True,
            )
        )
        return 0
    try:
        result = run_probe(args)
    except ProbeFailure as error:
        code = str(error)
        if code not in SAFE_FAILURES:
            code = "probe_failed"
        result = {
            "probe": "file_delivery",
            "mode": "run",
            "status": "fail",
            "error": code,
        }
        print(json.dumps(result, sort_keys=True))
        return 1
    except Exception:
        # Keep an unexpected local/runtime failure from exposing a path,
        # socket detail, token value, or response body in a traceback.
        print(
            json.dumps(
                {
                    "probe": "file_delivery",
                    "mode": "run",
                    "status": "fail",
                    "error": "probe_failed",
                },
                sort_keys=True,
            )
        )
        return 1
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
