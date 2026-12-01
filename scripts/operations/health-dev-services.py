#!/usr/bin/env python3
"""Probe only the two loopback development services.

The probe uses Python's standard library, reads the embedding bearer token
from the fixed off-repository 0600 file, and prints status summaries only. It
never prints response bodies, request headers, URLs containing credentials,
SQL/database settings, or exception details.
"""

from __future__ import annotations

import argparse
import http.client
import json
import stat
from pathlib import Path
from typing import Any


API_HOST = "127.0.0.1"
API_PORT = 8080
EMBEDDING_HOST = "127.0.0.1"
EMBEDDING_PORT = 8091
TOKEN_FILE = Path("/srv/slacklogger/dev/secrets/embedding.token")
HTTP_TIMEOUT_SECONDS = 3.0
MAX_RESPONSE_BYTES = 1_048_576
EXPECTED_MODEL = {
    "name": "intfloat/multilingual-e5-small",
    "revision": "614241f622f53c4eeff9890bdc4f31cfecc418b3",
    "dimensions": 384,
    "is_fake": False,
    "unit": "l2",
}


def read_token() -> str:
    try:
        metadata = TOKEN_FILE.lstat()
        if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
            raise ValueError
        if stat.S_IMODE(metadata.st_mode) != 0o600:
            raise ValueError
        raw = TOKEN_FILE.read_bytes()
    except (OSError, ValueError):
        raise RuntimeError("token_unavailable") from None
    if raw.endswith(b"\n"):
        raw = raw[:-1]
        if raw.endswith(b"\r"):
            raw = raw[:-1]
    if not raw or len(raw) > 4096:
        raise RuntimeError("token_invalid")
    try:
        token = raw.decode("ascii")
    except UnicodeDecodeError:
        raise RuntimeError("token_invalid") from None
    if any(character.isspace() for character in token):
        raise RuntimeError("token_invalid")
    return token


def request_json(host: str, port: int, path: str, token: str | None = None) -> tuple[int, Any]:
    if host not in {"127.0.0.1", "::1"} or port <= 0 or not path.startswith("/"):
        raise RuntimeError("invalid_local_probe")
    headers = {"Accept": "application/json", "Connection": "close"}
    if token is not None:
        headers["Authorization"] = f"Bearer {token}"
    connection: http.client.HTTPConnection | http.client.HTTPSConnection
    if ":" in host:
        connection = http.client.HTTPConnection(f"[{host}]", port, timeout=HTTP_TIMEOUT_SECONDS)
    else:
        connection = http.client.HTTPConnection(host, port, timeout=HTTP_TIMEOUT_SECONDS)
    try:
        connection.request("GET", path, headers=headers)
        response = connection.getresponse()
        content_length = getattr(response, "length", None)
        if content_length is not None and content_length > MAX_RESPONSE_BYTES:
            raise RuntimeError("response_too_large")
        body = response.read(MAX_RESPONSE_BYTES + 1)
        if len(body) > MAX_RESPONSE_BYTES:
            raise RuntimeError("response_too_large")
    finally:
        connection.close()
    try:
        payload = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError, RecursionError):
        payload = None
    return response.status, payload


def probe_api() -> tuple[str, bool]:
    live_ok = False
    ready_ok = False
    try:
        live_status, live_payload = request_json(API_HOST, API_PORT, "/internal/health/live")
        live_ok = live_status == 200 and isinstance(live_payload, dict) and live_payload.get("status") == "ok"
    except (OSError, RuntimeError, http.client.HTTPException):
        pass
    try:
        ready_status, ready_payload = request_json(API_HOST, API_PORT, "/internal/health/ready")
        ready_ok = ready_status == 200 and isinstance(ready_payload, dict) and ready_payload.get("status") == "ok"
    except (OSError, RuntimeError, http.client.HTTPException):
        pass
    summary = f"api live={'ok' if live_ok else 'unavailable'} ready={'ok' if ready_ok else 'unavailable'}"
    return summary, live_ok and ready_ok


def probe_embedding() -> tuple[str, bool]:
    try:
        token = read_token()
        status, payload = request_json(EMBEDDING_HOST, EMBEDDING_PORT, "/health", token)
    except (OSError, RuntimeError, http.client.HTTPException):
        return "embedding health=unavailable contract=unverified", False
    spec = payload.get("spec") if isinstance(payload, dict) else None
    contract_ok = status == 200 and isinstance(payload, dict) and payload.get("ok") is True and spec == EXPECTED_MODEL
    summary = f"embedding health={'ok' if status == 200 else 'unavailable'} contract={'ok' if contract_ok else 'unverified'}"
    return summary, contract_ok


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Probe SlackLogger loopback development services.")
    parser.add_argument("service", nargs="?", choices=("api", "embedding", "all"), default="all")
    return parser.parse_args()


def main() -> int:
    # This script has no URL option and uses HTTPConnection directly, so a
    # health run can only make the fixed loopback requests.
    args = parse_args()
    probes = {
        "api": probe_api,
        "embedding": probe_embedding,
    }
    selected = ("api", "embedding") if args.service == "all" else (args.service,)
    ok = True
    for name in selected:
        summary, service_ok = probes[name]()
        print(summary)
        ok = ok and service_ok
    return 0 if ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
