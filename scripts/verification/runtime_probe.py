#!/usr/bin/env python3
"""Verify the D0 runtime/API contract on numeric loopback only.

The default action is a dry run.  ``--run --synthetic-only`` reads one
off-repository 0600 principal token and performs a small fixed probe against
the API: authenticated ``/me``, workspace status, one literal search, and one
semantic search.  ``--expect-semantic-stopped`` changes the latter two checks
to prove that literal search remains available while the local model is down.

This script never starts or stops a service, follows redirects, uses proxy
settings, prints response bodies, query text, bearer tokens, database values,
or exception details.  It accepts only numeric loopback API ports 8080/8081
and checked-in synthetic fixture data.
"""

from __future__ import annotations

import argparse
import http.client
import json
import stat
import sys
import time
import uuid
from pathlib import Path
from typing import Any


ROOT = Path(__file__).resolve().parents[2]
HOST = "127.0.0.1"
ALLOWED_PORTS = (8080, 8081)
DEFAULT_PORT = 8080
TOKEN_DIRS = {
    "dev": Path("/srv/slacklogger/dev/secrets"),
    "tde": Path("/srv/slacklogger/lab/private/sessions"),
}
QUERY_FIXTURE = ROOT / "tests" / "fixtures" / "semantic" / "queries.json"

PRINCIPAL_A = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
WORKSPACE_A = "11111111-1111-4111-8111-111111111111"
WORKSPACE_B = "99999999-9999-4999-8999-999999999999"
SEARCH_PATH = f"/api/v1/workspaces/{WORKSPACE_A}/search"
STATUS_PATH = f"/api/v1/workspaces/{WORKSPACE_A}/status"

MAX_REQUESTS = 4
MAX_WALL_SECONDS = 40.0
REQUEST_TIMEOUT_SECONDS = 16.0
MAX_RESPONSE_BYTES = 1_048_576
MAX_TOKEN_BYTES = 4096
MAX_QUERY_BYTES = 8192


class ProbeFailure(RuntimeError):
    """A fixed failure category safe to show to an operator."""


def read_token(path: Path) -> str:
    """Read one regular exact-0600 ASCII token outside the checkout."""

    if not path.is_absolute():
        raise ProbeFailure("token_file_invalid")
    try:
        metadata = path.lstat()
        if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
            raise ProbeFailure("token_file_invalid")
        if stat.S_IMODE(metadata.st_mode) != 0o600:
            raise ProbeFailure("token_file_invalid")
        resolved = path.resolve(strict=False)
        if resolved == ROOT or ROOT in resolved.parents:
            raise ProbeFailure("token_file_invalid")
        raw = path.read_bytes()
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


def load_query() -> str:
    """Load only the first checked-in synthetic query, without printing it."""

    try:
        raw = json.loads(QUERY_FIXTURE.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError):
        raise ProbeFailure("synthetic_fixture_unavailable") from None
    if not isinstance(raw, list) or len(raw) != 10:
        raise ProbeFailure("synthetic_fixture_invalid")
    item = raw[0]
    if not isinstance(item, dict):
        raise ProbeFailure("synthetic_fixture_invalid")
    query_id = item.get("id")
    query = item.get("text")
    expected_ids = item.get("expected_ids")
    if (
        query_id != "semantic-query-01"
        or not isinstance(query, str)
        or not query
        or len(query.encode("utf-8")) > MAX_QUERY_BYTES
        or not isinstance(expected_ids, list)
        or len(expected_ids) != 2
        or any(not isinstance(value, str) for value in expected_ids)
    ):
        raise ProbeFailure("synthetic_fixture_invalid")
    return query


def remaining(deadline: float, maximum: float) -> float:
    value = deadline - time.monotonic()
    if value <= 0:
        raise ProbeFailure("time_limit")
    return min(value, maximum)


def request(
    port: int,
    method: str,
    path: str,
    token: str,
    deadline: float,
    body: bytes | None = None,
) -> tuple[int, dict[str, str], bytes]:
    if port not in ALLOWED_PORTS:
        raise ProbeFailure("port_invalid")
    if path not in {"/api/v1/me", STATUS_PATH, SEARCH_PATH}:
        raise ProbeFailure("path_invalid")
    if body is not None and len(body) > MAX_RESPONSE_BYTES:
        raise ProbeFailure("request_too_large")
    headers = {
        "Accept": "application/json",
        "Authorization": f"Bearer {token}",
        "Connection": "close",
        "User-Agent": "slacklogger-runtime-probe/1",
    }
    if body is not None:
        headers["Content-Type"] = "application/json"
    connection = http.client.HTTPConnection(
        HOST,
        port,
        # The API's provider health check can take up to its bounded 15
        # second request timeout after the embedding service is stopped.
        # Use the same bounded window for connect and response I/O so the
        # stop-state probe observes the intended 503 instead of timing out at
        # the shorter connect budget.
        timeout=remaining(deadline, REQUEST_TIMEOUT_SECONDS),
    )
    try:
        connection.request(method, path, body=body, headers=headers)
        response = connection.getresponse()
        content_length = response.getheader("Content-Length")
        if content_length is not None:
            try:
                declared = int(content_length)
            except ValueError:
                raise ProbeFailure("response_length_invalid") from None
            if declared < 0 or declared > MAX_RESPONSE_BYTES:
                raise ProbeFailure("response_length_invalid")
        response_body = response.read(MAX_RESPONSE_BYTES + 1)
        if len(response_body) > MAX_RESPONSE_BYTES:
            raise ProbeFailure("response_too_large")
        response_headers = {
            key.lower(): value for key, value in response.headers.items()
        }
        return int(response.status), response_headers, response_body
    except ProbeFailure:
        raise
    except (http.client.HTTPException, OSError, TimeoutError):
        raise ProbeFailure("request_failed") from None
    finally:
        connection.close()


def assert_request_id(headers: dict[str, str]) -> None:
    value = headers.get("x-request-id")
    if not isinstance(value, str):
        raise ProbeFailure("request_id_invalid")
    try:
        uuid.UUID(value)
    except (ValueError, AttributeError):
        raise ProbeFailure("request_id_invalid") from None


def parse_json(
    response: tuple[int, dict[str, str], bytes],
    token: str,
    query: str,
) -> tuple[int, dict[str, str], dict[str, Any]]:
    status, headers, body = response
    assert_request_id(headers)
    header_bytes = "\x00".join(headers.values()).encode("utf-8")
    if (
        token.encode("ascii") in body
        or query.encode("utf-8") in body
        or token.encode("ascii") in header_bytes
        or query.encode("utf-8") in header_bytes
    ):
        raise ProbeFailure("response_secret_echo")
    try:
        payload: Any = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError, RecursionError):
        raise ProbeFailure("response_json_invalid") from None
    if not isinstance(payload, dict):
        raise ProbeFailure("response_json_invalid")
    return status, headers, payload


def validate_me(response: tuple[int, dict[str, str], bytes], token: str, query: str) -> None:
    status, _headers, payload = parse_json(response, token, query)
    if status != 200 or set(payload) != {"id", "display_name", "workspaces"}:
        raise ProbeFailure("me_contract_invalid")
    if payload.get("id") != PRINCIPAL_A or payload.get("display_name") != "D0 Principal A":
        raise ProbeFailure("me_principal_invalid")
    workspaces = payload.get("workspaces")
    if not isinstance(workspaces, list) or len(workspaces) != 1:
        raise ProbeFailure("me_workspace_scope_invalid")
    workspace = workspaces[0]
    if (
        not isinstance(workspace, dict)
        or set(workspace) != {"id", "display_name"}
        or workspace.get("id") != WORKSPACE_A
        or workspace.get("display_name") != "D0 Workspace A"
    ):
        raise ProbeFailure("me_workspace_scope_invalid")
    if WORKSPACE_B in json.dumps(payload, ensure_ascii=True):
        raise ProbeFailure("me_workspace_scope_invalid")


def validate_status(
    response: tuple[int, dict[str, str], bytes],
    token: str,
    query: str,
    semantic_stopped: bool,
) -> None:
    status, _headers, payload = parse_json(response, token, query)
    expected_keys = {
        "channel_count",
        "message_count",
        "pending_jobs",
        "semantic_ready",
        "mode",
    }
    if status != 200 or set(payload) != expected_keys:
        raise ProbeFailure("status_contract_invalid")
    for key in ("channel_count", "message_count", "pending_jobs"):
        value = payload.get(key)
        if type(value) is not int or value < 0:
            raise ProbeFailure("status_contract_invalid")
    expected_ready = not semantic_stopped
    expected_mode = "literal" if semantic_stopped else "literal+semantic"
    if payload.get("semantic_ready") is not expected_ready or payload.get("mode") != expected_mode:
        raise ProbeFailure("semantic_readiness_invalid")


def search_body(query: str, mode: str) -> bytes:
    return json.dumps(
        {"query": query, "mode": mode, "limit": 20},
        ensure_ascii=False,
        separators=(",", ":"),
    ).encode("utf-8")


def validate_search(
    response: tuple[int, dict[str, str], bytes],
    token: str,
    query: str,
    mode: str,
    semantic_stopped: bool,
) -> None:
    status, _headers, payload = parse_json(response, token, query)
    if semantic_stopped and mode == "semantic":
        error = payload.get("error")
        if (
            status != 503
            or set(payload) != {"error"}
            or not isinstance(error, dict)
            or set(error) != {"code", "message", "request_id"}
            or error.get("code") != "semantic_unavailable"
            or not isinstance(error.get("message"), str)
            or error.get("request_id") != response[1].get("x-request-id")
        ):
            raise ProbeFailure("semantic_stop_contract_invalid")
        return
    if status != 200:
        raise ProbeFailure(f"{mode}_search_unavailable")
    if set(payload) != {"items", "next_cursor", "executed_modes", "partial"}:
        raise ProbeFailure("search_contract_invalid")
    if (
        not isinstance(payload.get("items"), list)
        or not isinstance(payload.get("executed_modes"), list)
        or mode not in payload["executed_modes"]
        or type(payload.get("partial")) is not bool
    ):
        raise ProbeFailure("search_contract_invalid")
    if mode == "semantic" and not payload["items"]:
        raise ProbeFailure("semantic_result_empty")


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Verify the bounded SlackLogger D0 runtime contract on loopback."
    )
    parser.add_argument(
        "--run",
        action="store_true",
        help="perform the fixed loopback requests; otherwise print a dry-run plan",
    )
    parser.add_argument(
        "--synthetic-only",
        action="store_true",
        help="required with --run",
    )
    parser.add_argument(
        "--expect-semantic-stopped",
        action="store_true",
        help="expect literal readiness and semantic_unavailable after stopping embedding",
    )
    parser.add_argument(
        "--port",
        type=int,
        choices=ALLOWED_PORTS,
        default=DEFAULT_PORT,
        help="numeric loopback API port (8080 or 8081)",
    )
    parser.add_argument(
        "--profile",
        choices=tuple(TOKEN_DIRS),
        default="dev",
        help="fixed local token directory profile (dev or tde)",
    )
    parser.add_argument(
        "--token-file",
        type=Path,
        help="optional off-repository exact-0600 principal-a token file; overrides --profile",
    )
    return parser.parse_args()


def dry_report(port: int, semantic_stopped: bool, profile: str) -> dict[str, Any]:
    return {
        "probe": "runtime",
        "schema_version": "slacklogger-runtime-probe-v1",
        "synthetic_only": True,
        "dry_run": True,
        "target_port": port,
        "token_profile": profile,
        "expect_semantic_stopped": semantic_stopped,
        "planned_requests": MAX_REQUESTS,
        "ok": True,
    }


def run_probe(port: int, token: str, semantic_stopped: bool, profile: str) -> dict[str, Any]:
    query = load_query()
    deadline = time.monotonic() + MAX_WALL_SECONDS
    checks: list[tuple[str, tuple[int, dict[str, str], bytes]]] = []
    checks.append(("me", request(port, "GET", "/api/v1/me", token, deadline)))
    checks.append(("status", request(port, "GET", STATUS_PATH, token, deadline)))
    checks.append(
        (
            "literal",
            request(port, "POST", SEARCH_PATH, token, deadline, search_body(query, "literal")),
        )
    )
    checks.append(
        (
            "semantic",
            request(port, "POST", SEARCH_PATH, token, deadline, search_body(query, "semantic")),
        )
    )
    validate_me(checks[0][1], token, query)
    validate_status(checks[1][1], token, query, semantic_stopped)
    validate_search(checks[2][1], token, query, "literal", semantic_stopped)
    validate_search(checks[3][1], token, query, "semantic", semantic_stopped)
    return {
        "probe": "runtime",
        "schema_version": "slacklogger-runtime-probe-v1",
        "synthetic_only": True,
        "dry_run": False,
        "target_port": port,
        "token_profile": profile,
        "expect_semantic_stopped": semantic_stopped,
        "planned_requests": MAX_REQUESTS,
        "attempted_requests": len(checks),
        "successful_checks": len(checks),
        "status_codes": {name: response[0] for name, response in checks},
        "ok": True,
    }


def main() -> int:
    args = parse_args()
    if args.expect_semantic_stopped and not args.run:
        print("runtime-probe: stopped_expectation_requires_run", file=sys.stderr)
        return 2
    if args.run != args.synthetic_only:
        print("runtime-probe: run_requires_synthetic_only", file=sys.stderr)
        return 2
    try:
        if not args.run:
            report = dry_report(args.port, args.expect_semantic_stopped, args.profile)
        else:
            token_path = args.token_file or TOKEN_DIRS[args.profile] / "principal-a.token"
            token = read_token(token_path)
            report = run_probe(args.port, token, args.expect_semantic_stopped, args.profile)
        print(json.dumps(report, ensure_ascii=True, sort_keys=True))
        return 0
    except ProbeFailure as error:
        print(f"runtime-probe: {error}", file=sys.stderr)
        return 1
    except Exception:
        print("runtime-probe: probe_failed", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
