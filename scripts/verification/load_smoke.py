#!/usr/bin/env python3
"""Run a bounded synthetic HTTP search smoke test.

The runner is deliberately a small, standard-library-only harness.  Its
default action is a dry run.  A network run requires both ``--run`` and
``--synthetic-only`` and can contact only the two loopback API ports used by
the development environment.  It reads the checked-in ten-query synthetic
fixture, but never writes query text, message bodies, bearer tokens, or HTTP
response bodies to the JSON report.
"""

from __future__ import annotations

import argparse
import concurrent.futures
import http.client
import ipaddress
import json
import math
import socket
import stat
import sys
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Iterable
from urllib.error import HTTPError, URLError
from urllib.parse import urlsplit
from urllib.request import HTTPRedirectHandler, ProxyHandler, Request, build_opener


ROOT = Path(__file__).resolve().parents[2]
QUERY_FIXTURE = ROOT / "tests" / "fixtures" / "semantic" / "queries.json"
MESSAGE_FIXTURE = ROOT / "tests" / "fixtures" / "semantic" / "messages.json"
DEFAULT_URL = "http://127.0.0.1:8080"
DEFAULT_TOKEN_FILE = "/srv/slacklogger/dev/secrets/principal-a.token"
SYNTHETIC_WORKSPACE_ID = "11111111-1111-4111-8111-111111111111"
QUERY_COUNT = 10
MESSAGE_COUNT = 20
ROUNDS = 3
MODES = ("literal", "semantic")
MAX_REQUESTS = 80
PLANNED_SEARCH_REQUESTS = QUERY_COUNT * ROUNDS * len(MODES)
PLANNED_REQUESTS = PLANNED_SEARCH_REQUESTS + 1  # one authenticated /status preflight
MAX_CONCURRENCY = 4
WALL_LIMIT_SECONDS = 120.0
REQUEST_TIMEOUT_SECONDS = 10.0
MAX_TOKEN_BYTES = 4096
MAX_RESPONSE_BYTES = 1_048_576
SEARCH_PATH = f"/api/v1/workspaces/{SYNTHETIC_WORKSPACE_ID}/search"


class RunnerError(RuntimeError):
    """A safe configuration or fixture error with no dynamic data."""


class RejectRedirects(HTTPRedirectHandler):
    """Do not follow even a loopback redirect to another endpoint."""

    def redirect_request(self, *_args: Any, **_kwargs: Any) -> None:
        raise RunnerError("redirect_rejected")


@dataclass(frozen=True)
class Query:
    """Validated synthetic query; text never leaves the request worker."""

    query_id: str
    text: str


@dataclass(frozen=True)
class RequestPlan:
    mode: str
    query: Query


@dataclass(frozen=True)
class Outcome:
    mode: str
    attempted: bool
    success: bool
    status: int | None
    latency_ms: float | None
    error_code: str | None


@dataclass(frozen=True)
class PreflightOutcome:
    attempted: bool
    success: bool
    status: int | None
    latency_ms: float | None
    error_code: str | None
    authorized_channel_count: int | None
    authorized_message_count: int | None
    pending_jobs: int | None
    semantic_ready: bool | None
    mode: str | None


def load_queries() -> list[Query]:
    """Load and validate exactly the checked-in synthetic ten-query set."""

    try:
        raw = json.loads(QUERY_FIXTURE.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError):
        raise RunnerError("synthetic_fixture_unavailable") from None
    if not isinstance(raw, list) or len(raw) != QUERY_COUNT:
        raise RunnerError("synthetic_fixture_count_invalid")

    queries: list[Query] = []
    for index, item in enumerate(raw, start=1):
        if not isinstance(item, dict):
            raise RunnerError("synthetic_fixture_invalid")
        query_id = item.get("id")
        text = item.get("text")
        expected_ids = item.get("expected_ids")
        if (
            not isinstance(query_id, str)
            or query_id != f"semantic-query-{index:02d}"
            or not isinstance(text, str)
            or not text
            or len(text) > 2000
            or not isinstance(expected_ids, list)
            or len(expected_ids) != 2
            or any(
                not isinstance(message_id, str) or not message_id.startswith("semantic-msg-")
                for message_id in expected_ids
            )
        ):
            raise RunnerError("synthetic_fixture_invalid")
        queries.append(Query(query_id=query_id, text=text))
    return queries


def load_message_count() -> int:
    """Assert the paired synthetic fixture still contains exactly 20 messages."""

    try:
        raw = json.loads(MESSAGE_FIXTURE.read_text(encoding="utf-8"))
    except (OSError, UnicodeError, json.JSONDecodeError):
        raise RunnerError("synthetic_fixture_unavailable") from None
    if not isinstance(raw, list) or len(raw) != MESSAGE_COUNT:
        raise RunnerError("synthetic_message_count_invalid")
    for index, item in enumerate(raw, start=1):
        if (
            not isinstance(item, dict)
            or item.get("id") != f"semantic-msg-{index:02d}"
            or not isinstance(item.get("text"), str)
            or not item["text"]
        ):
            raise RunnerError("synthetic_fixture_invalid")
    return len(raw)


def validate_target(raw: str) -> tuple[str, int]:
    """Allow only the fixed numeric loopback API endpoints."""

    try:
        parsed = urlsplit(raw)
        port = parsed.port
    except ValueError:
        raise RunnerError("target_url_invalid") from None
    if (
        parsed.scheme != "http"
        or parsed.username is not None
        or parsed.password is not None
        or parsed.hostname != "127.0.0.1"
        or port not in {8080, 8081}
        or parsed.path not in {"", "/"}
        or parsed.query
        or parsed.fragment
        or parsed.username
        or parsed.password
    ):
        raise RunnerError("target_must_be_numeric_loopback_api")
    try:
        address = ipaddress.ip_address(parsed.hostname)
    except ValueError:
        raise RunnerError("target_must_be_numeric_loopback_api") from None
    if not address.is_loopback:
        raise RunnerError("target_must_be_numeric_loopback_api")
    return f"http://127.0.0.1:{port}", port


def read_token(path_value: str) -> str:
    """Read a bearer token only from a regular, exact-0600 file."""

    path = Path(path_value)
    try:
        metadata = path.lstat()
        if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
            raise ValueError
        if stat.S_IMODE(metadata.st_mode) != 0o600:
            raise ValueError
        raw = path.read_bytes()
    except (OSError, ValueError):
        raise RunnerError("token_file_unavailable") from None
    if raw.endswith(b"\n"):
        raw = raw[:-1]
        if raw.endswith(b"\r"):
            raw = raw[:-1]
    if not raw or len(raw) > MAX_TOKEN_BYTES:
        raise RunnerError("token_invalid")
    try:
        token = raw.decode("ascii")
    except UnicodeDecodeError:
        raise RunnerError("token_invalid") from None
    if any(character.isspace() for character in token):
        raise RunnerError("token_invalid")
    return token


def build_opener_without_proxy() -> Any:
    """Build an opener that ignores proxy variables and rejects redirects."""

    # An empty ProxyHandler mapping disables HTTP(S)_PROXY and NO_PROXY
    # discovery.  This makes the numeric-loopback check meaningful even when
    # the invoking shell has a proxy configured.
    return build_opener(ProxyHandler({}), RejectRedirects())


def validate_search_response(body: bytes, mode: str) -> bool:
    """Validate only the safe response shape; never retain the response."""

    try:
        payload = json.loads(body.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError, RecursionError):
        return False
    if not isinstance(payload, dict):
        return False
    items = payload.get("items")
    executed_modes = payload.get("executed_modes")
    return isinstance(items, list) and isinstance(executed_modes, list) and mode in executed_modes


def static_http_error(status: int) -> str:
    return f"http_{status}" if 100 <= status <= 599 else "http_error"


def perform_request(
    opener: Any,
    base_url: str,
    token: str,
    plan: RequestPlan,
    deadline: float,
) -> Outcome:
    """Execute one bounded request and return redacted metrics only."""

    now = time.monotonic()
    remaining = deadline - now
    if remaining <= 0:
        return Outcome(plan.mode, False, False, None, None, "deadline_exceeded")
    timeout = min(REQUEST_TIMEOUT_SECONDS, remaining)
    payload = json.dumps(
        {"query": plan.query.text, "mode": plan.mode, "limit": 20},
        ensure_ascii=False,
        separators=(",", ":"),
    ).encode("utf-8")
    request = Request(
        f"{base_url}{SEARCH_PATH}",
        data=payload,
        headers={
            "Accept": "application/json",
            "Authorization": f"Bearer {token}",
            "Content-Type": "application/json",
            "Connection": "close",
            "User-Agent": "slacklogger-load-smoke/1",
        },
        method="POST",
    )
    started = time.monotonic()
    try:
        with opener.open(request, timeout=timeout) as response:
            status = int(response.status)
            content_length = response.headers.get("Content-Length")
            if content_length is not None:
                try:
                    if int(content_length) > MAX_RESPONSE_BYTES:
                        return Outcome(
                            plan.mode,
                            True,
                            False,
                            status,
                            elapsed_ms(started),
                            "response_too_large",
                        )
                except ValueError:
                    return Outcome(
                        plan.mode,
                        True,
                        False,
                        status,
                        elapsed_ms(started),
                        "response_length_invalid",
                    )
            body = response.read(MAX_RESPONSE_BYTES + 1)
            latency = elapsed_ms(started)
            if len(body) > MAX_RESPONSE_BYTES:
                return Outcome(plan.mode, True, False, status, latency, "response_too_large")
            if status != 200:
                return Outcome(plan.mode, True, False, status, latency, static_http_error(status))
            if not validate_search_response(body, plan.mode):
                return Outcome(plan.mode, True, False, status, latency, "response_invalid")
            return Outcome(plan.mode, True, True, status, latency, None)
    except HTTPError as error:
        # Do not read or print the error body.  HTTP 429/503 are explicitly
        # failures while retaining their status in the aggregate report.
        try:
            status = int(error.code)
        except (TypeError, ValueError):
            status = None
        try:
            error.close()
        except OSError:
            pass
        return Outcome(plan.mode, True, False, status, elapsed_ms(started), static_http_error(status or 0))
    except RunnerError as error:
        return Outcome(plan.mode, True, False, None, elapsed_ms(started), str(error))
    except (TimeoutError, socket.timeout):
        return Outcome(plan.mode, True, False, None, elapsed_ms(started), "timeout")
    except http.client.HTTPException:
        return Outcome(plan.mode, True, False, None, elapsed_ms(started), "http_protocol_error")
    except URLError:
        return Outcome(plan.mode, True, False, None, elapsed_ms(started), "network_error")
    except (OSError, ValueError):
        return Outcome(plan.mode, True, False, None, elapsed_ms(started), "network_error")


def perform_status(
    opener: Any,
    base_url: str,
    token: str,
    deadline: float,
) -> PreflightOutcome:
    """Read only authorized status counters before the search workload."""

    remaining = deadline - time.monotonic()
    if remaining <= 0:
        return PreflightOutcome(False, False, None, None, "deadline_exceeded", None, None, None, None, None)
    timeout = min(REQUEST_TIMEOUT_SECONDS, remaining)
    request = Request(
        f"{base_url}/api/v1/workspaces/{SYNTHETIC_WORKSPACE_ID}/status",
        headers={
            "Accept": "application/json",
            "Authorization": f"Bearer {token}",
            "Connection": "close",
            "User-Agent": "slacklogger-load-smoke/1",
        },
        method="GET",
    )
    started = time.monotonic()
    try:
        with opener.open(request, timeout=timeout) as response:
            status = int(response.status)
            content_length = response.headers.get("Content-Length")
            if content_length is not None:
                try:
                    if int(content_length) > MAX_RESPONSE_BYTES:
                        return PreflightOutcome(
                            True,
                            False,
                            status,
                            elapsed_ms(started),
                            "response_too_large",
                            None,
                            None,
                            None,
                            None,
                            None,
                        )
                except ValueError:
                    return PreflightOutcome(
                        True,
                        False,
                        status,
                        elapsed_ms(started),
                        "response_length_invalid",
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
            body = response.read(MAX_RESPONSE_BYTES + 1)
            latency = elapsed_ms(started)
            if len(body) > MAX_RESPONSE_BYTES:
                return PreflightOutcome(True, False, status, latency, "response_too_large", None, None, None, None, None)
            if status != 200:
                return PreflightOutcome(True, False, status, latency, static_http_error(status), None, None, None, None, None)
            try:
                payload = json.loads(body.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError, RecursionError):
                return PreflightOutcome(True, False, status, latency, "response_invalid", None, None, None, None, None)
            if not isinstance(payload, dict):
                return PreflightOutcome(True, False, status, latency, "response_invalid", None, None, None, None, None)
            channel_count = payload.get("channel_count")
            message_count = payload.get("message_count")
            pending_jobs = payload.get("pending_jobs")
            semantic_ready = payload.get("semantic_ready")
            mode = payload.get("mode")
            if (
                type(channel_count) is not int
                or channel_count < 0
                or type(message_count) is not int
                or message_count < 0
                or type(pending_jobs) is not int
                or pending_jobs < 0
                or type(semantic_ready) is not bool
                or not isinstance(mode, str)
                or not mode
            ):
                return PreflightOutcome(True, False, status, latency, "response_invalid", None, None, None, None, None)
            return PreflightOutcome(
                True,
                True,
                status,
                latency,
                None,
                channel_count,
                message_count,
                pending_jobs,
                semantic_ready,
                mode,
            )
    except HTTPError as error:
        try:
            status = int(error.code)
        except (TypeError, ValueError):
            status = None
        try:
            error.close()
        except OSError:
            pass
        return PreflightOutcome(True, False, status, elapsed_ms(started), static_http_error(status or 0), None, None, None, None, None)
    except RunnerError as error:
        return PreflightOutcome(True, False, None, elapsed_ms(started), str(error), None, None, None, None, None)
    except (TimeoutError, socket.timeout):
        return PreflightOutcome(True, False, None, elapsed_ms(started), "timeout", None, None, None, None, None)
    except http.client.HTTPException:
        return PreflightOutcome(True, False, None, elapsed_ms(started), "http_protocol_error", None, None, None, None, None)
    except (URLError, OSError, ValueError):
        return PreflightOutcome(True, False, None, elapsed_ms(started), "network_error", None, None, None, None, None)


def elapsed_ms(started: float) -> float:
    return round(max(0.0, (time.monotonic() - started) * 1000.0), 3)


def percentile(values: list[float], fraction: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    position = (len(ordered) - 1) * fraction
    lower = math.floor(position)
    upper = math.ceil(position)
    if lower == upper:
        return round(ordered[lower], 3)
    weight = position - lower
    return round(ordered[lower] + (ordered[upper] - ordered[lower]) * weight, 3)


def mode_metrics(outcomes: Iterable[Outcome], planned: int) -> dict[str, Any]:
    values = list(outcomes)
    attempted = [outcome for outcome in values if outcome.attempted]
    successful = sum(outcome.success for outcome in values)
    errors = sum(not outcome.success and outcome.attempted for outcome in values)
    aborted = sum(not outcome.attempted for outcome in values)
    latencies = [outcome.latency_ms for outcome in attempted if outcome.latency_ms is not None]
    status_counts: dict[str, int] = {}
    error_categories: dict[str, int] = {}
    for outcome in attempted:
        if outcome.status is not None:
            key = str(outcome.status)
            status_counts[key] = status_counts.get(key, 0) + 1
        if not outcome.success:
            key = outcome.error_code or "request_failed"
            error_categories[key] = error_categories.get(key, 0) + 1
    non_success = errors + aborted
    return {
        "planned_count": planned,
        "attempted_count": len(attempted),
        "successful_count": successful,
        "error_count": errors,
        "aborted_count": aborted,
        "error_rate": round(non_success / planned, 6) if planned else 0.0,
        "latency_ms": {
            "count": len(latencies),
            "p50": percentile(latencies, 0.50),
            "p95": percentile(latencies, 0.95),
            "max": round(max(latencies), 3) if latencies else None,
        },
        "status_counts": dict(sorted(status_counts.items())),
        "error_categories": dict(sorted(error_categories.items())),
    }


def build_plan(queries: list[Query]) -> list[RequestPlan]:
    plans = [
        RequestPlan(mode=mode, query=query)
        for _round in range(ROUNDS)
        for query in queries
        for mode in MODES
    ]
    if len(plans) != PLANNED_SEARCH_REQUESTS:
        raise RunnerError("request_budget_invalid")
    return plans


def empty_report(
    *,
    dry_run: bool,
    port: int,
    concurrency: int,
    fixture_queries: int,
    fixture_messages: int,
    wall_time_ms: float,
) -> dict[str, Any]:
    per_mode = {
        mode: mode_metrics([], QUERY_COUNT * ROUNDS)
        for mode in MODES
    }
    return {
        "schema_version": "slacklogger-load-smoke-v1",
        "synthetic_only": True,
        "dry_run": dry_run,
        "target_port": port,
        "fixture": {"messages": fixture_messages, "queries": fixture_queries},
        "limits": {
            "max_concurrency": MAX_CONCURRENCY,
            "max_requests": MAX_REQUESTS,
            "wall_time_limit_seconds": WALL_LIMIT_SECONDS,
            "request_timeout_seconds": REQUEST_TIMEOUT_SECONDS,
        },
        "workload": {
            "rounds": ROUNDS,
            "modes": list(MODES),
            "requests_per_mode": QUERY_COUNT * ROUNDS,
            "concurrency": concurrency,
            "preflight_requests": 1,
            "search_requests": PLANNED_SEARCH_REQUESTS,
        },
        "planned_requests": PLANNED_REQUESTS,
        "attempted_requests": 0,
        "successful_requests": 0,
        "error_requests": 0,
        "aborted_requests": 0,
        "error_rate": 0.0,
        "wall_time_ms": wall_time_ms,
        "wall_time_exceeded": False,
        "ok": dry_run,
        "preflight": {
            "attempted": False,
            "success": False,
            "status": None,
            "latency_ms": None,
            "error_code": None,
            "authorized_channel_count": None,
            "authorized_message_count": None,
            "pending_jobs": None,
            "semantic_ready": None,
            "mode": None,
        },
        "modes": per_mode,
        "status_counts": {},
        "error_categories": {},
    }


def run(
    queries: list[Query],
    message_count: int,
    base_url: str,
    port: int,
    concurrency: int,
    token: str,
) -> dict[str, Any]:
    plans = build_plan(queries)
    started_at = time.monotonic()
    deadline = started_at + WALL_LIMIT_SECONDS
    opener = build_opener_without_proxy()
    preflight = perform_status(opener, base_url, token, deadline)
    outcomes: list[Outcome] = []
    executor = concurrent.futures.ThreadPoolExecutor(max_workers=concurrency)
    future_to_plan = {
        executor.submit(perform_request, opener, base_url, token, plan, deadline): plan
        for plan in plans
    }
    pending: set[concurrent.futures.Future[Outcome]] = set(future_to_plan)
    try:
        while pending:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                break
            done, pending = concurrent.futures.wait(
                pending,
                timeout=remaining,
                return_when=concurrent.futures.FIRST_COMPLETED,
            )
            for future in done:
                try:
                    outcomes.append(future.result())
                except concurrent.futures.CancelledError:
                    plan = future_to_plan[future]
                    outcomes.append(Outcome(plan.mode, False, False, None, None, "deadline_exceeded"))
                except Exception:
                    plan = future_to_plan[future]
                    outcomes.append(Outcome(plan.mode, True, False, None, None, "worker_error"))
    finally:
        for future in pending:
            future.cancel()
        executor.shutdown(wait=False, cancel_futures=True)

    for future in pending:
        plan = future_to_plan[future]
        outcomes.append(Outcome(plan.mode, False, False, None, None, "deadline_exceeded"))
    # The list should contain one redacted outcome per fixed plan, even when
    # the deadline canceled queued work before it could make a request.
    if len(outcomes) < len(plans):
        # There is no query identifier in an outcome by design.  Fill any
        # unusual executor gap by mode count, preserving only safe metrics.
        for mode in MODES:
            missing = QUERY_COUNT * ROUNDS - sum(outcome.mode == mode for outcome in outcomes)
            for _ in range(max(0, missing)):
                outcomes.append(Outcome(mode, False, False, None, None, "deadline_exceeded"))

    wall_time_ms = round((time.monotonic() - started_at) * 1000.0, 3)
    by_mode = {
        mode: mode_metrics((outcome for outcome in outcomes if outcome.mode == mode), QUERY_COUNT * ROUNDS)
        for mode in MODES
    }
    search_attempted = sum(outcome.attempted for outcome in outcomes)
    search_successful = sum(outcome.success for outcome in outcomes)
    search_errors = sum(not outcome.success and outcome.attempted for outcome in outcomes)
    search_aborted = sum(not outcome.attempted for outcome in outcomes)
    attempted = search_attempted + int(preflight.attempted)
    successful = search_successful + int(preflight.success)
    errors = search_errors + int(preflight.attempted and not preflight.success)
    aborted = search_aborted + int(not preflight.attempted)
    status_counts: dict[str, int] = {}
    error_categories: dict[str, int] = {}
    if preflight.status is not None:
        status_counts[str(preflight.status)] = 1
    if preflight.error_code is not None:
        error_categories[preflight.error_code] = 1
    for outcome in outcomes:
        if outcome.status is not None:
            key = str(outcome.status)
            status_counts[key] = status_counts.get(key, 0) + 1
        if not outcome.success:
            key = outcome.error_code or "request_failed"
            error_categories[key] = error_categories.get(key, 0) + 1
    non_success = errors + aborted
    wall_time_exceeded = wall_time_ms > WALL_LIMIT_SECONDS * 1000
    report = empty_report(
        dry_run=False,
        port=port,
        concurrency=concurrency,
        fixture_queries=len(queries),
        fixture_messages=message_count,
        wall_time_ms=wall_time_ms,
    )
    report.update(
        {
            "attempted_requests": attempted,
            "successful_requests": successful,
            "error_requests": errors,
            "aborted_requests": aborted,
            "error_rate": round(non_success / PLANNED_REQUESTS, 6),
            "wall_time_exceeded": wall_time_exceeded,
            "ok": (
                len(outcomes) == PLANNED_SEARCH_REQUESTS
                and not wall_time_exceeded
                and preflight.success
                and preflight.semantic_ready is True
                and aborted == 0
                and errors == 0
                and successful == PLANNED_REQUESTS
            ),
            "preflight": {
                "attempted": preflight.attempted,
                "success": preflight.success,
                "status": preflight.status,
                "latency_ms": preflight.latency_ms,
                "error_code": preflight.error_code,
                "authorized_channel_count": preflight.authorized_channel_count,
                "authorized_message_count": preflight.authorized_message_count,
                "pending_jobs": preflight.pending_jobs,
                "semantic_ready": preflight.semantic_ready,
                "mode": preflight.mode,
            },
            "modes": by_mode,
            "status_counts": dict(sorted(status_counts.items())),
            "error_categories": dict(sorted(error_categories.items())),
        }
    )
    return report


def report_json(report: dict[str, Any]) -> str:
    return json.dumps(report, ensure_ascii=False, indent=2, sort_keys=True) + "\n"


def write_report(path_value: str, content: str) -> None:
    try:
        Path(path_value).write_text(content, encoding="utf-8")
    except OSError:
        raise RunnerError("report_output_unavailable") from None


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Run the bounded SlackLogger synthetic literal/semantic search smoke test."
    )
    parser.add_argument(
        "--run",
        action="store_true",
        help="perform HTTP requests; without this flag, print a dry-run plan",
    )
    parser.add_argument(
        "--synthetic-only",
        action="store_true",
        help="required with --run; assert the fixed checked-in synthetic workload",
    )
    parser.add_argument(
        "--url",
        default=DEFAULT_URL,
        help="numeric loopback API URL; only 127.0.0.1:8080 or :8081 is accepted",
    )
    parser.add_argument(
        "--concurrency",
        type=int,
        choices=(1, 2, 4),
        default=4,
        help="bounded worker count; choose 2 for the model service's normal in-flight limit",
    )
    parser.add_argument(
        "--token-file",
        default=DEFAULT_TOKEN_FILE,
        help="0600 bearer-token file used only with --run",
    )
    parser.add_argument(
        "--output",
        help="optional path for the same redacted JSON report printed to stdout",
    )
    return parser.parse_args()


def main() -> int:
    args = parse_args()
    try:
        message_count = load_message_count()
        queries = load_queries()
        plans = build_plan(queries)
        base_url, port = validate_target(args.url)
        if args.run != args.synthetic_only:
            raise RunnerError("run_requires_synthetic_only")
        if not args.run:
            report = empty_report(
                dry_run=True,
                port=port,
                concurrency=args.concurrency,
                fixture_queries=len(queries),
                fixture_messages=message_count,
                wall_time_ms=0.0,
            )
        else:
            token = read_token(args.token_file)
            report = run(queries, message_count, base_url, port, args.concurrency, token)
        # Keep a stable, non-secret timestamp only as an execution marker.
        report["generated_at"] = datetime.now(timezone.utc).replace(microsecond=0).isoformat()
        content = report_json(report)
        if args.output:
            write_report(args.output, content)
        print(content, end="")
        return 0 if report["ok"] else 1
    except RunnerError as error:
        print(f"load-smoke: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
