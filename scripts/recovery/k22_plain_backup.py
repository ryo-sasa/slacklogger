#!/usr/bin/env python3
"""Plaintext pg_dump backup for the k22 cluster, written to an external SSD.

This is a separate tool from ``recovery.py``.  The encrypted D0/k22 backup in
``recovery.py`` is unchanged.  This tool exists for one owner decision: the
pre-migration backup of the production PostgreSQL 17 cluster is stored
**without encryption** on an external APFS volume that stays attached to the
Mac.  The owner accepted this explicitly (``--owner-accepts-plaintext``).

Data path: ``pg_dump --format=custom`` runs on the WSL host through ssh and
its standard output is streamed directly into a new file on the Mac volume.
Nothing is written to a file on the remote disk.  ``TMPDIR`` is pointed at a
path that does not exist on the remote host, so any unexpected temp use fails
instead of silently writing.

Subcommands:

* ``backup``          read-only dump of the profile endpoint into a new directory.
* ``verify-restore``  restore a plaintext backup into the isolated PG17 scratch
                      cluster only, then compare row counts with the manifest.

The tool uses only the standard library.  It never prints connection strings,
passwords, SQL output or table contents.  Failures print a static code and
message only.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import secrets
import shlex
import stat
import subprocess
import sys
import threading
import time
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, BinaryIO, Sequence


TOOL_NAME = "k22-plain-backup"
TOOL_VERSION = "0.1.0"
MANIFEST_SCHEMA = "slacklogger-k22-plain-backup-v1"
MANIFEST_NAME = "backup-manifest.json"
ACCEPTANCE_NAME = "acceptance.txt"
DUMP_NAME = "database.pgdump"
PARTIAL_SUFFIX = ".partial"
DUMP_MAGIC = b"PGDMP"

ACCEPTANCE_SENTENCE = "ownerの判断により、このバックアップは暗号化されていない。SSDはMacから出さない。"
OWNER_ROLE_ACCEPTANCE_SENTENCE = (
    "ownerの判断により、このバックアップの読み取りに所有者ロール slacklogger_owner を使うことを承認する。"
    "このロールでは読み取りだけを行い、書込みやDDLは実行しない。"
)
LIVE_SNAPSHOT_ACCEPTANCE_SENTENCE = (
    "ownerの判断により、書込みを止めずに pg_dump --serializable-deferrable の整合したスナップショットで"
    "安全コピーを取ることを承認する。この写しは移行直前の最終バックアップではない。"
)

# Snapshot modes.  Exactly one must be given.
MODE_QUIESCED = "writers_quiesced"
MODE_LIVE = "live_snapshot"
MAX_ALLOW_ROW_DELTA = 100000

VOLUMES_ROOT = "/Volumes/"
REPO_ROOT = Path(__file__).resolve().parents[2]

PROFILE_K22 = "k22"
PROFILE_SCRATCH = "pg17-scratch"
PROFILE_MODES = {PROFILE_K22: "k22-backup", PROFILE_SCRATCH: "pg17-scratch"}
PG_MAJOR = 17

K22_SOCKET_DIR = "/srv/slacklogger/k22/socket"
K22_ROOT = "/srv/slacklogger/k22"
K22_PORT = "55434"
K22_DATABASE = "slacklogger_k22"

# Read-only backup role.  It must hold pg_read_all_data and nothing that
# lets it write or administer.
BACKUP_USER = "slacklogger_backup_ro"
# Table owner, LOGIN only.  Accepted for backup only, and only with the
# explicit --owner-role-read-only-accepted flag.  It never runs restore and
# never runs SQL that writes or changes DDL (see assert_owner_read_only_sql).
OWNER_USER = "slacklogger_owner"
BACKUP_USERS = frozenset({BACKUP_USER, OWNER_USER})
# The only passfile path the owner role may name.  The tool never reads it.
OWNER_PASSFILE = "/srv/slacklogger/k22/secrets/owner-repair-20261005T155528Z/new-auth.pgpass"
RESTORE_USER = "scratch_owner"
SCRATCH_BACKUP_DATABASE = "slacklogger_scratch_source"
SCRATCH_RESTORE_DATABASE = "slacklogger_scratch_restore"
SCRATCH_PORT_MIN = 55600
SCRATCH_PORT_MAX = 55699
RESERVED_PORTS = frozenset({"5432", "55432", "55433", "55434", "55435"})

DEFAULT_SSH_HOST = "slacklogger-wsl"
REMOTE_TMPDIR = "/nonexistent-k22-plain-backup-no-temp"
MIN_FREE_BYTES = 2 * 1024**3
FREE_MULTIPLIER = 3
CHUNK_BYTES = 1024 * 1024
MAX_CAPTURE_BYTES = 16 * 1024 * 1024

SSH_HOST_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]{0,127}$")
SAFE_PATH_RE = re.compile(r"^/[A-Za-z0-9._/+-]{1,512}$")
SAFE_DB_RE = re.compile(r"^[a-z][a-z0-9_]{0,62}$")
SAFE_PORT_RE = re.compile(r"^[0-9]{1,5}$")
SERVER_MAJOR_RE = re.compile(r"\(PostgreSQL\) (\d+)")


class ToolError(Exception):
    """A failure with a static, non-sensitive code and message."""

    def __init__(self, code: str, message: str, details: list[dict[str, Any]] | None = None) -> None:
        super().__init__(code)
        self.code = code
        self.message = message
        # Table names and row counts only.  Never SQL output or row content.
        self.details = details or []


def fail(code: str, message: str, details: list[dict[str, Any]] | None = None) -> ToolError:
    return ToolError(code, message, details)


# ---------------------------------------------------------------------------
# Endpoint and profile checks (no network access)
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class Endpoint:
    profile: str
    host: str  # Socket directory on the remote host.
    port: str
    database: str
    user: str
    passfile: str | None  # Remote path only; the file is never read here.


def _env(name: str) -> str:
    value = os.environ.get(name)
    if not value:
        raise fail("configuration_missing", f"{name} is required for this profile.")
    return value


def _is_within_text(path: str, root: str) -> bool:
    """Compare remote paths as text, because they do not exist on this Mac."""

    return path == root or path.startswith(root.rstrip("/") + "/")


def load_endpoint(profile: str, *, restore: bool) -> Endpoint:
    if profile not in PROFILE_MODES:
        raise fail("profile_invalid", "The profile is not allowed.")
    if restore and profile == PROFILE_K22:
        raise fail("profile_forbidden", "The k22 profile is backup-only.")
    if os.environ.get("SLACKLOGGER_MODE") != PROFILE_MODES[profile]:
        raise fail("mode_required", f"SLACKLOGGER_MODE={PROFILE_MODES[profile]} is required for this profile.")
    if "PGPASSWORD" in os.environ:
        raise fail("password_env_refused", "PGPASSWORD is not accepted. Use PGPASSFILE (remote path).")

    host = _env("PGHOST")
    port = _env("PGPORT")
    database = _env("PGDATABASE")
    user = _env("PGUSER")
    passfile = os.environ.get("PGPASSFILE") or None
    for value in (host, port, database, user):
        if any(ord(ch) < 33 or ord(ch) > 126 for ch in value):
            raise fail("configuration_invalid", "The PostgreSQL configuration is invalid.")
    if passfile is not None and not SAFE_PATH_RE.match(passfile):
        raise fail("configuration_invalid", "PGPASSFILE must be a plain absolute remote path.")
    if not SAFE_PATH_RE.match(host) or not SAFE_DB_RE.match(database) or not SAFE_PORT_RE.match(port):
        raise fail("configuration_invalid", "The PostgreSQL configuration is invalid.")

    if user == OWNER_USER and passfile is not None and passfile != OWNER_PASSFILE:
        raise fail("passfile_refused", "The owner role may use only the fixed passfile path.")

    if profile == PROFILE_K22:
        if host != K22_SOCKET_DIR or port != K22_PORT or database != K22_DATABASE:
            raise fail("endpoint_refused", "The k22 endpoint is fixed and this value is not allowed.")
        if restore or user not in BACKUP_USERS:
            raise fail("role_refused", "The PostgreSQL role is not allowed for the k22 profile.")
    else:
        if _is_within_text(host, K22_ROOT) or host == K22_SOCKET_DIR:
            raise fail("endpoint_refused", "The scratch profile cannot use the k22 socket.")
        if not (SCRATCH_PORT_MIN <= int(port) <= SCRATCH_PORT_MAX) or port in RESERVED_PORTS:
            raise fail("endpoint_refused", "The scratch port is outside the allowed range.")
        if database == K22_DATABASE:
            raise fail("endpoint_refused", "The scratch profile cannot use the k22 database.")
        if restore:
            if database != SCRATCH_RESTORE_DATABASE or user != RESTORE_USER:
                raise fail("endpoint_refused", "Restore is allowed only into the scratch restore database.")
        else:
            if database != SCRATCH_BACKUP_DATABASE or user not in BACKUP_USERS:
                raise fail("endpoint_refused", "Backup is allowed only from the scratch source database.")
    return Endpoint(profile=profile, host=host, port=port, database=database, user=user, passfile=passfile)


def select_snapshot_mode(*, writers_quiesced: bool, live_snapshot_accepted: bool) -> str:
    if writers_quiesced and live_snapshot_accepted:
        raise fail("snapshot_mode_conflict", "Give either --writers-quiesced or --live-snapshot-accepted, not both.")
    if writers_quiesced:
        return MODE_QUIESCED
    if live_snapshot_accepted:
        return MODE_LIVE
    raise fail("snapshot_mode_required", "--writers-quiesced or --live-snapshot-accepted is required.")


# Owner-role SQL guard.  Every statement sent while PGUSER is the owner must be
# a transaction control word, a plain SELECT, or the pg_dump command itself.
OWNER_FORBIDDEN_SQL_RE = re.compile(
    r"\b(INSERT|UPDATE|DELETE|MERGE|UPSERT|DROP|ALTER|CREATE|TRUNCATE|GRANT|REVOKE|COPY|VACUUM|ANALYZE|"
    r"REINDEX|CLUSTER|COMMENT|LOCK|CALL|DO|REFRESH|SET|RESET|INTO|NEXTVAL|SETVAL|SECURITY|NOTIFY|LISTEN|"
    r"PREPARE|EXECUTE|DISCARD|IMPORT|REASSIGN|ABORT|SAVEPOINT|RELEASE|FOR)\b|"
    r"\b(set_config|pg_advisory_\w*|pg_terminate_backend|pg_cancel_backend|pg_reload_conf|pg_rotate_logfile)\b",
    re.IGNORECASE,
)
OWNER_ALLOWED_STATEMENT_RE = re.compile(r"^(BEGIN( ISOLATION LEVEL SERIALIZABLE)?( READ ONLY)?( DEFERRABLE)?|COMMIT|SELECT)\b")


def assert_owner_read_only_sql(sql: str) -> None:
    """Refuse any SQL that could write or change DDL when the role is the owner."""

    for raw in sql.split(";"):
        statement = " ".join(raw.split())
        if not statement:
            continue
        if OWNER_FORBIDDEN_SQL_RE.search(statement) or not OWNER_ALLOWED_STATEMENT_RE.match(statement.upper()):
            raise fail("owner_sql_refused", "A statement outside the owner read-only allowlist was refused.")



def validate_host(value: str) -> str:
    if not SSH_HOST_RE.match(value):
        raise fail("ssh_host_invalid", "The ssh host alias is invalid.")
    return value


def _is_within_local(path: Path, root: Path) -> bool:
    try:
        path.relative_to(root)
    except ValueError:
        return False
    return True


def validate_output_parent(
    path_text: str,
    *,
    volumes_root: str = VOLUMES_ROOT,
    repo_root: Path = REPO_ROOT,
) -> Path:
    """The parent of the new backup directory must be a private dir on a volume."""

    if not path_text.startswith(volumes_root) or path_text.rstrip("/") == volumes_root.rstrip("/"):
        raise fail("output_refused", "The output directory must be under /Volumes/.")
    try:
        metadata = os.lstat(path_text)
    except OSError as exc:
        raise fail("output_refused", "The output directory is unavailable.") from exc
    if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISDIR(metadata.st_mode):
        raise fail("output_refused", "The output directory must be a real directory.")
    real = Path(os.path.realpath(path_text))
    if not str(real).startswith(volumes_root):
        raise fail("output_refused", "The output directory must resolve under /Volumes/.")
    if _is_within_local(real, repo_root.resolve()):
        raise fail("output_refused", "The output directory must be outside the repository.")
    if stat.S_IMODE(metadata.st_mode) != 0o700 or metadata.st_uid != os.getuid():
        raise fail("output_refused", "The output parent must be a 0700 directory owned by the current user.")
    if not os.access(real, os.W_OK | os.X_OK):
        raise fail("output_refused", "The output directory is not writable.")
    return real


def validate_input_dir(path_text: str, *, repo_root: Path = REPO_ROOT) -> Path:
    path = Path(path_text)
    if not path.is_absolute():
        raise fail("input_invalid", "The input directory must be an absolute path.")
    try:
        metadata = os.lstat(path)
    except OSError as exc:
        raise fail("input_invalid", "The input directory is unavailable.") from exc
    if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISDIR(metadata.st_mode):
        raise fail("input_invalid", "The input directory must be a real directory.")
    if _is_within_local(Path(os.path.realpath(path)), repo_root.resolve()):
        raise fail("input_invalid", "The input directory must be outside the repository.")
    return path


# ---------------------------------------------------------------------------
# Local volume checks
# ---------------------------------------------------------------------------


def run_local_capture(argv: Sequence[str]) -> str:
    try:
        completed = subprocess.run(
            list(argv),
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env={"PATH": os.environ.get("PATH", "/usr/bin:/bin:/usr/sbin:/sbin"), "LC_ALL": "C"},
            check=False,
        )
    except OSError as exc:
        raise fail("local_tool_unavailable", "A local volume tool is unavailable.") from exc
    if completed.returncode != 0:
        raise fail("local_tool_failed", "A local volume tool failed.")
    return completed.stdout.decode("utf-8", errors="replace")


def mount_point_for(path: Path) -> str:
    output = run_local_capture(["df", "-P", str(path)])
    lines = [line for line in output.splitlines() if line.strip()]
    if len(lines) < 2:
        raise fail("volume_unknown", "The mount point could not be determined.")
    columns = lines[-1].split(None, 5)
    if len(columns) < 6:
        raise fail("volume_unknown", "The mount point could not be determined.")
    return columns[5]


def parse_diskutil_info(text: str) -> dict[str, str]:
    fields: dict[str, str] = {}
    for line in text.splitlines():
        if ":" in line:
            key, _, value = line.partition(":")
            fields[key.strip()] = value.strip()
    return {
        "volume_name": fields.get("Volume Name", "unknown"),
        "file_system": fields.get("File System Personality", "unknown"),
        "device_node": fields.get("Device Node", "unknown"),
        "encrypted": fields.get("Encrypted", "unknown"),
        "filevault": fields.get("FileVault", "unknown"),
    }


def volume_info(path: Path) -> dict[str, str]:
    mount = mount_point_for(path)
    info = parse_diskutil_info(run_local_capture(["diskutil", "info", mount]))
    info["mount_point"] = mount
    return info


def free_bytes(path: Path) -> int:
    status = os.statvfs(path)
    return status.f_bavail * status.f_frsize


# ---------------------------------------------------------------------------
# Remote (WSL) execution.  All remote access goes through these functions.
# ---------------------------------------------------------------------------


def _ssh_argv(host: str, command: str) -> list[str]:
    return ["ssh", "-o", "BatchMode=yes", "-o", "ConnectTimeout=10", "--", host, command]


def _ssh_env() -> dict[str, str]:
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin:/usr/sbin:/sbin"), "LC_ALL": "C"}
    for name in ("HOME", "USER", "LOGNAME", "SSH_AUTH_SOCK"):
        if os.environ.get(name):
            env[name] = os.environ[name]
    return env


def run_remote_capture(host: str, command: str, *, stdin_path: Path | None = None) -> tuple[int, bytes]:
    """Run one remote command and capture bounded stdout.  Stderr is discarded."""

    stdin: Any = subprocess.DEVNULL
    handle = None
    if stdin_path is not None:
        handle = open(stdin_path, "rb")
        stdin = handle
    try:
        completed = subprocess.run(
            _ssh_argv(host, command),
            stdin=stdin,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=_ssh_env(),
            check=False,
        )
    except OSError as exc:
        raise fail("ssh_unavailable", "The ssh host is unavailable.") from exc
    finally:
        if handle is not None:
            handle.close()
    if len(completed.stdout) > MAX_CAPTURE_BYTES:
        raise fail("remote_output_too_large", "The remote output is larger than expected.")
    return completed.returncode, completed.stdout


def stream_remote_dump(host: str, command: str, sink: BinaryIO) -> tuple[int, str]:
    """Stream the remote pg_dump stdout into ``sink`` while hashing it.

    The first five bytes must be the PostgreSQL custom-archive magic.  stderr is
    drained and discarded, so its text never reaches the operator or a file.
    """

    proc = subprocess.Popen(
        _ssh_argv(host, command),
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        env=_ssh_env(),
    )

    def _drain(stream: BinaryIO) -> None:
        while stream.read(CHUNK_BYTES):
            pass

    drain = threading.Thread(target=_drain, args=(proc.stderr,), daemon=True)
    drain.start()
    digest = hashlib.sha256()
    total = 0
    head = b""
    magic_checked = False
    try:
        while True:
            chunk = proc.stdout.read(CHUNK_BYTES)
            if not chunk:
                break
            if not magic_checked:
                head = (head + chunk)[: len(DUMP_MAGIC)]
                if len(head) == len(DUMP_MAGIC):
                    if head != DUMP_MAGIC:
                        raise fail("dump_format_invalid", "The remote output is not a custom-format archive.")
                    magic_checked = True
            digest.update(chunk)
            sink.write(chunk)
            total += len(chunk)
        returncode = proc.wait()
    except BaseException:
        proc.kill()
        proc.wait()
        raise
    finally:
        drain.join(timeout=5)
    if not magic_checked:
        raise fail("dump_format_invalid", "The remote output is not a custom-format archive.")
    if returncode != 0:
        raise fail("pg_dump_failed", "The remote pg_dump failed.")
    return total, digest.hexdigest()


def remote_env(ep: Endpoint) -> str:
    items = [
        ("PGHOST", ep.host),
        ("PGPORT", ep.port),
        ("PGDATABASE", ep.database),
        ("PGUSER", ep.user),
        ("PGCONNECT_TIMEOUT", "10"),
        ("TMPDIR", REMOTE_TMPDIR),
    ]
    if ep.passfile is not None:
        items.append(("PGPASSFILE", ep.passfile))
    return "env " + " ".join(f"{key}={shlex.quote(value)}" for key, value in items)


def remote_dump_command(ep: Endpoint) -> str:
    # No --file: the dump goes to stdout only.  No PGPASSWORD is ever set.
    return (
        f"umask 077; {remote_env(ep)} pg_dump --format=custom --serializable-deferrable --no-password"
    )


def _remote_psql_output(ep: Endpoint, host: str, sql: str) -> bytes:
    command = f"umask 077; {remote_env(ep)} psql -X -q -At -v ON_ERROR_STOP=1 -c {shlex.quote(sql)}"
    returncode, output = run_remote_capture(host, command)
    if returncode != 0:
        raise fail("remote_query_failed", "A read-only remote query failed.")
    return output


def remote_text_query(ep: Endpoint, host: str, sql: str) -> str:
    """Run one read-only statement and return its raw text (psql -At)."""

    if ep.user == OWNER_USER:
        assert_owner_read_only_sql(sql)
    return _remote_psql_output(ep, host, sql).decode("utf-8", errors="replace").rstrip("\n")


def remote_query_json(ep: Endpoint, host: str, sql: str, *, guard_sql: str | None = None) -> Any:
    """Run one read-only statement and parse its single JSON result.

    ``guard_sql`` is checked by the owner guard instead of ``sql``.  It is used
    when ``sql`` embeds generated text that is checked separately.
    """

    if ep.user == OWNER_USER:
        assert_owner_read_only_sql(sql if guard_sql is None else guard_sql)
    output = _remote_psql_output(ep, host, sql)
    # json_agg output spans several lines, so the whole result is parsed as one
    # JSON value after dropping transaction-control echoes.
    kept = [
        line for line in output.decode("utf-8", errors="replace").splitlines() if line.strip() not in {"", "BEGIN", "COMMIT"}
    ]
    try:
        return json.loads("\n".join(kept))
    except json.JSONDecodeError as exc:
        raise fail("remote_query_invalid", "The remote query result is not valid JSON.") from exc


ROLE_SQL = (
    "SELECT row_to_json(r) FROM (SELECT current_user::text AS role_name, rolsuper, rolcreatedb, "
    "rolcreaterole, rolbypassrls, rolcanlogin, "
    "pg_has_role(current_user, 'pg_read_all_data', 'MEMBER') AS read_all_data "
    "FROM pg_roles WHERE rolname = current_user) r"
)
# Owner role check.  Runs inside a read-only transaction and also reports that
# the transaction really is read-only, so the owner never runs a write.
OWNER_ROLE_SQL = (
    "BEGIN READ ONLY; SELECT row_to_json(r) FROM (SELECT current_user::text AS role_name, rolsuper, rolcreatedb, "
    "rolcreaterole, rolbypassrls, rolcanlogin, "
    "current_setting('transaction_read_only') = 'on' AS read_only_tx "
    "FROM pg_roles WHERE rolname = current_user) r; COMMIT;"
)
SERVER_SQL = (
    "SELECT row_to_json(s) FROM (SELECT current_setting('server_version') AS server_version, "
    "current_setting('server_version_num') AS server_version_num, "
    "current_database()::text AS database_name, "
    "pg_database_size(current_database()) AS database_bytes) s"
)
MIGRATION_SQL = (
    "SELECT row_to_json(m) FROM (SELECT max(version) AS max_version, count(*) AS migration_count "
    "FROM _sqlx_migrations) m"
)
EMPTY_TARGET_SQL = (
    "SELECT row_to_json(e) FROM (SELECT count(*) AS user_relations FROM pg_class c "
    "JOIN pg_namespace n ON n.oid = c.relnamespace "
    "WHERE n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%') e"
)
# Table counts are read in two steps.  The XML-based counting approach is not
# used at all, because the production PostgreSQL 17 build has no libxml.
#
# Step 1 reads only the catalog.  It returns one SQL text (raw psql -At output)
# that is a UNION ALL of ``SELECT ... count(*) FROM schema.table`` pieces.
TABLE_COUNT_SQL_BUILDER = (
    "SELECT string_agg(format('SELECT %L::text AS schema_name, %L::text AS table_name, "
    "count(*)::bigint AS row_count FROM %I.%I', n.nspname, c.relname, n.nspname, c.relname), "
    "' UNION ALL ' ORDER BY n.nspname, c.relname) "
    "FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace "
    "WHERE c.relkind IN ('r', 'p') AND NOT c.relispartition "
    "AND n.nspname NOT IN ('pg_catalog', 'information_schema') AND n.nspname NOT LIKE 'pg_toast%'"
)

# Step 2 runs the generated SQL in one read-only, deferrable serializable
# transaction and returns the rows as JSON.
def build_table_counts_sql(names_sql: str) -> str:
    return (
        "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE; "
        "SELECT coalesce(json_agg(t ORDER BY t.schema_name, t.table_name), '[]'::json) FROM ("
        + names_sql
        + ") t; COMMIT;"
    )


# The generated text is accepted only when it has exactly the shape above.
# Table and schema names are quoted by format(%L/%I), so they can contain words
# such as COMMENT or SET.  Those words are therefore not checked by the keyword
# guard.  The structure is checked instead, and the guard then runs on a copy
# where every name is replaced by a placeholder.
_GEN_LITERAL = r"E?'(?:[^']|'')*'"
_GEN_IDENT = r'(?:"(?:[^"]|"")+"|[a-z_][a-z0-9_$]*)'
_GEN_PIECE = (
    rf"SELECT {_GEN_LITERAL}::text AS schema_name, {_GEN_LITERAL}::text AS table_name, "
    rf"count\(\*\)::bigint AS row_count FROM {_GEN_IDENT}\.{_GEN_IDENT}"
)
GENERATED_COUNT_SQL_RE = re.compile(rf"(?:{_GEN_PIECE})(?: UNION ALL (?:{_GEN_PIECE}))*")


def _generated_skeleton(names_sql: str) -> str:
    """Replace every literal and identifier with a placeholder, keeping the keywords."""

    text = re.sub(_GEN_LITERAL, "'x'", names_sql)
    return re.sub(rf"FROM {_GEN_IDENT}\.{_GEN_IDENT}", "FROM x.x", text)


def assert_generated_count_sql(names_sql: str) -> int:
    """Check the step-1 output and return the number of table pieces it contains."""

    if GENERATED_COUNT_SQL_RE.fullmatch(names_sql) is None:
        raise fail("owner_sql_refused", "The generated count SQL has an unexpected shape.")
    skeleton = _generated_skeleton(names_sql)
    assert_owner_read_only_sql(skeleton)
    return skeleton.count("UNION ALL") + 1


def _major_from_output(output: bytes) -> int:
    match = SERVER_MAJOR_RE.search(output.decode("utf-8", errors="replace"))
    if match is None:
        raise fail("tool_version_invalid", "The remote tool version could not be read.")
    return int(match.group(1))


def remote_preflight(ep: Endpoint, host: str, *, restore: bool) -> dict[str, Any]:
    tool = "pg_restore" if restore else "pg_dump"
    returncode, output = run_remote_capture(host, f"umask 077; {tool} --version")
    if returncode != 0:
        raise fail("ssh_or_tool_failed", "The remote host or the PostgreSQL tool is unavailable.")
    if _major_from_output(output) != PG_MAJOR:
        raise fail("tool_version_mismatch", f"The remote {tool} major version must be {PG_MAJOR}.")

    if not restore and ep.user == OWNER_USER:
        # The owner is checked as itself, inside a read-only transaction.
        # pg_read_all_data is not required: the owner already owns the tables.
        role = remote_query_json(ep, host, OWNER_ROLE_SQL)
        if role.get("role_name") != OWNER_USER:
            raise fail("role_refused", "The PostgreSQL role is not the owner role.")
        if role.get("rolsuper") or role.get("rolcreatedb") or role.get("rolcreaterole") or role.get("rolbypassrls"):
            raise fail("role_refused", "The owner role has more privileges than allowed.")
        if role.get("rolcanlogin") is not True:
            raise fail("role_refused", "The owner role must be able to log in.")
        if role.get("read_only_tx") is not True:
            raise fail("role_refused", "The read-only transaction could not be confirmed.")
    else:
        role = remote_query_json(ep, host, ROLE_SQL)
    if restore:
        if ep.user != RESTORE_USER or role.get("role_name") != RESTORE_USER:
            raise fail("role_refused", "The PostgreSQL role is not allowed for restore.")
    elif ep.user != OWNER_USER:
        if role.get("role_name") != BACKUP_USER:
            raise fail("role_refused", "The PostgreSQL role is not the backup role.")
        if role.get("rolsuper") or role.get("rolcreatedb") or role.get("rolcreaterole") or role.get("rolbypassrls"):
            raise fail("role_refused", "The backup role has more privileges than allowed.")
        if role.get("read_all_data") is not True:
            raise fail("role_refused", "The backup role must hold pg_read_all_data.")

    server = remote_query_json(ep, host, SERVER_SQL)
    server_major = int(server["server_version_num"]) // 10000
    if server_major != PG_MAJOR:
        raise fail("server_version_mismatch", f"The server major version must be {PG_MAJOR}.")
    return {"server": server, "role": role}


def remote_server_state(ep: Endpoint, host: str) -> dict[str, Any]:
    server = remote_query_json(ep, host, SERVER_SQL)
    migration = remote_query_json(ep, host, MIGRATION_SQL)
    return {"server": server, "migration": migration}


def remote_table_counts(ep: Endpoint, host: str) -> list[dict[str, Any]]:
    names_sql = remote_text_query(ep, host, TABLE_COUNT_SQL_BUILDER).strip()
    if not names_sql:
        # The catalog has no ordinary or partitioned table.  Nothing to count.
        return []
    pieces = assert_generated_count_sql(names_sql)
    rows = remote_query_json(
        ep,
        host,
        build_table_counts_sql(names_sql),
        guard_sql=build_table_counts_sql("SELECT 1"),
    )
    if not isinstance(rows, list):
        raise fail("remote_query_invalid", "The table count result is not a list.")
    if len(rows) != pieces:
        raise fail("remote_query_invalid", "The table count result does not match the catalog list.")
    normalized: list[dict[str, Any]] = []
    for row in rows:
        if not isinstance(row, dict) or not isinstance(row.get("row_count"), int):
            raise fail("remote_query_invalid", "The table count result is invalid.")
        normalized.append(
            {"schema": str(row["schema_name"]), "table": str(row["table_name"]), "rows": row["row_count"]}
        )
    keys = {(item["schema"], item["table"]) for item in normalized}
    if len(keys) != len(normalized):
        raise fail("remote_query_invalid", "The table count result contains duplicate tables.")
    return sorted(normalized, key=lambda item: (item["schema"], item["table"]))


def tables_digest(rows: Sequence[dict[str, Any]]) -> str:
    text = "".join(f"{item['schema']}.{item['table']}|{item['rows']}\n" for item in rows)
    return hashlib.sha256(text.encode("utf-8")).hexdigest()


def remote_toc_count(host: str, dump_path: Path) -> dict[str, int]:
    returncode, output = run_remote_capture(host, "umask 077; pg_restore --list", stdin_path=dump_path)
    if returncode != 0:
        raise fail("toc_check_failed", "The archive table of contents could not be read.")
    entries = 0
    table_data = 0
    for line in output.decode("utf-8", errors="replace").splitlines():
        if not line.strip() or line.startswith(";"):
            continue
        entries += 1
        if " TABLE DATA " in line:
            table_data += 1
    if entries == 0:
        raise fail("toc_check_failed", "The archive table of contents is empty.")
    return {"entries": entries, "table_data_entries": table_data}


def remote_restore_command(ep: Endpoint) -> str:
    return (
        "umask 077; "
        f"{remote_env(ep)} pg_restore --no-owner --no-privileges --exit-on-error "
        f"--single-transaction --no-password -d {shlex.quote(ep.database)}"
    )


# ---------------------------------------------------------------------------
# Private file helpers
# ---------------------------------------------------------------------------


def _sha256_file(path: Path) -> tuple[int, str]:
    digest = hashlib.sha256()
    total = 0
    with open(path, "rb") as handle:
        while True:
            chunk = handle.read(CHUNK_BYTES)
            if not chunk:
                break
            digest.update(chunk)
            total += len(chunk)
    return total, digest.hexdigest()


def _create_private_file(path: Path) -> int:
    flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
    return os.open(path, flags, 0o600)


def _identity(path: Path) -> tuple[int, int] | None:
    try:
        metadata = os.lstat(path)
    except FileNotFoundError:
        return None
    return (metadata.st_dev, metadata.st_ino)


def _fd_identity(fd: int) -> tuple[int, int]:
    metadata = os.fstat(fd)
    return (metadata.st_dev, metadata.st_ino)


def _remove_if_ours(path: Path, identity: tuple[int, int] | None) -> None:
    """Delete only a regular file or empty directory that this run created."""

    if identity is None:
        return
    try:
        metadata = os.lstat(path)
    except FileNotFoundError:
        return
    if (metadata.st_dev, metadata.st_ino) != identity:
        return
    if stat.S_ISREG(metadata.st_mode):
        os.unlink(path)
    elif stat.S_ISDIR(metadata.st_mode):
        try:
            os.rmdir(path)
        except OSError:
            pass


def _write_new_private_text(path: Path, data: bytes, created: list[tuple[Path, tuple[int, int]]]) -> None:
    fd = _create_private_file(path)
    created.append((path, _fd_identity(fd)))
    with os.fdopen(fd, "wb") as handle:
        handle.write(data)
        handle.flush()
        os.fsync(handle.fileno())


def _utc_now() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _run_stamp() -> str:
    return datetime.now(timezone.utc).strftime("%Y%m%dT%H%M%SZ")


def build_acceptance_text(*, created_at: str, output_dir: Path, mode: str, owner_role: bool) -> bytes:
    lines = [
        ACCEPTANCE_SENTENCE,
        f"作成日時（UTC）: {created_at}",
        f"出力先: {output_dir}",
        f"ツール: {TOOL_NAME} {TOOL_VERSION}",
    ]
    if mode == MODE_LIVE:
        lines += [
            LIVE_SNAPSHOT_ACCEPTANCE_SENTENCE,
            "writers_quiesced: false",
            "snapshot: serializable_deferrable",
            "consistency: transaction_snapshot (writes during dump are excluded; counts are reference values)",
            "purpose: safety_copy_not_final_pre_migration",
        ]
    else:
        lines += [
            "writers_quiesced: true",
            "snapshot: serializable_deferrable",
            "purpose: pre_migration_final",
        ]
    if owner_role:
        lines.append(OWNER_ROLE_ACCEPTANCE_SENTENCE)
    return ("\n".join(lines) + "\n").encode("utf-8")


def build_manifest(
    *,
    ep: Endpoint,
    created_at: str,
    ssh_host: str,
    volume: dict[str, str],
    preflight: dict[str, Any],
    dump_bytes: int,
    dump_sha256: str,
    dump_tool_line: str,
    elapsed_seconds: float,
    toc: dict[str, int],
    counts: list[dict[str, Any]],
    migration: dict[str, Any],
    passfile_used: bool,
    mode: str,
) -> dict[str, Any]:
    live = mode == MODE_LIVE
    owner_role = ep.user == OWNER_USER
    if live:
        consistency = "transaction_snapshot (writes during dump are excluded; counts are reference values)"
        counts_note = (
            "Counts were read in a separate read-only transaction after the dump, so they are reference values "
            "and can differ from the dump snapshot when writes continued. Restore checks need a row delta tolerance."
        )
        purpose = "safety_copy_not_final_pre_migration"
    else:
        consistency = "writers_quiesced_window (the owner attests that writers were stopped for the whole window)"
        counts_note = (
            "Counts were read in a separate read-only transaction after the dump. "
            "The owner's writer stop makes them match the dump; restore requires an exact match."
        )
        purpose = "pre_migration_final"
    return {
        "schema": MANIFEST_SCHEMA,
        "tool": {"name": TOOL_NAME, "version": TOOL_VERSION},
        "created_at_utc": created_at,
        "profile": {
            "name": ep.profile,
            "slacklogger_mode": PROFILE_MODES[ep.profile],
            "pg_major": PG_MAJOR,
            "database": ep.database,
            "role": ep.user,
        },
        "backup_mode": mode,
        "writers_quiesced": not live,
        "snapshot": "serializable_deferrable",
        "consistency": consistency,
        "purpose": purpose,
        "owner_role": {
            "used": owner_role,
            "read_only_accepted": owner_role,
            "acceptance": OWNER_ROLE_ACCEPTANCE_SENTENCE if owner_role else None,
            "read_only_transaction_checked": owner_role,
        },
        "server": {
            "server_version": preflight["server"]["server_version"],
            "server_version_num": preflight["server"]["server_version_num"],
            "migration_max_version": migration.get("max_version"),
            "migration_count": migration.get("migration_count"),
        },
        "dump": {
            "file": DUMP_NAME,
            "format": "custom",
            "bytes": dump_bytes,
            "sha256": dump_sha256,
            "tool": dump_tool_line,
            "elapsed_seconds": round(elapsed_seconds, 3),
            "options": ["--format=custom", "--serializable-deferrable", "--no-password"],
        },
        "toc": toc,
        "tables": {
            "count": len(counts),
            "tables_sha256": tables_digest(counts),
            "rows": counts,
            "note": counts_note,
            "reference_only": live,
        },
        "remote": {
            "ssh_host": ssh_host,
            "passfile_used": passfile_used,
            # Socket connections use trust authentication.  This tool does not
            # verify the identity of the role; it only reads the role attributes
            # inside the session and records that here.
            "role_identity": "socket trust assumed; role attributes read in-session, not cryptographically verified",
            "tmpdir_unused": True,
            "plaintext_on_remote_disk": False,
        },
        "volume": volume,
        "plaintext": True,
        "owner_accepted_plaintext": True,
        "encryption": "none",
    }


def load_manifest(path: Path) -> dict[str, Any]:
    try:
        metadata = os.lstat(path)
    except OSError as exc:
        raise fail("manifest_missing", "The manifest is missing.") from exc
    if not stat.S_ISREG(metadata.st_mode):
        raise fail("manifest_invalid", "The manifest must be a regular file.")
    try:
        value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise fail("manifest_invalid", "The manifest is not valid JSON.") from exc
    if not isinstance(value, dict) or value.get("schema") != MANIFEST_SCHEMA:
        raise fail("manifest_invalid", "The manifest schema is not supported.")
    if value.get("plaintext") is not True or value.get("encryption") != "none":
        raise fail("manifest_invalid", "This tool restores only plaintext backups of this schema.")
    remote = value.get("remote")
    if value.get("owner_accepted_plaintext") is not True or not isinstance(remote, dict):
        raise fail("manifest_invalid", "The manifest acceptance fields are not set.")
    if remote.get("plaintext_on_remote_disk") is not False:
        raise fail("manifest_invalid", "The manifest records a plaintext copy on the remote disk.")
    mode = value.get("backup_mode")
    if mode not in (MODE_QUIESCED, MODE_LIVE):
        raise fail("manifest_invalid", "The manifest backup mode is not supported.")
    if value.get("writers_quiesced") is not (mode == MODE_QUIESCED):
        raise fail("manifest_invalid", "The manifest writers_quiesced flag does not match its backup mode.")
    dump = value.get("dump")
    if not isinstance(dump, dict) or dump.get("file") != DUMP_NAME:
        raise fail("manifest_invalid", "The manifest dump entry is invalid.")
    if not isinstance(dump.get("sha256"), str) or not re.fullmatch(r"[0-9a-f]{64}", dump["sha256"]):
        raise fail("manifest_invalid", "The manifest digest is invalid.")
    if not isinstance(dump.get("bytes"), int) or dump["bytes"] <= 0:
        raise fail("manifest_invalid", "The manifest size is invalid.")
    tables = value.get("tables")
    if not isinstance(tables, dict) or not isinstance(tables.get("rows"), list):
        raise fail("manifest_invalid", "The manifest table entries are invalid.")
    return value


# ---------------------------------------------------------------------------
# backup
# ---------------------------------------------------------------------------


def _cleanup_run(run_dir: Path, created: list[tuple[Path, tuple[int, int]]], run_identity: tuple[int, int] | None) -> None:
    """Remove only the files this run created, then the directory if it is empty."""

    for path, identity in reversed(created):
        _remove_if_ours(path, identity)
    _remove_if_ours(run_dir, run_identity)


def cmd_backup(args: argparse.Namespace) -> dict[str, Any]:
    if not args.owner_accepts_plaintext:
        raise fail("owner_acceptance_required", "--owner-accepts-plaintext is required.")
    mode = select_snapshot_mode(
        writers_quiesced=args.writers_quiesced,
        live_snapshot_accepted=args.live_snapshot_accepted,
    )
    host = validate_host(args.ssh_host)
    ep = load_endpoint(args.profile, restore=False)
    if ep.user == OWNER_USER:
        if not args.owner_role_read_only_accepted:
            raise fail("owner_role_acceptance_required", "--owner-role-read-only-accepted is required for the owner role.")
    elif args.owner_role_read_only_accepted:
        raise fail("owner_role_flag_unexpected", "--owner-role-read-only-accepted is only for the owner role.")
    parent = validate_output_parent(args.output_dir)
    volume = volume_info(parent)

    preflight = remote_preflight(ep, host, restore=False)
    database_bytes = int(preflight["server"]["database_bytes"])
    required = max(FREE_MULTIPLIER * database_bytes, MIN_FREE_BYTES)
    if free_bytes(parent) < required:
        raise fail("insufficient_space", "The output volume does not have enough free space.")

    created_at = _utc_now()
    run_dir = parent / f"k22-plain-backup-{_run_stamp()}-{secrets.token_hex(4)}"
    try:
        os.mkdir(run_dir, 0o700)
    except FileExistsError as exc:
        raise fail("output_exists", "The new backup directory already exists.") from exc
    run_identity = _identity(run_dir)
    dump_path = run_dir / DUMP_NAME
    partial_path = run_dir / (DUMP_NAME + PARTIAL_SUFFIX)
    manifest_path = run_dir / MANIFEST_NAME
    acceptance_path = run_dir / ACCEPTANCE_NAME
    created: list[tuple[Path, tuple[int, int]]] = []
    try:
        fd = _create_private_file(partial_path)
        created.append((partial_path, _fd_identity(fd)))
        started = time.monotonic()
        with os.fdopen(fd, "wb") as handle:
            dump_bytes, dump_sha256 = stream_remote_dump(host, remote_dump_command(ep), handle)
            handle.flush()
            os.fsync(handle.fileno())
        elapsed = time.monotonic() - started
        if dump_bytes <= 0:
            raise fail("dump_empty", "The dump is empty.")
        os.rename(partial_path, dump_path)
        created[0] = (dump_path, created[0][1])

        counts = remote_table_counts(ep, host)
        state = remote_server_state(ep, host)
        toc = remote_toc_count(host, dump_path)
        manifest = build_manifest(
            ep=ep,
            created_at=created_at,
            ssh_host=host,
            volume={
                "volume_name": volume["volume_name"],
                "mount_point": volume["mount_point"],
                "file_system": volume["file_system"],
                "device_node": volume["device_node"],
                "encrypted": volume["encrypted"],
                "filevault": volume["filevault"],
            },
            preflight=preflight,
            dump_bytes=dump_bytes,
            dump_sha256=dump_sha256,
            dump_tool_line=_first_line(run_remote_capture_text(host, "pg_dump --version")),
            elapsed_seconds=elapsed,
            toc=toc,
            counts=counts,
            migration=state["migration"],
            passfile_used=ep.passfile is not None,
            mode=mode,
        )
        manifest_bytes = (json.dumps(manifest, ensure_ascii=False, indent=2, sort_keys=True) + "\n").encode("utf-8")
        _write_new_private_text(manifest_path, manifest_bytes, created)
        _write_new_private_text(
            acceptance_path,
            build_acceptance_text(
                created_at=created_at,
                output_dir=run_dir,
                mode=mode,
                owner_role=ep.user == OWNER_USER,
            ),
            created,
        )
    except BaseException:
        _cleanup_run(run_dir, created, run_identity)
        raise

    return {
        "status": "ok",
        "output_dir": str(run_dir),
        "backup_mode": mode,
        "backup_role": ep.user,
        "dump_bytes": dump_bytes,
        "dump_sha256": dump_sha256,
        "elapsed_seconds": round(elapsed, 3),
        "toc_entries": toc["entries"],
        "tables": len(counts),
        "rows_total": sum(item["rows"] for item in counts),
        "required_free_bytes": required,
    }


def run_remote_capture_text(host: str, command: str) -> str:
    returncode, output = run_remote_capture(host, f"umask 077; {command}")
    if returncode != 0:
        raise fail("remote_tool_failed", "A remote tool version check failed.")
    return output.decode("utf-8", errors="replace")


def _first_line(text: str) -> str:
    for line in text.splitlines():
        if line.strip():
            return line.strip()[:200]
    return "unknown"


# ---------------------------------------------------------------------------
# verify-restore
# ---------------------------------------------------------------------------


def cmd_verify_restore(args: argparse.Namespace) -> dict[str, Any]:
    host = validate_host(args.ssh_host)
    ep = load_endpoint(args.profile, restore=True)
    input_dir = validate_input_dir(args.input_dir)
    manifest = load_manifest(input_dir / MANIFEST_NAME)
    if args.allow_row_delta is not None and manifest["backup_mode"] == MODE_QUIESCED:
        raise fail("allow_row_delta_not_applicable", "A quiesced backup must match exactly. Row delta is not allowed.")
    dump_path = input_dir / DUMP_NAME
    try:
        dump_meta = os.lstat(dump_path)
    except OSError as exc:
        raise fail("dump_missing", "The dump file is missing.") from exc
    if not stat.S_ISREG(dump_meta.st_mode):
        raise fail("dump_invalid", "The dump file must be a regular file.")

    preflight = remote_preflight(ep, host, restore=True)
    target = remote_query_json(ep, host, EMPTY_TARGET_SQL)
    if target.get("user_relations") != 0:
        raise fail("target_not_empty", "The restore database is not empty.")

    # Verify the local bytes against the manifest before anything is sent.
    size, digest = _sha256_file(dump_path)
    if size != manifest["dump"]["bytes"] or digest != manifest["dump"]["sha256"]:
        raise fail("digest_mismatch", "The dump does not match the manifest. Nothing was restored.")

    started = time.monotonic()
    returncode, _ = run_remote_capture(host, remote_restore_command(ep), stdin_path=dump_path)
    elapsed = time.monotonic() - started
    if returncode != 0:
        raise fail("pg_restore_failed", "pg_restore failed. The single transaction was not committed.")

    counts = remote_table_counts(ep, host)
    differences = check_restored_counts(manifest, counts, allow_row_delta=args.allow_row_delta)
    state = remote_server_state(ep, host)
    migration = state["migration"]
    if migration.get("max_version") != manifest["server"]["migration_max_version"]:
        raise fail("migration_mismatch", "The restored migration version does not match the manifest.")
    return {
        "status": "ok",
        "restored_into": "scratch",
        "backup_mode": manifest["backup_mode"],
        "row_check": "exact" if args.allow_row_delta is None else f"live_tolerance_{args.allow_row_delta}",
        "table_differences": differences,
        "dump_bytes": size,
        "restore_elapsed_seconds": round(elapsed, 3),
        "tables": len(counts),
        "rows_total": sum(item["rows"] for item in counts),
        "migration_max_version": migration.get("max_version"),
        "server_version": preflight["server"]["server_version"],
    }


def _row_differences(expected: Sequence[dict[str, Any]], counts: Sequence[dict[str, Any]]) -> list[dict[str, Any]]:
    want = {(item["schema"], item["table"]): item["rows"] for item in expected}
    got = {(item["schema"], item["table"]): item["rows"] for item in counts}
    differences: list[dict[str, Any]] = []
    for key in sorted(set(want) | set(got)):
        manifest_rows = want.get(key)
        restored_rows = got.get(key)
        if manifest_rows != restored_rows:
            differences.append(
                {
                    "table": f"{key[0]}.{key[1]}",
                    "manifest_rows": manifest_rows,
                    "restored_rows": restored_rows,
                    "delta": (restored_rows or 0) - (manifest_rows or 0),
                }
            )
    return differences


def check_restored_counts(
    manifest: dict[str, Any],
    counts: Sequence[dict[str, Any]],
    *,
    allow_row_delta: int | None,
) -> list[dict[str, Any]]:
    """Compare restored row counts with the manifest.

    Quiesced backups always require an exact match.  A live-snapshot backup
    requires an exact match unless ``allow_row_delta`` is given.  With a delta,
    the table set must still match, and every table must differ by at most
    that many rows.  Differing tables are returned for reporting.
    """

    expected = sorted(
        ({"schema": item["schema"], "table": item["table"], "rows": item["rows"]} for item in manifest["tables"]["rows"]),
        key=lambda item: (item["schema"], item["table"]),
    )
    if any(item["rows"] < 0 for item in counts):
        raise fail("remote_query_invalid", "A restored row count is negative.")
    if allow_row_delta is None:
        if counts == expected and tables_digest(counts) == manifest["tables"]["tables_sha256"]:
            return []
        raise fail(
            "row_count_mismatch",
            "The restored row counts do not match the manifest.",
            details=_row_differences(expected, counts),
        )
    if manifest["backup_mode"] == MODE_QUIESCED:
        raise fail("allow_row_delta_not_applicable", "A quiesced backup must match exactly. Row delta is not allowed.")
    if not (1 <= allow_row_delta <= MAX_ALLOW_ROW_DELTA):
        raise fail("allow_row_delta_invalid", "The row delta is outside the allowed range.")
    if {(item["schema"], item["table"]) for item in counts} != {(item["schema"], item["table"]) for item in expected}:
        raise fail("row_count_mismatch", "The restored table set does not match the manifest.")
    differences = _row_differences(expected, counts)
    over = [item for item in differences if abs(item["delta"]) > allow_row_delta]
    if over:
        raise fail(
            "row_count_mismatch",
            "A restored table differs from the manifest by more than the allowed row delta.",
            details=over,
        )
    return differences


# ---------------------------------------------------------------------------
# CLI
# ---------------------------------------------------------------------------


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Plaintext k22 pre-migration backup (owner-accepted).")
    sub = parser.add_subparsers(dest="command", required=True)

    backup = sub.add_parser("backup", help="Write a plaintext custom-format dump to a new directory on a volume.")
    backup.add_argument("--profile", required=True, choices=sorted(PROFILE_MODES))
    backup.add_argument("--output-dir", required=True, help="Existing 0700 directory under /Volumes/.")
    backup.add_argument("--ssh-host", default=DEFAULT_SSH_HOST)
    backup.add_argument("--owner-accepts-plaintext", action="store_true")
    # Exactly one of these two snapshot modes must be given.
    backup.add_argument(
        "--writers-quiesced",
        action="store_true",
        help="The owner has stopped all writers for the whole window. Produces the final pre-migration backup.",
    )
    backup.add_argument(
        "--live-snapshot-accepted",
        action="store_true",
        help="Writers keep running. A serializable-deferrable snapshot is taken. Safety copy only.",
    )
    backup.add_argument(
        "--owner-role-read-only-accepted",
        action="store_true",
        help="Required when PGUSER is slacklogger_owner. The owner runs read-only SQL only.",
    )
    backup.set_defaults(func=cmd_backup)

    verify = sub.add_parser("verify-restore", help="Restore a plaintext backup into the scratch PG17 cluster only.")
    verify.add_argument("--profile", required=True, choices=sorted(PROFILE_MODES))
    verify.add_argument("--input-dir", required=True, help="Directory created by the backup command.")
    verify.add_argument("--ssh-host", default=DEFAULT_SSH_HOST)
    verify.add_argument(
        "--allow-row-delta",
        type=_row_delta_arg,
        default=None,
        help="Live-snapshot backups only: allowed absolute row difference per table (1 to 100000). Default is exact.",
    )
    verify.set_defaults(func=cmd_verify_restore)
    return parser


def _row_delta_arg(text: str) -> int:
    try:
        value = int(text)
    except ValueError as exc:
        raise argparse.ArgumentTypeError("must be an integer") from exc
    if not (1 <= value <= MAX_ALLOW_ROW_DELTA):
        raise argparse.ArgumentTypeError(f"must be between 1 and {MAX_ALLOW_ROW_DELTA}")
    return value


def main(argv: Sequence[str] | None = None) -> int:
    parser = _build_parser()
    args = parser.parse_args(argv)
    try:
        summary = args.func(args)
    except ToolError as error:
        print(f"error: {error.code}: {error.message}", file=sys.stderr)
        if error.details:
            print(json.dumps(error.details, ensure_ascii=False, sort_keys=True), file=sys.stderr)
        return 1
    print(json.dumps(summary, ensure_ascii=False, indent=2, sort_keys=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
