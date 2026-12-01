#!/usr/bin/env python3
"""Uninstalled, read-only, secretless observation of the current workspace lane.

--check is offline. --observe is Linux/operator-only and never changes services,
reads credentials, contacts Slack, runs SQL, or prints external output/bodies.
Process/HTTP observations are NOT database or authorization readiness.
"""

import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import selectors
import stat
import subprocess
import sys
import time

SCHEMA = "slacklogger-workspace-observation-v1"
POLICY = Path("/srv/slacklogger/k22/config/capacity-monitor-v2.py")
POLICY_SHA256 = "7f24df435202725aa88201ca54cd68f322ad4a8bb06326e098d9c5582f85483c"
AGGREGATE_ROOTS = (Path("/srv/slacklogger/ledger-test"), Path("/srv/slacklogger/k22"))
CACHE_ROOT = Path("/srv/slacklogger/ledger-test/rust-cache")
PG_ROOT = Path("/srv/slacklogger/k22/pgdata")
BAO_ROOT = Path("/srv/slacklogger/k22/bao-data")
UNITS = (
    ("web", True, "slacklogger-trial-web-team.service"),
    ("directory", True, "slacklogger-team-directory.service"),
    ("membership", True, "slacklogger-team-membership.service"),
    ("avatars", True, "slacklogger-trial-avatars.service"),
    ("tunnel", True, "slacklogger-trial-tunnel.service"),
    ("collector", False, "slacklogger-k22-collector.service"),
    ("postgres", False, "slacklogger-k22-postgres.service"),
    ("bao", False, "slacklogger-k22-bao.service"),
    ("capacity", False, "slacklogger-k22-capacity.service"),
)
PROPERTIES = ("LoadState", "ActiveState", "MainPID", "NRestarts")
MAX_ENTRIES = 250000
MAX_DEPTH = 64
TOTAL_SECONDS = 30
SCAN_SECONDS = 8


class Unavailable(Exception):
    pass


def remaining(deadline, maximum):
    seconds = min(maximum, deadline - time.monotonic())
    if seconds <= 0:
        raise Unavailable("observation_timeout")
    return seconds


def within(value, root):
    return value == root or root in value.parents


def parse_unit(raw):
    if len(raw) > 4096:
        raise Unavailable("unit_output_invalid")
    fields = {}
    for line in raw.splitlines():
        key, separator, value = line.partition("=")
        if not separator or key not in PROPERTIES or key in fields:
            raise Unavailable("unit_output_invalid")
        fields[key] = value
    if set(fields) != set(PROPERTIES):
        raise Unavailable("unit_output_invalid")
    if fields["LoadState"] not in {"loaded", "not-found", "masked", "error", "bad-setting", "stub", "merged"}:
        raise Unavailable("unit_output_invalid")
    if fields["ActiveState"] not in {"active", "inactive", "failed", "activating", "deactivating", "reloading", "maintenance", "refreshing"}:
        raise Unavailable("unit_output_invalid")
    for key in ("MainPID", "NRestarts"):
        if not re.fullmatch(r"0|[1-9][0-9]{0,9}", fields[key]):
            raise Unavailable("unit_output_invalid")
    return {
        "loaded": int(fields["LoadState"] == "loaded"),
        "active": int(fields["ActiveState"] == "active"),
        "failed": int(fields["ActiveState"] == "failed"),
        "pid": int(fields["MainPID"]), "restarts": int(fields["NRestarts"]),
    }


def bounded_command(command, deadline):
    # Bound bytes while reading, not only after communicate has buffered output.
    remaining(deadline, 2)
    process = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                               stderr=subprocess.DEVNULL)
    command_deadline = min(deadline, time.monotonic() + 2)
    raw = bytearray()
    try:
        with selectors.DefaultSelector() as selector:
            selector.register(process.stdout, selectors.EVENT_READ)
            while True:
                events = selector.select(remaining(command_deadline, 2))
                if not events:
                    raise Unavailable("unit_timeout")
                chunk = os.read(process.stdout.fileno(), 4097 - len(raw))
                if not chunk:
                    break
                raw.extend(chunk)
                if len(raw) > 4096:
                    raise Unavailable("unit_output_invalid")
        if process.wait(timeout=remaining(command_deadline, 2)):
            raise Unavailable("unit_unavailable")
        return bytes(raw)
    finally:
        # Only this owned read-only query child; never a service or arbitrary PID.
        if process.poll() is None:
            process.kill()
        process.wait(timeout=1)
        process.stdout.close()


def read_unit(user, unit, deadline):
    command = ["/usr/bin/systemctl"] + (["--user"] if user else [])
    command += ["show", "--no-pager", unit]
    command += ["--property=" + key for key in PROPERTIES]
    # Preserve the operator's user-bus environment; do not read/print it.
    try:
        return parse_unit(bounded_command(command, deadline).decode("ascii"))
    except UnicodeError:
        raise Unavailable("unit_output_invalid") from None


def http_status(route, deadline):
    # No proxy, Cookie, Authorization, body parsing, redirects, or arbitrary URL.
    if route not in {"/auth/slack/config", "/api/v1/me"}:
        raise Unavailable("http_route_invalid")
    connection = http.client.HTTPConnection("127.0.0.1", 8086,
                                            timeout=remaining(deadline, 2))
    try:
        connection.request("GET", route, headers={"Connection": "close"})
        response = connection.getresponse()
        return response.status  # Never read or retain the response body.
    finally:
        connection.close()


def policy_match():
    metadata = POLICY.lstat()
    if not stat.S_ISREG(metadata.st_mode) or metadata.st_size > 65536:
        raise Unavailable("runtime_policy_unavailable")
    # This fixed file is public operator code, never a credential/payload file.
    descriptor = os.open(POLICY, os.O_RDONLY | os.O_NOFOLLOW)
    with os.fdopen(descriptor, "rb") as source:
        opened = os.fstat(source.fileno())
        if (opened.st_dev, opened.st_ino) != (metadata.st_dev, metadata.st_ino):
            raise Unavailable("runtime_policy_unavailable")
        raw = source.read(65537)
    return int(len(raw) <= 65536 and hashlib.sha256(raw).hexdigest() == POLICY_SHA256)


def read_capacity(deadline):
    if not os.path.ismount("/mnt/c"):
        raise Unavailable("host_mount_unavailable")
    space = os.statvfs("/mnt/c")
    result = {"host_free_bytes": space.f_bavail * space.f_frsize}
    result.update({name + "_bytes": 0 for name in ("aggregate", "production_pg", "test_pg", "bao", "cache")})
    for root in (*AGGREGATE_ROOTS, CACHE_ROOT, PG_ROOT, BAO_ROOT):
        if not root.is_dir() or root.is_symlink() or Path(os.path.realpath(root)) != root:
            raise Unavailable("capacity_path_unavailable")
    scan_deadline = min(deadline, time.monotonic() + SCAN_SECONDS)
    entries = 0

    def walk(value, depth):
        nonlocal entries
        entries += 1
        if entries > MAX_ENTRIES or depth > MAX_DEPTH:
            raise Unavailable("capacity_scan_limit")
        remaining(scan_deadline, SCAN_SECONDS)
        metadata = value.lstat()
        if not (stat.S_ISDIR(metadata.st_mode) or stat.S_ISREG(metadata.st_mode) or stat.S_ISLNK(metadata.st_mode)):
            raise Unavailable("capacity_nonregular")
        allocated = metadata.st_blocks * 512
        result["aggregate_bytes"] += allocated
        if within(value, CACHE_ROOT):
            result["cache_bytes"] += allocated
        if within(value, PG_ROOT):
            result["production_pg_bytes"] += allocated
        if within(value, BAO_ROOT):
            result["bao_bytes"] += allocated
        relative = value.relative_to(AGGREGATE_ROOTS[0]) if within(value, AGGREGATE_ROOTS[0]) else None
        if relative and len(relative.parts) >= 3 and relative.parts[0].startswith("tde17-k22-"):
            if relative.parts[1:3] == ("state", "pgdata"):
                result["test_pg_bytes"] += allocated
            elif relative.parts[1:3] == ("state", "bao"):
                result["bao_bytes"] += allocated
        # Count links themselves, like the current policy; NEVER traverse them.
        if stat.S_ISDIR(metadata.st_mode):
            with os.scandir(value) as children:
                for child in children:
                    walk(value / child.name, depth + 1)

    for root in AGGREGATE_ROOTS:
        walk(root, 0)
    return result


def capacity_observation():
    observed = int(time.time() * 1000)
    deadline = time.monotonic() + TOTAL_SECONDS
    report = {
        "schema": SCHEMA, "state": "observed", "observed_at_ms": observed,
        "policy_match": 0, "measurements": None, "installed": 0, "codes": [],
    }
    try:
        report["policy_match"] = policy_match()
        if not report["policy_match"]:
            report["codes"].append("runtime_policy_unverified")
        report["measurements"] = read_capacity(deadline)
    except Exception:
        report["codes"].append("capacity_observation_failed")
    if report["codes"]:
        report["state"] = "unavailable"
    return report


def collect():
    deadline = time.monotonic() + TOTAL_SECONDS
    report = capacity_observation()
    report.update({"units": {}, "http": {"config_200": 0, "anonymous_me_401": 0},
                   "database_readiness": "not_checked", "membership_freshness": "not_checked",
                   "collector_progress": "not_checked"})
    for tag, user, unit in UNITS:
        try:
            value = read_unit(user, unit, deadline)
            report["units"][tag] = value
            if not (value["loaded"] and value["active"] and value["pid"]):
                report["codes"].append("unit_inactive")
        except Exception:
            report["units"][tag] = None
            report["codes"].append("unit_observation_failed")
    for key, route, expected in (("config_200", "/auth/slack/config", 200),
                                 ("anonymous_me_401", "/api/v1/me", 401)):
        try:
            report["http"][key] = int(http_status(route, deadline) == expected)
            if not report["http"][key]:
                report["codes"].append("http_contract_failed")
        except Exception:
            report["codes"].append("http_observation_failed")
    report["codes"] = sorted(set(report["codes"]))
    if report["codes"]:
        report["state"] = "unavailable"
    return report


def main():
    if sys.argv[1:] == ["--check"]:
        print(json.dumps({"schema": SCHEMA, "state": "offline_contract", "installed": 0,
                          "codes": ["runtime_not_observed"]}))
        return 0
    if sys.argv[1:] not in (["--observe"], ["--capacity"]):
        code = "arguments_invalid"
    elif sys.platform != "linux" or os.getuid() != 1000:
        code = "operator_platform_rejected"
    else:
        report = collect() if sys.argv[1:] == ["--observe"] else capacity_observation()
        print(json.dumps(report, separators=(",", ":")))
        return 0 if report["state"] == "observed" else 78
    print(json.dumps({"schema": SCHEMA, "state": "unavailable", "installed": 0, "codes": [code]}))
    return 78


if __name__ == "__main__":
    try:
        status = main()
    except Exception:
        print(json.dumps({"schema": SCHEMA, "state": "unavailable", "installed": 0,
                          "codes": ["observation_failed"]}))
        status = 78
    sys.exit(status)
