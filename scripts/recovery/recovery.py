#!/usr/bin/env python3
"""Encrypted logical backup and quarantine restore for SlackLogger D0.

The command intentionally has no PostgreSQL URL argument.  PostgreSQL tools
receive a decomposed connection bound to the dedicated PG16 endpoint
127.0.0.1:55432 through PGHOST, PGPORT, PGDATABASE, PGUSER and PGPASSWORD.
Backup data is streamed directly from ``pg_dump`` through ``age``; restore
streams ``age`` directly into ``pg_restore``.  No plaintext dump is written
to disk.

This module uses only the Python standard library.  It does not contact Slack,
AWS, or any other external service, and it never prints connection strings,
passwords, key contents, SQL output, or message bodies.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import secrets
import selectors
import stat
import subprocess
import sys
import threading
import time
import uuid
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Sequence

if __package__:
    from . import object_bundle
else:  # Support the documented ``python scripts/recovery/recovery.py`` entrypoint.
    sys.path.insert(0, str(Path(__file__).resolve().parents[2]))
    from scripts.recovery import object_bundle


TOOL_NAME = "slacklogger-recovery"
TOOL_VERSION = "0.1.0"
MANIFEST_SCHEMA = "slacklogger-recovery-v1"
DEFAULT_TIMEOUT_SECONDS = 300
MAX_LEDGER_BYTES = 16 * 1024 * 1024
MAX_LEDGER_ENTRIES = 100_000
MAX_VERSION_BYTES = 256
BACKUP_DATABASES = frozenset({"slacklogger_dev", "slacklogger_test"})
RESTORE_DATABASE = "slacklogger_restore_test"
ALLOWED_DATABASES = BACKUP_DATABASES | {RESTORE_DATABASE}
RECOVERY_PG_HOST = "127.0.0.1"
RECOVERY_PG_PORT = "55432"
# Recovery must run with the migration owner.  The application role is
# deliberately excluded even if a local PostgreSQL instance happens to grant
# it CONNECT on a development database.
ALLOWED_USERS = frozenset({"slacklogger_owner"})

# Profiles.  "d0" is the original PG16 D0 allowlist above and is unchanged.
# "k22" is a backup-only profile for the production PG17/pg_tde cluster; it is
# fixed to one local socket, one port and one database.  "pg17-scratch" is a
# disposable PG17 cluster on a dedicated port range for the synthetic
# verification run; it can never reach the k22 socket, port or database.
PROFILE_D0 = "d0"
PROFILE_K22 = "k22"
PROFILE_SCRATCH = "pg17-scratch"
PROFILE_MODES = {
    PROFILE_D0: "d0",
    PROFILE_K22: "k22-backup",
    PROFILE_SCRATCH: "pg17-scratch",
}
PROFILE_PG_MAJOR = 17
K22_SOCKET_DIR = "/srv/slacklogger/k22/socket"
K22_PORT = "55434"
K22_DATABASE = "slacklogger_k22"
# Read-only backup role placeholder; the final choice is an owner decision
# (see docs/recovery.md).  The migration owner is intentionally not allowed.
K22_BACKUP_USERS = frozenset({"slacklogger_backup_ro"})
K22_ROOT = "/srv/slacklogger/k22"
SCRATCH_PORT_MIN = 55600
SCRATCH_PORT_MAX = 55699
SCRATCH_SOURCE_DATABASE = "slacklogger_scratch_source"
SCRATCH_RESTORE_DATABASE = "slacklogger_scratch_restore"
SCRATCH_USERS = frozenset({"scratch_owner"})
# Ports that belong to other clusters and must never be a profile target.
RESERVED_PORTS = frozenset({"5432", "55432", "55433", "55434", "55435"})
REPO_ROOT = Path(__file__).resolve().parents[2]
SHA256_RE = re.compile(r"^[0-9a-fA-F]{64}$")
SOURCE_TS_RE = re.compile(r"^(0|[1-9][0-9]*)\.[0-9]{6}$")
SAFE_VERSION_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9 .:_+()/-]{0,255}$")
SYNTHETIC_REVIEW_WORKSPACE_ID = "11111111-1111-4111-8111-111111111111"
SYNTHETIC_REVIEW_CHANNEL_ID = "22222222-2222-4222-8222-222222222222"
SYNTHETIC_REVIEW_PRINCIPAL_ID = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"
SYNTHETIC_REVIEW_CONFIRMATION = "D0-FIXTURE-A-C_SYN_A-PRINCIPAL-A"
SYNTHETIC_REVIEW_TOKEN_DAYS = 30


class RecoveryError(Exception):
    """A failure with a static, non-sensitive operator-facing message."""

    def __init__(self, code: str, message: str) -> None:
        super().__init__(code)
        self.code = code
        self.message = message


def fail(code: str, message: str) -> RecoveryError:
    return RecoveryError(code, message)


@dataclass(frozen=True)
class PgConnection:
    host: str
    port: str
    database: str
    user: str
    password: str | None
    profile: str = PROFILE_D0
    passfile: str | None = None
    tmpdir: str | None = None

    def pg_env(self) -> dict[str, str]:
        path = os.environ.get("PATH", "")
        env = {
            "PATH": path,
            "LC_ALL": "C",
            "PGHOST": self.host,
            "PGPORT": self.port,
            "PGDATABASE": self.database,
            "PGUSER": self.user,
            "PGCONNECT_TIMEOUT": "10",
        }
        if self.password is not None:
            env["PGPASSWORD"] = self.password
        if self.passfile is not None:
            env["PGPASSFILE"] = self.passfile
        if self.tmpdir is not None:
            # Child tools must not fall back to a shared system temp directory.
            env["TMPDIR"] = self.tmpdir
        return env


@dataclass(frozen=True)
class ToolVersions:
    pg_dump: str
    age: str


@dataclass(frozen=True)
class LedgerEntry:
    workspace_id: str
    channel_id: str
    source_ts: str
    deleted_version: str
    deleted_version_micros: int
    policy_version: int


def require_d0() -> None:
    if os.environ.get("SLACKLOGGER_MODE") != "d0":
        raise fail("mode_required", "SLACKLOGGER_MODE=d0 is required.")


def require_profile_mode(profile: str) -> None:
    """Require the mode that matches the selected recovery profile."""

    if profile == PROFILE_D0:
        require_d0()
        return
    expected = PROFILE_MODES.get(profile)
    if expected is None:
        raise fail("profile_invalid", "The recovery profile is invalid.")
    if os.environ.get("SLACKLOGGER_MODE") != expected:
        raise fail("mode_required", f"SLACKLOGGER_MODE={expected} is required for this profile.")


def _env_value(name: str) -> str:
    value = os.environ.get(name)
    if value is None or value == "":
        raise fail("configuration_missing", "Required recovery configuration is missing.")
    return value


def _is_within(path: str, root: str) -> bool:
    try:
        Path(path).absolute().relative_to(Path(root))
    except ValueError:
        return False
    return True


def refuse_production_restore(connection: PgConnection) -> None:
    """Fail closed if any restore target points at the k22 production cluster."""

    if (
        connection.port in {K22_PORT}
        or connection.host == K22_SOCKET_DIR
        or _is_within(connection.host, K22_ROOT)
        or connection.database == K22_DATABASE
    ):
        raise fail("restore_production_refused", "Restore into the production cluster is refused.")


def _private_directory(path_value: str, *, purpose: str) -> None:
    """Require an existing, owner-only directory outside the repository."""

    path = Path(path_value)
    if not path.is_absolute():
        raise fail("configuration_invalid", f"The {purpose} directory must be absolute.")
    try:
        metadata = path.lstat()
    except OSError as exc:
        raise fail("configuration_invalid", f"The {purpose} directory is unavailable.") from exc
    if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISDIR(metadata.st_mode):
        raise fail("configuration_invalid", f"The {purpose} directory is invalid.")
    if os.name == "posix" and (stat.S_IMODE(metadata.st_mode) != 0o700 or metadata.st_uid != os.getuid()):
        raise fail("configuration_invalid", f"The {purpose} directory must be owner-only.")
    if not _outside_repo(path):
        raise fail("configuration_invalid", f"The {purpose} directory must be outside the repository.")


def _load_profile_connection(*, database_role: str, profile: str) -> PgConnection:
    """Load a k22 or pg17-scratch connection without accepting secrets from env."""

    require_profile_mode(profile)
    if database_role not in {"backup", "restore"}:
        raise fail("configuration_invalid", "The recovery database role is invalid.")
    host = _env_value("PGHOST")
    port = _env_value("PGPORT")
    database = _env_value("PGDATABASE")
    user = _env_value("PGUSER")
    if any(character.isspace() for character in host + port + database + user):
        raise fail("configuration_invalid", "The PostgreSQL configuration is invalid.")
    if os.environ.get("PGPASSWORD") not in (None, ""):
        # Secrets for these profiles come from PGPASSFILE only, so they are not
        # present in the process environment or any command line.
        raise fail("configuration_invalid", "PGPASSWORD is not accepted for this profile.")
    if profile == PROFILE_K22:
        if database_role != "backup":
            raise fail("profile_role_forbidden", "The k22 profile supports backup only.")
        if host != K22_SOCKET_DIR or port != K22_PORT or database != K22_DATABASE:
            raise fail("configuration_invalid", "The k22 profile endpoint is not allowed.")
        if user not in K22_BACKUP_USERS:
            raise fail("configuration_invalid", "The PostgreSQL role is not allowed.")
    else:
        if not Path(host).is_absolute() or _is_within(host, K22_ROOT) or host == K22_SOCKET_DIR:
            raise fail("configuration_invalid", "The scratch host must be a local scratch socket directory.")
        if not port.isdigit() or not (SCRATCH_PORT_MIN <= int(port) <= SCRATCH_PORT_MAX):
            raise fail("configuration_invalid", "The scratch port is outside the allowed range.")
        if port in RESERVED_PORTS:
            raise fail("configuration_invalid", "The scratch port is reserved.")
        expected_db = SCRATCH_SOURCE_DATABASE if database_role == "backup" else SCRATCH_RESTORE_DATABASE
        if database != expected_db:
            raise fail("configuration_invalid", "The scratch database is not allowed.")
        if user not in SCRATCH_USERS:
            raise fail("configuration_invalid", "The PostgreSQL role is not allowed.")
    passfile: str | None = None
    raw_passfile = os.environ.get("PGPASSFILE")
    if raw_passfile:
        passfile_path = Path(raw_passfile)
        if not passfile_path.is_absolute():
            raise fail("configuration_invalid", "PGPASSFILE must be an absolute path.")
        _private_file(passfile_path, purpose="passfile")
        passfile = str(passfile_path)
    tmpdir = _env_value("SLACKLOGGER_RECOVERY_TMPDIR")
    _private_directory(tmpdir, purpose="temporary")
    if any(character in host + tmpdir for character in "\r\n\x00"):
        raise fail("configuration_invalid", "The PostgreSQL configuration is invalid.")
    return PgConnection(
        host=host,
        port=port,
        database=database,
        user=user,
        password=None,
        profile=profile,
        passfile=passfile,
        tmpdir=tmpdir,
    )


def load_pg_connection(*, database_role: str, profile: str = PROFILE_D0) -> PgConnection:
    """Load and validate the dedicated PG16 D0 PostgreSQL settings.

    ``database_role`` is used only to select the allowed database set; the
    actual value comes from PGDATABASE.  URL-shaped settings are intentionally
    ignored, so they cannot accidentally be printed or passed to a child.
    """

    if profile != PROFILE_D0:
        connection = _load_profile_connection(database_role=database_role, profile=profile)
        if database_role == "restore":
            refuse_production_restore(connection)
        return connection
    require_d0()
    if database_role not in {"backup", "restore"}:
        raise fail("configuration_invalid", "The recovery database role is invalid.")
    host = _env_value("PGHOST")
    port = _env_value("PGPORT")
    database = _env_value("PGDATABASE")
    user = _env_value("PGUSER")
    password = _env_value("PGPASSWORD")
    if host != RECOVERY_PG_HOST or port != RECOVERY_PG_PORT:
        raise fail("configuration_invalid", "Recovery requires the dedicated PG16 endpoint.")
    if database not in ALLOWED_DATABASES:
        raise fail("configuration_invalid", "The PostgreSQL database is not allowed.")
    if database_role == "backup" and database not in BACKUP_DATABASES:
        raise fail("configuration_invalid", "The backup database is not allowed.")
    if database_role == "restore" and database != RESTORE_DATABASE:
        raise fail("configuration_invalid", "The restore database is not allowed.")
    if user not in ALLOWED_USERS:
        raise fail("configuration_invalid", "The PostgreSQL role is not allowed.")
    if any(character.isspace() for character in user + database):
        raise fail("configuration_invalid", "The PostgreSQL configuration is invalid.")
    return PgConnection(host, port, database, user, password)


def _tool_path(env_name: str, default: str) -> str:
    value = os.environ.get(env_name, default)
    if not value or any(character in value for character in "\r\n\x00"):
        raise fail("configuration_invalid", "A recovery tool path is invalid.")
    return value


def _process_error(_code: str = "tool_failed") -> RecoveryError:
    return fail("tool_failed", "A required local recovery tool failed.")


def tool_version(binary: str) -> str:
    try:
        result = subprocess.run(
            [binary, "--version"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env={"PATH": os.environ.get("PATH", ""), "LC_ALL": "C"},
            check=False,
            timeout=20,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        raise _process_error("tool_version_failed") from exc
    if result.returncode != 0:
        raise _process_error("tool_version_failed")
    try:
        line = result.stdout.decode("utf-8", "strict").splitlines()[0].strip()
    except (UnicodeDecodeError, IndexError) as exc:
        raise _process_error("tool_version_failed") from exc
    if not line or len(line.encode("utf-8")) > MAX_VERSION_BYTES or not SAFE_VERSION_RE.fullmatch(line):
        raise _process_error("tool_version_failed")
    return line


def _ensure_parent(path: Path) -> None:
    parent = path.parent
    if not parent.is_dir():
        raise fail("destination_invalid", "The recovery destination directory is unavailable.")


def _lexists(path: Path) -> bool:
    return os.path.lexists(path)


def _path_identity(path: Path) -> tuple[int, int] | None:
    try:
        metadata = path.lstat()
    except OSError:
        return None
    if stat.S_ISLNK(metadata.st_mode):
        return None
    return metadata.st_dev, metadata.st_ino


def _ensure_new_destination(path: Path) -> None:
    _ensure_parent(path)
    if _lexists(path) or _lexists(Path(f"{path}.partial")):
        raise fail("destination_exists", "The recovery destination already exists.")


def _atomic_link_rename(partial: Path, final: Path) -> None:
    """Publish without replacing an existing path.

    ``os.rename`` replaces a destination on POSIX.  A hard-link create is an
    atomic no-overwrite publication on the local filesystems used by D0; the
    temporary name is removed only after the final name exists.
    """

    identity = _path_identity(partial)
    if identity is None:
        raise fail("publication_failed", "The recovery output could not be published.")
    linked = False
    try:
        os.link(partial, final)
        linked = True
        os.unlink(partial)
        directory_fd = os.open(str(final.parent), os.O_RDONLY)
        try:
            os.fsync(directory_fd)
        finally:
            os.close(directory_fd)
    except FileExistsError as exc:
        raise fail("destination_exists", "The recovery destination already exists.") from exc
    except OSError as exc:
        if linked:
            _safe_unlink_owned(final, identity)
        raise fail("publication_failed", "The recovery output could not be published.") from exc


def _write_atomic_bytes(final: Path, data: bytes) -> None:
    _ensure_new_destination(final)
    partial = Path(f"{final}.partial")
    descriptor: int | None = None
    created_identity: tuple[int, int] | None = None
    try:
        descriptor = os.open(str(partial), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        metadata = os.fstat(descriptor)
        created_identity = (metadata.st_dev, metadata.st_ino)
        with os.fdopen(descriptor, "wb") as stream:
            descriptor = None
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        _atomic_link_rename(partial, final)
    except RecoveryError:
        _safe_unlink_owned(partial, created_identity)
        _safe_unlink_owned(final, created_identity)
        raise
    except (OSError, ValueError) as exc:
        if descriptor is not None:
            try:
                os.close(descriptor)
            except OSError:
                pass
        _safe_unlink_owned(partial, created_identity)
        _safe_unlink_owned(final, created_identity)
        raise fail("publication_failed", "The recovery output could not be published.") from exc


def _safe_unlink(path: Path) -> None:
    try:
        if _lexists(path):
            path.unlink()
    except OSError:
        pass


def _safe_unlink_owned(path: Path, identity: tuple[int, int] | None) -> None:
    """Remove a path only when it is still the inode created by this call."""

    if identity is None:
        return
    try:
        metadata = path.lstat()
        if (
            stat.S_ISREG(metadata.st_mode)
            and not stat.S_ISLNK(metadata.st_mode)
            and (metadata.st_dev, metadata.st_ino) == identity
        ):
            path.unlink()
    except OSError:
        pass


def _object_bundle_failure(error: object_bundle.BundleError) -> RecoveryError:
    messages = {
        "object_snapshot_invalid": "The database object snapshot is invalid.",
        "object_snapshot_too_large": "The database object snapshot exceeds its bound.",
        "object_root_invalid": "The object-store root is invalid.",
        "object_root_permissions": "The object-store root permissions are invalid.",
        "object_file_unavailable": "A referenced encrypted object is unavailable.",
        "object_file_invalid": "A referenced encrypted object is invalid.",
        "object_file_permissions": "The object recovery file permissions are invalid.",
        "object_file_size_invalid": "A referenced encrypted object exceeds its bound.",
        "object_file_changed": "A referenced encrypted object changed during backup.",
        "object_inventory_changed": "The encrypted object inventory changed during backup.",
        "object_bundle_too_large": "The encrypted object bundle exceeds its bound.",
        "object_bundle_timeout": "The encrypted object bundle operation timed out.",
        "object_bundle_write_failed": "The encrypted object bundle could not be created.",
        "object_bundle_invalid": "The encrypted object bundle is invalid.",
        "object_bundle_unavailable": "The encrypted object bundle is unavailable.",
        "object_bundle_mismatch": "The encrypted object bundle does not match its manifest.",
        "object_bundle_authentication_failed": "The encrypted object bundle failed age authentication.",
        "object_restore_target_not_empty": "The object restore target must be a new empty directory.",
        "object_restore_failed": "The encrypted objects could not be staged for restore.",
        "object_bundle_missing": "The encrypted object bundle is incomplete.",
        "object_authentication_failed": "An encrypted object failed age authentication.",
        "object_plaintext_mismatch": "An encrypted object does not match its database checksum.",
        "object_snapshot_mismatch": "The encrypted object bundle does not match the restored database.",
    }
    return fail(error.code, messages.get(error.code, "The object recovery operation failed."))


def _fsync_file(path: Path) -> None:
    descriptor: int | None = None
    try:
        descriptor = os.open(str(path), os.O_RDONLY)
        os.fsync(descriptor)
    except OSError as exc:
        raise fail("publication_failed", "The recovery output could not be published.") from exc
    finally:
        if descriptor is not None:
            try:
                os.close(descriptor)
            except OSError:
                pass


def _sha256_file(path: Path) -> tuple[int, str]:
    try:
        metadata = path.lstat()
    except OSError as exc:
        raise fail("input_unavailable", "The recovery input is unavailable.") from exc
    if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
        raise fail("input_invalid", "The recovery input must be a regular file.")
    digest = hashlib.sha256()
    size = 0
    try:
        with path.open("rb") as stream:
            for block in iter(lambda: stream.read(1024 * 1024), b""):
                size += len(block)
                digest.update(block)
    except OSError as exc:
        raise fail("input_unavailable", "The recovery input is unavailable.") from exc
    return size, digest.hexdigest()


def _private_file(path: Path, *, purpose: str) -> None:
    try:
        metadata = path.lstat()
    except OSError as exc:
        raise fail("key_unavailable", "The recovery key file is unavailable.") from exc
    if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
        raise fail("key_invalid", "The recovery key file must be a regular file.")
    if os.name == "posix" and stat.S_IMODE(metadata.st_mode) & 0o077:
        raise fail("key_permissions", "The recovery key file permissions are too broad.")
    if purpose and not _outside_repo(path):
        raise fail("key_location", "Recovery keys must be outside the repository.")


def _outside_repo(path: Path) -> bool:
    try:
        resolved = path.resolve(strict=False)
        resolved.relative_to(REPO_ROOT)
    except ValueError:
        return True
    return False


def read_recipient(path: Path) -> str:
    _private_file(path, purpose="recipient")
    try:
        lines = path.read_text(encoding="utf-8").splitlines()
    except (OSError, UnicodeDecodeError) as exc:
        raise fail("key_invalid", "The recovery recipient file is invalid.") from exc
    candidates = [line.strip() for line in lines if line.strip() and not line.lstrip().startswith("#")]
    if len(candidates) != 1 or not candidates[0].startswith("age1") or len(candidates[0]) > 256:
        raise fail("key_invalid", "The recovery recipient file is invalid.")
    recipient = candidates[0]
    if any(character.isspace() for character in recipient):
        raise fail("key_invalid", "The recovery recipient file is invalid.")
    return recipient


def read_identity(path: Path) -> str:
    _private_file(path, purpose="identity")
    try:
        content = path.read_text(encoding="utf-8")
    except (OSError, UnicodeDecodeError) as exc:
        raise fail("key_invalid", "The recovery identity file is invalid.") from exc
    lines = [line.strip() for line in content.splitlines() if line.strip() and not line.lstrip().startswith("#")]
    if not any(line.startswith("AGE-SECRET-KEY-") for line in lines):
        raise fail("key_invalid", "The recovery identity file is invalid.")
    return str(path)


def _parse_uuid(value: Any) -> str:
    if not isinstance(value, str):
        raise fail("ledger_invalid", "The deletion ledger is invalid.")
    try:
        return str(uuid.UUID(value))
    except (ValueError, AttributeError) as exc:
        raise fail("ledger_invalid", "The deletion ledger is invalid.") from exc


def _parse_ts(value: Any) -> tuple[str, int]:
    if not isinstance(value, str) or not SOURCE_TS_RE.fullmatch(value):
        raise fail("ledger_invalid", "The deletion ledger is invalid.")
    seconds, fraction = value.split(".", 1)
    try:
        micros = int(seconds) * 1_000_000 + int(fraction)
    except ValueError as exc:
        raise fail("ledger_invalid", "The deletion ledger is invalid.") from exc
    if micros < 0:
        raise fail("ledger_invalid", "The deletion ledger is invalid.")
    return value, micros


def _parse_nonnegative_int(value: Any) -> int:
    if isinstance(value, bool) or not isinstance(value, int) or value < 0 or value > 2**63 - 1:
        raise fail("ledger_invalid", "The deletion ledger is invalid.")
    return value


def load_deletion_ledger(path: Path) -> tuple[list[LedgerEntry], int, str]:
    try:
        metadata = path.lstat()
    except OSError as exc:
        raise fail("ledger_unavailable", "The deletion ledger is unavailable.") from exc
    if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
        raise fail("ledger_invalid", "The deletion ledger must be a regular file.")
    if metadata.st_size > MAX_LEDGER_BYTES:
        raise fail("ledger_invalid", "The deletion ledger is too large.")
    try:
        raw = path.read_bytes()
        value = json.loads(raw.decode("utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError, RecursionError) as exc:
        raise fail("ledger_invalid", "The deletion ledger is invalid.") from exc
    if not isinstance(value, dict) or value.get("schema") != "slacklogger-deletion-ledger-v1":
        raise fail("ledger_invalid", "The deletion ledger is invalid.")
    raw_entries = value.get("entries")
    if not isinstance(raw_entries, list) or len(raw_entries) > MAX_LEDGER_ENTRIES:
        raise fail("ledger_invalid", "The deletion ledger is invalid.")
    entries: list[LedgerEntry] = []
    for item in raw_entries:
        if not isinstance(item, dict):
            raise fail("ledger_invalid", "The deletion ledger is invalid.")
        source_ts, source_micros = _parse_ts(item.get("source_ts"))
        deleted_version, deleted_micros = _parse_ts(item.get("deleted_version"))
        explicit_micros = item.get("deleted_version_micros", deleted_micros)
        if _parse_nonnegative_int(explicit_micros) != deleted_micros:
            raise fail("ledger_invalid", "The deletion ledger is invalid.")
        entries.append(
            LedgerEntry(
                workspace_id=_parse_uuid(item.get("workspace_id")),
                channel_id=_parse_uuid(item.get("channel_id")),
                source_ts=source_ts,
                deleted_version=deleted_version,
                deleted_version_micros=deleted_micros,
                policy_version=_parse_nonnegative_int(item.get("policy_version", 0)),
            )
        )
    size, digest = _sha256_file(path)
    return entries, size, digest


def load_object_snapshot(
    connection: PgConnection,
    *,
    psql_binary: str,
    timeout: int = DEFAULT_TIMEOUT_SECONDS,
) -> dict[str, Any]:
    """Read only object references and immutable identity ledgers from PostgreSQL."""

    # The explicit row caps keep the psql response and bundle manifest bounded.
    # Callers must freeze all synthetic writers for the entire backup operation;
    # this query and pg_dump do not share a PostgreSQL snapshot.
    sql = f"""
WITH row_counts AS (
    SELECT
        (SELECT count(*) FROM files f
         WHERE f.object_ref IS NOT NULL
           AND NOT EXISTS (
               SELECT 1 FROM file_object_uuid_registry r
               WHERE r.workspace_id = f.workspace_id AND r.object_ref = f.object_ref
           )) AS files_count,
        (SELECT count(*) FROM file_object_uuid_allocations) AS allocations_count,
        (SELECT count(*) FROM file_object_retirements) AS retirements_count,
        (SELECT count(*) FROM file_object_uuid_registry) AS registry_count,
        (SELECT count(*) FROM files f
         WHERE f.object_ref IS NOT NULL AND f.state = 'ready'
           AND (EXISTS (
               SELECT 1 FROM file_object_uuid_registry r
               WHERE r.workspace_id = f.workspace_id AND r.object_ref = f.object_ref
           ) OR EXISTS (
               SELECT 1 FROM file_object_retirements r
               WHERE r.file_id = f.id AND r.object_ref = f.object_ref
           ))) AS ready_retired_count
)
SELECT CASE
    WHEN files_count > {object_bundle.MAX_OBJECTS}
      OR allocations_count > {object_bundle.MAX_SNAPSHOT_ROWS}
      OR retirements_count > {object_bundle.MAX_SNAPSHOT_ROWS}
      OR registry_count > {object_bundle.MAX_SNAPSHOT_ROWS}
    THEN '{{"error":"object_snapshot_too_large"}}'
    WHEN ready_retired_count > 0
    THEN '{{"error":"object_snapshot_invalid"}}'
    ELSE (
      SELECT json_build_object(
        'schema', '{object_bundle.SNAPSHOT_SCHEMA}',
        'files', COALESCE((
            SELECT json_agg(json_build_object(
                'file_id', f.id::text,
                'workspace_id', f.workspace_id::text,
                'object_ref', f.object_ref,
                'size_bytes', f.size_bytes,
                'checksum_sha256', encode(f.checksum, 'hex')
            ) ORDER BY f.workspace_id, f.object_ref, f.id)
            FROM files f WHERE f.object_ref IS NOT NULL
              AND NOT EXISTS (
                  SELECT 1 FROM file_object_uuid_registry r
                  WHERE r.workspace_id = f.workspace_id AND r.object_ref = f.object_ref
              )
        ), '[]'::json),
        'allocations', COALESCE((
            SELECT json_agg(json_build_object(
                'workspace_id', workspace_id::text,
                'object_ref', object_ref,
                'owner_file_id', owner_file_id::text
            ) ORDER BY workspace_id, object_ref)
            FROM file_object_uuid_allocations
        ), '[]'::json),
        'retirements', COALESCE((
            SELECT json_agg(json_build_object(
                'id', r.id::text,
                'file_id', r.file_id::text,
                'workspace_id', f.workspace_id::text,
                'object_ref', r.object_ref,
                'state', r.state
            ) ORDER BY f.workspace_id, r.object_ref, r.id)
            FROM file_object_retirements r
            JOIN files f ON f.id = r.file_id
        ), '[]'::json),
        'registry', COALESCE((
            SELECT json_agg(json_build_object(
                'workspace_id', workspace_id::text,
                'object_ref', object_ref
            ) ORDER BY workspace_id, object_ref)
            FROM file_object_uuid_registry
        ), '[]'::json)
      )::text
    )
END
FROM row_counts;
"""
    output = _run_psql_bounded(
        connection,
        sql,
        psql_binary=psql_binary,
        timeout=timeout,
        max_output_bytes=object_bundle.MAX_SNAPSHOT_BYTES,
    ).strip()
    if len(output.encode("utf-8")) > object_bundle.MAX_SNAPSHOT_BYTES:
        raise fail("object_snapshot_too_large", "The database object snapshot exceeds its bound.")
    try:
        value = json.loads(output)
    except (UnicodeDecodeError, json.JSONDecodeError, RecursionError) as exc:
        raise fail("object_snapshot_invalid", "The database object snapshot is invalid.") from exc
    if isinstance(value, dict) and value.get("error") == "object_snapshot_too_large":
        raise fail("object_snapshot_too_large", "The database object snapshot exceeds its bound.")
    try:
        return object_bundle.validate_snapshot(value)
    except object_bundle.BundleError as exc:
        raise _object_bundle_failure(exc) from exc


def _static_sql_literal(value: str) -> str:
    return "'" + value.replace("'", "''") + "'"


def quarantine_sql(entries: Sequence[LedgerEntry]) -> str:
    """Build one transaction that quarantines all restored data and tombstones."""

    statements = ["BEGIN;", "SET LOCAL search_path = public;"]
    statements.extend(_quarantine_statements(entries))
    statements.append("COMMIT;")
    return "\n".join(statements) + "\n"


def _quarantine_statements(entries: Sequence[LedgerEntry]) -> list[str]:
    """Return the fail-closed updates shared by restore and explicit review."""

    statements = [
        "UPDATE sessions SET revoked_at = COALESCE(revoked_at, now());",
        "UPDATE principals SET status = 'disabled', authz_epoch = authz_epoch + 1;",
        "UPDATE memberships SET state = 'unknown', fresh_until = now(), generation = generation + 1;",
        "UPDATE channel_grants SET expires_at = now();",
        "UPDATE collection_targets SET enabled = false;",
        "UPDATE workspaces SET state = 'disabled', policy_generation = policy_generation + 1;",
        "UPDATE embedding_models SET state = 'disabled';",
        "UPDATE embeddings SET state = 'stale' WHERE state = 'ready';",
        "UPDATE jobs SET state = 'blocked', lease_token = NULL, lease_expires_at = NULL, updated_at = now() WHERE state IN ('queued', 'running', 'retry_wait');",
        "UPDATE files SET state = 'pending' WHERE state = 'ready';",
    ]
    for entry in entries:
        workspace = _static_sql_literal(entry.workspace_id)
        channel = _static_sql_literal(entry.channel_id)
        source_ts = _static_sql_literal(entry.source_ts)
        deleted_version = _static_sql_literal(entry.deleted_version)
        statements.append(
            "INSERT INTO deletion_tombstones "
            "(workspace_id, channel_id, source_ts, deleted_version, deleted_version_micros, policy_version) "
            f"VALUES ({workspace}::uuid, {channel}::uuid, {source_ts}, {deleted_version}, "
            f"{entry.deleted_version_micros}, {entry.policy_version}) "
            "ON CONFLICT (workspace_id, channel_id, source_ts) DO UPDATE SET "
            "deleted_version = EXCLUDED.deleted_version, "
            "deleted_version_micros = EXCLUDED.deleted_version_micros, "
            "policy_version = EXCLUDED.policy_version, applied_at = now() "
            "WHERE EXCLUDED.deleted_version_micros >= deletion_tombstones.deleted_version_micros;"
        )
        statements.append(
            "UPDATE messages SET state = 'deleted', body_text = NULL, updated_at = now() "
            f"WHERE workspace_id = {workspace}::uuid AND channel_id = {channel}::uuid "
            f"AND source_ts = {source_ts};"
        )
        statements.append(
            "UPDATE embeddings SET state = 'deleted', updated_at = now() "
            f"WHERE message_id IN (SELECT id FROM messages WHERE workspace_id = {workspace}::uuid "
            f"AND channel_id = {channel}::uuid AND source_ts = {source_ts});"
        )
    return statements


def _run_psql(
    connection: PgConnection,
    sql: str,
    *,
    psql_binary: str,
    timeout: int = DEFAULT_TIMEOUT_SECONDS,
) -> str:
    try:
        result = subprocess.run(
            [
                psql_binary,
                "-X",
                "-q",
                "-v",
                "ON_ERROR_STOP=1",
                "--dbname",
                connection.database,
                "--tuples-only",
                "--no-align",
            ],
            input=sql.encode("utf-8"),
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=connection.pg_env(),
            check=False,
            timeout=timeout,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        raise fail("database_tool_failed", "The local PostgreSQL tool failed.") from exc
    if result.returncode != 0:
        raise fail("database_tool_failed", "The local PostgreSQL tool failed.")
    try:
        return result.stdout.decode("utf-8", "strict")
    except UnicodeDecodeError as exc:
        raise fail("database_tool_failed", "The local PostgreSQL tool returned invalid output.") from exc


def _synthetic_review_state_predicate() -> str:
    """SQL predicate for the one restore state this D0 review step accepts."""

    workspace = _static_sql_literal(SYNTHETIC_REVIEW_WORKSPACE_ID)
    channel = _static_sql_literal(SYNTHETIC_REVIEW_CHANNEL_ID)
    principal = _static_sql_literal(SYNTHETIC_REVIEW_PRINCIPAL_ID)
    return f"""
        current_database() = '{RESTORE_DATABASE}'
        AND NOT has_database_privilege('slacklogger_app', current_database(), 'CONNECT')
        AND NOT EXISTS (
            SELECT 1 FROM pg_database d
            CROSS JOIN LATERAL pg_catalog.aclexplode(
                COALESCE(d.datacl, pg_catalog.acldefault('d', d.datdba))
            ) acl
            WHERE d.datname = current_database()
              AND acl.grantee = 0 AND acl.privilege_type = 'CONNECT'
        )
        AND NOT EXISTS (
            SELECT 1 FROM pg_stat_activity
            WHERE datname = current_database() AND pid <> pg_backend_pid()
        )
        AND NOT EXISTS (SELECT 1 FROM principals WHERE status <> 'disabled')
        AND NOT EXISTS (SELECT 1 FROM workspaces WHERE state <> 'disabled')
        AND NOT EXISTS (SELECT 1 FROM collection_targets WHERE enabled)
        AND NOT EXISTS (SELECT 1 FROM memberships WHERE state <> 'unknown')
        AND NOT EXISTS (SELECT 1 FROM sessions WHERE revoked_at IS NULL)
        AND NOT EXISTS (SELECT 1 FROM channel_grants WHERE expires_at > clock_timestamp())
        AND NOT EXISTS (SELECT 1 FROM files WHERE state = 'ready')
        AND NOT EXISTS (SELECT 1 FROM embeddings WHERE state = 'ready')
        AND NOT EXISTS (SELECT 1 FROM embedding_models WHERE state <> 'disabled')
        AND NOT EXISTS (
            SELECT 1 FROM jobs WHERE state IN ('queued', 'running', 'retry_wait')
        )
        AND EXISTS (
            SELECT 1 FROM principals p
            JOIN identity_links il ON il.principal_id = p.id
            WHERE p.id = {principal}::uuid
              AND p.display_name = 'D0 Principal A' AND p.status = 'disabled'
              AND il.issuer = 'd0' AND il.subject = 'principal-a'
        )
        AND (SELECT count(*) FROM slack_identity_links
             WHERE principal_id = {principal}::uuid) = 1
        AND EXISTS (
            SELECT 1 FROM workspaces w
            JOIN channels c ON c.workspace_id = w.id
            JOIN collection_targets ct
              ON ct.workspace_id = w.id AND ct.channel_id = c.id
            JOIN memberships mem
              ON mem.workspace_id = w.id AND mem.channel_id = c.id
            JOIN slack_users su
              ON su.workspace_id = mem.workspace_id
             AND su.slack_user_id = mem.slack_user_id
            JOIN slack_identity_links sil
              ON sil.workspace_id = w.id AND sil.slack_user_id = mem.slack_user_id
            WHERE w.id = {workspace}::uuid AND w.slack_team_id = 'T_SYN_A'
              AND w.state = 'disabled'
              AND c.id = {channel}::uuid AND c.slack_channel_id = 'C_SYN_A'
              AND c.kind = 'public' AND c.archived = false AND c.collected
              AND ct.approved_scope = 'messages' AND NOT ct.enabled
              AND mem.slack_user_id = 'U_SYN_A' AND mem.state = 'unknown'
              AND mem.source = 'd0_seed'
              AND su.deleted = false AND su.bot_id IS NULL
              AND sil.principal_id = {principal}::uuid
              AND sil.verified_at IS NOT NULL
        )
        AND EXISTS (
            SELECT 1 FROM slack_identity_links
            WHERE principal_id = {principal}::uuid
              AND workspace_id = {workspace}::uuid
              AND slack_user_id = 'U_SYN_A' AND verified_at IS NOT NULL
        )
        AND NOT EXISTS (
            SELECT 1 FROM messages m
            WHERE m.workspace_id = {workspace}::uuid
              AND m.channel_id = {channel}::uuid
              AND (m.source_team_id <> 'T_SYN_A'
                   OR m.source_channel_id <> 'C_SYN_A')
        )
    """.strip()


def ensure_synthetic_review_preconditions(
    connection: PgConnection, *, psql_binary: str
) -> None:
    """Read-only check; unlike restore's gate helper this never closes access."""

    sql = (
        "-- slacklogger-synthetic-review-preflight\n"
        f"SELECT CASE WHEN ({_synthetic_review_state_predicate()}) "
        "THEN 'ready' ELSE 'not_ready' END;\n"
    )
    output = _run_psql(connection, sql, psql_binary=psql_binary).strip()
    if output != "ready":
        raise fail(
            "synthetic_review_precondition_failed",
            "The restore target is not in the expected quarantined synthetic state.",
        )


def synthetic_review_activation_sql(session_id: str, token_digest_hex: str) -> str:
    """Build the single atomic policy/session/app-gate transition for fixture A."""

    try:
        parsed_session_id = uuid.UUID(session_id)
    except (ValueError, AttributeError) as exc:
        raise fail("configuration_invalid", "The recovery session identifier is invalid.") from exc
    if str(parsed_session_id) != session_id:
        raise fail("configuration_invalid", "The recovery session identifier is invalid.")
    if not re.fullmatch(r"[0-9a-f]{64}", token_digest_hex):
        raise fail("configuration_invalid", "The recovery session digest is invalid.")

    workspace = _static_sql_literal(SYNTHETIC_REVIEW_WORKSPACE_ID)
    channel = _static_sql_literal(SYNTHETIC_REVIEW_CHANNEL_ID)
    principal = _static_sql_literal(SYNTHETIC_REVIEW_PRINCIPAL_ID)
    quarantine_guard = _synthetic_review_state_predicate()
    return rf"""
\set review_session_id {session_id}
\set review_token_digest_hex {token_digest_hex}
BEGIN;
SET LOCAL search_path = public;
REVOKE CONNECT ON DATABASE {RESTORE_DATABASE} FROM PUBLIC, slacklogger_app;
LOCK TABLE principals, sessions, identity_links, workspaces, slack_users,
    slack_identity_links, channels, collection_targets, memberships, channel_grants,
    messages, deletion_tombstones, files, message_files,
    file_object_uuid_allocations, file_object_retirements, file_object_uuid_registry,
    embeddings, embedding_models, jobs IN SHARE ROW EXCLUSIVE MODE;
DO $review_guard$
BEGIN
    IF NOT ({quarantine_guard}) THEN
        RAISE EXCEPTION 'synthetic recovery precondition failed';
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM files f
        JOIN message_files mf ON mf.file_id = f.id
        JOIN messages m ON m.id = mf.message_id
        WHERE f.workspace_id = {workspace}::uuid
          AND f.state = 'pending' AND f.object_ref IS NOT NULL
          AND f.crypto_format = 'age-v1'
          AND f.key_version = 'd0-age-x25519-v1'
          AND m.workspace_id = {workspace}::uuid
          AND m.channel_id = {channel}::uuid
          AND m.source_team_id = 'T_SYN_A'
          AND m.source_channel_id = 'C_SYN_A'
          AND m.state = 'visible'
          AND NOT EXISTS (
              SELECT 1 FROM deletion_tombstones t
              WHERE t.workspace_id = m.workspace_id
                AND t.channel_id = m.channel_id AND t.source_ts = m.source_ts
          )
          AND EXISTS (
              SELECT 1 FROM file_object_uuid_allocations a
              WHERE a.workspace_id = f.workspace_id
                AND a.object_ref = f.object_ref AND a.owner_file_id = f.id
          )
          AND NOT EXISTS (
              SELECT 1 FROM file_object_retirements r
              WHERE r.file_id = f.id AND r.object_ref = f.object_ref
          )
          AND NOT EXISTS (
              SELECT 1 FROM file_object_uuid_registry r
              WHERE r.workspace_id = f.workspace_id AND r.object_ref = f.object_ref
          )
    ) THEN
        RAISE EXCEPTION 'no current verified synthetic attachment is eligible';
    END IF;
END
$review_guard$;
DO $review_open$
DECLARE
    affected_rows bigint;
BEGIN
    UPDATE principals SET status = 'enabled', authz_epoch = authz_epoch + 1
    WHERE id = {principal}::uuid AND status = 'disabled';
    GET DIAGNOSTICS affected_rows = ROW_COUNT;
    IF affected_rows <> 1 THEN RAISE EXCEPTION 'synthetic principal scope mismatch'; END IF;

    UPDATE workspaces SET state = 'enabled', policy_generation = policy_generation + 1
    WHERE id = {workspace}::uuid AND slack_team_id = 'T_SYN_A' AND state = 'disabled';
    GET DIAGNOSTICS affected_rows = ROW_COUNT;
    IF affected_rows <> 1 THEN RAISE EXCEPTION 'synthetic workspace scope mismatch'; END IF;

    UPDATE collection_targets SET enabled = true, checked_at = clock_timestamp()
    WHERE workspace_id = {workspace}::uuid AND channel_id = {channel}::uuid
      AND approved_scope = 'messages' AND NOT enabled;
    GET DIAGNOSTICS affected_rows = ROW_COUNT;
    IF affected_rows <> 1 THEN RAISE EXCEPTION 'synthetic channel scope mismatch'; END IF;

    UPDATE memberships
    SET state = 'active', checked_at = clock_timestamp(),
        fresh_until = clock_timestamp() + interval '{SYNTHETIC_REVIEW_TOKEN_DAYS} days',
        generation = generation + 1, source = 'd0_seed'
    WHERE workspace_id = {workspace}::uuid AND channel_id = {channel}::uuid
      AND slack_user_id = 'U_SYN_A' AND state = 'unknown' AND source = 'd0_seed';
    GET DIAGNOSTICS affected_rows = ROW_COUNT;
    IF affected_rows <> 1 THEN RAISE EXCEPTION 'synthetic membership scope mismatch'; END IF;

    UPDATE files f SET state = 'ready', updated_at = clock_timestamp()
    WHERE f.workspace_id = {workspace}::uuid AND f.state = 'pending'
      AND f.object_ref IS NOT NULL AND f.crypto_format = 'age-v1'
      AND f.key_version = 'd0-age-x25519-v1'
      AND EXISTS (
          SELECT 1 FROM message_files mf
          JOIN messages m ON m.id = mf.message_id
          WHERE mf.file_id = f.id AND m.workspace_id = {workspace}::uuid
            AND m.channel_id = {channel}::uuid
            AND m.source_team_id = 'T_SYN_A'
            AND m.source_channel_id = 'C_SYN_A'
            AND m.state = 'visible'
            AND NOT EXISTS (
                SELECT 1 FROM deletion_tombstones t
                WHERE t.workspace_id = m.workspace_id
                  AND t.channel_id = m.channel_id AND t.source_ts = m.source_ts
            )
      )
      AND EXISTS (
          SELECT 1 FROM file_object_uuid_allocations a
          WHERE a.workspace_id = f.workspace_id
            AND a.object_ref = f.object_ref AND a.owner_file_id = f.id
      )
      AND NOT EXISTS (
          SELECT 1 FROM file_object_retirements r
          WHERE r.file_id = f.id AND r.object_ref = f.object_ref
      )
      AND NOT EXISTS (
          SELECT 1 FROM file_object_uuid_registry r
          WHERE r.workspace_id = f.workspace_id AND r.object_ref = f.object_ref
      );
    GET DIAGNOSTICS affected_rows = ROW_COUNT;
    IF affected_rows < 1 THEN RAISE EXCEPTION 'no verified synthetic attachment was reopened'; END IF;
END
$review_open$;
-- pg_restore uses --no-privileges, so restore the existing D0 app ACLs only
-- inside this explicit fixed-scope review transaction. Keep UUID history
-- tables owner-maintained exactly as the migrations do.
GRANT USAGE ON SCHEMA public TO slacklogger_app;
GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO slacklogger_app;
GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO slacklogger_app;
REVOKE UPDATE, DELETE, TRUNCATE ON file_object_uuid_allocations FROM slacklogger_app;
REVOKE UPDATE, DELETE, TRUNCATE ON file_object_uuid_registry FROM slacklogger_app;
INSERT INTO sessions (id, principal_id, token_digest, expires_at, revoked_at)
VALUES (:'review_session_id'::uuid, {principal}::uuid,
        decode(:'review_token_digest_hex', 'hex'),
        clock_timestamp() + interval '{SYNTHETIC_REVIEW_TOKEN_DAYS} days', NULL);
GRANT CONNECT ON DATABASE {RESTORE_DATABASE} TO slacklogger_app;
DO $review_final$
BEGIN
    IF EXISTS (SELECT 1 FROM principals
               WHERE status = 'enabled' AND id <> {principal}::uuid)
       OR EXISTS (SELECT 1 FROM workspaces
                  WHERE state = 'enabled' AND id <> {workspace}::uuid)
       OR EXISTS (SELECT 1 FROM collection_targets
                  WHERE enabled AND NOT (workspace_id = {workspace}::uuid
                                         AND channel_id = {channel}::uuid))
       OR EXISTS (SELECT 1 FROM memberships
                  WHERE state = 'active'
                    AND NOT (workspace_id = {workspace}::uuid
                             AND channel_id = {channel}::uuid
                             AND slack_user_id = 'U_SYN_A'))
       OR EXISTS (SELECT 1 FROM sessions
                  WHERE revoked_at IS NULL AND principal_id <> {principal}::uuid)
       OR EXISTS (SELECT 1 FROM files f
                  WHERE f.state = 'ready'
                    AND (f.workspace_id <> {workspace}::uuid
                         OR NOT EXISTS (
                             SELECT 1 FROM message_files mf
                             JOIN messages m ON m.id = mf.message_id
                             WHERE mf.file_id = f.id
                               AND m.workspace_id = {workspace}::uuid
                               AND m.channel_id = {channel}::uuid
                               AND m.source_team_id = 'T_SYN_A'
                               AND m.source_channel_id = 'C_SYN_A'
                               AND m.state = 'visible'
                               AND NOT EXISTS (
                                   SELECT 1 FROM deletion_tombstones t
                                   WHERE t.workspace_id = m.workspace_id
                                     AND t.channel_id = m.channel_id
                                     AND t.source_ts = m.source_ts
                               )
                         )
                         OR EXISTS (
                             SELECT 1 FROM file_object_retirements r
                             WHERE r.file_id = f.id AND r.object_ref = f.object_ref
                         )
                         OR EXISTS (
                             SELECT 1 FROM file_object_uuid_registry r
                             WHERE r.workspace_id = f.workspace_id
                               AND r.object_ref = f.object_ref
                         )))
       OR EXISTS (SELECT 1 FROM embeddings WHERE state = 'ready')
       OR EXISTS (SELECT 1 FROM embedding_models WHERE state <> 'disabled')
       OR EXISTS (SELECT 1 FROM jobs WHERE state IN ('queued', 'running', 'retry_wait'))
       OR NOT EXISTS (
           SELECT 1 FROM sessions
           WHERE id = '{session_id}'::uuid AND principal_id = {principal}::uuid
             AND revoked_at IS NULL AND expires_at > clock_timestamp()
       )
       OR has_database_privilege('slacklogger_app', current_database(), 'CONNECT') IS FALSE
       OR EXISTS (
           SELECT 1 FROM pg_database d
           CROSS JOIN LATERAL pg_catalog.aclexplode(
               COALESCE(d.datacl, pg_catalog.acldefault('d', d.datdba))
           ) acl
           WHERE d.datname = current_database()
             AND acl.grantee = 0 AND acl.privilege_type = 'CONNECT'
       ) THEN
        RAISE EXCEPTION 'synthetic review final state mismatch';
    END IF;
END
$review_final$;
COMMIT;
""".strip() + "\n"


def _run_psql_bounded(
    connection: PgConnection,
    sql: str,
    *,
    psql_binary: str,
    timeout: int,
    max_output_bytes: int,
) -> str:
    """Run a metadata query while bounding captured stdout and elapsed time."""

    try:
        process = subprocess.Popen(
            [
                psql_binary,
                "-X",
                "-q",
                "-v",
                "ON_ERROR_STOP=1",
                "--dbname",
                connection.database,
                "--tuples-only",
                "--no-align",
            ],
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=connection.pg_env(),
        )
    except OSError as exc:
        raise fail("database_tool_failed", "The local PostgreSQL tool failed.") from exc
    assert process.stdin is not None and process.stdout is not None
    selector = selectors.DefaultSelector()
    output = bytearray()
    deadline = time.monotonic() + timeout
    try:
        process.stdin.write(sql.encode("utf-8"))
        process.stdin.close()
        selector.register(process.stdout, selectors.EVENT_READ)
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise fail("database_tool_failed", "The local PostgreSQL tool timed out.")
            if not selector.select(remaining):
                raise fail("database_tool_failed", "The local PostgreSQL tool timed out.")
            chunk = os.read(process.stdout.fileno(), 64 * 1024)
            if not chunk:
                break
            output.extend(chunk)
            if len(output) > max_output_bytes:
                raise fail(
                    "object_snapshot_too_large",
                    "The database object snapshot exceeds its bound.",
                )
        remaining = max(0.0, deadline - time.monotonic())
        try:
            return_code = process.wait(timeout=remaining)
        except subprocess.TimeoutExpired as exc:
            raise fail("database_tool_failed", "The local PostgreSQL tool timed out.") from exc
        if return_code != 0:
            raise fail("database_tool_failed", "The local PostgreSQL tool failed.")
        try:
            return output.decode("utf-8", "strict")
        except UnicodeDecodeError as exc:
            raise fail("database_tool_failed", "The local PostgreSQL tool returned invalid output.") from exc
    except RecoveryError:
        _terminate(process)
        raise
    except (BrokenPipeError, OSError, subprocess.SubprocessError) as exc:
        _terminate(process)
        raise fail("database_tool_failed", "The local PostgreSQL tool failed.") from exc
    finally:
        selector.close()
        if process.poll() is None:
            _terminate(process)
        try:
            process.stdin.close()
        except OSError:
            pass
        try:
            process.stdout.close()
        except OSError:
            pass


PROFILE_IDENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]{0,62}$")
MAX_PROFILE_TABLES = 512
MAX_PROFILE_OUTPUT_BYTES = 256 * 1024
PROFILE_STATE_KEYS = frozenset(
    {
        "server_version_num",
        "migration_version",
        "migration_count",
        "tables",
        "tables_sha256",
    }
)


def _pg_major_from_version_line(line: str) -> int:
    match = re.search(r"PostgreSQL\)\s+([0-9]+)", line)
    if match is None:
        raise _process_error("tool_version_failed")
    return int(match.group(1))


def _profile_rows(
    connection: PgConnection,
    sql: str,
    *,
    psql_binary: str,
    timeout: int,
) -> list[list[str]]:
    output = _run_psql_bounded(
        connection,
        sql,
        psql_binary=psql_binary,
        timeout=timeout,
        max_output_bytes=MAX_PROFILE_OUTPUT_BYTES,
    )
    return [line.split("|") for line in output.splitlines() if line.strip()]


_TABLE_LIST_SQL = (
    "SELECT n.nspname, c.relname FROM pg_catalog.pg_class c "
    "JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace "
    "WHERE c.relkind IN ('r', 'p') "
    "AND n.nspname NOT IN ('pg_catalog', 'information_schema') "
    "AND left(n.nspname, 3) <> 'pg_' "
    "ORDER BY 1, 2;\n"
)


def _table_count_sql(tables: Sequence[tuple[str, str]]) -> str:
    """Per-table row counts only.  Row contents are never selected or hashed."""

    parts = [
        f"SELECT '{schema}.{table}', count(*) FROM \"{schema}\".\"{table}\""
        for schema, table in tables
    ]
    return "\nUNION ALL\n".join(parts) + ";\n"


def collect_profile_state(
    connection: PgConnection,
    *,
    psql_binary: str,
    timeout: int = DEFAULT_TIMEOUT_SECONDS,
) -> dict[str, Any]:
    """Read read-only migration, server and per-table row-count state for a profile.

    Only counts leave PostgreSQL; row contents are never selected or hashed here,
    so the plaintext manifest cannot be used to test guesses about message bodies.
    """

    version_rows = _profile_rows(
        connection, "SELECT current_setting('server_version_num');\n",
        psql_binary=psql_binary, timeout=timeout,
    )
    if len(version_rows) != 1 or len(version_rows[0]) != 1 or not version_rows[0][0].isdigit():
        raise fail("profile_state_invalid", "The PostgreSQL server version is invalid.")
    server_version_num = int(version_rows[0][0])
    if not (PROFILE_PG_MAJOR * 10000 <= server_version_num < (PROFILE_PG_MAJOR + 1) * 10000):
        raise fail("profile_state_invalid", "The PostgreSQL server major version is not allowed.")
    migration_rows = _profile_rows(
        connection,
        "SELECT coalesce(max(version), -1), count(*) FROM _sqlx_migrations WHERE success;\n",
        psql_binary=psql_binary,
        timeout=timeout,
    )
    if (
        len(migration_rows) != 1
        or len(migration_rows[0]) != 2
        or not re.fullmatch(r"-?[0-9]+", migration_rows[0][0])
        or not migration_rows[0][1].isdigit()
    ):
        raise fail("profile_state_invalid", "The migration state is invalid.")
    listing = _profile_rows(connection, _TABLE_LIST_SQL, psql_binary=psql_binary, timeout=timeout)
    tables: list[tuple[str, str]] = []
    for fields in listing:
        if (
            len(fields) != 2
            or not PROFILE_IDENT_RE.fullmatch(fields[0])
            or not PROFILE_IDENT_RE.fullmatch(fields[1])
        ):
            raise fail("profile_state_invalid", "The table inventory is invalid.")
        tables.append((fields[0], fields[1]))
    if not tables or len(tables) > MAX_PROFILE_TABLES:
        raise fail("profile_state_invalid", "The table inventory is out of bounds.")
    count_rows = _profile_rows(
        connection, _table_count_sql(tables), psql_binary=psql_binary, timeout=timeout
    )
    digests: list[dict[str, Any]] = []
    for fields in count_rows:
        if len(fields) != 2 or not fields[1].isdigit():
            raise fail("profile_state_invalid", "The table count output is invalid.")
        digests.append({"table": fields[0], "rows": int(fields[1])})
    digests.sort(key=lambda item: item["table"])
    expected_names = sorted(f"{schema}.{table}" for schema, table in tables)
    if [item["table"] for item in digests] != expected_names:
        raise fail("profile_state_invalid", "The table count output does not match the inventory.")
    count_bytes = json.dumps(digests, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return {
        "server_version_num": server_version_num,
        "migration_version": int(migration_rows[0][0]),
        "migration_count": int(migration_rows[0][1]),
        "tables": digests,
        "tables_sha256": hashlib.sha256(count_bytes).hexdigest(),
    }


def _validate_profile_info(value: Any, *, expected_name: str | None) -> dict[str, Any]:
    """Reject a manifest profile block that is not in the fixed schema."""

    required = {
        "name",
        "pg_major",
        "pg_dump_major",
        "server_version_num",
        "migration_version",
        "migration_count",
        "recipient_sha256",
        "tables",
        "tables_sha256",
        "writers_quiesced_attested",
        "plaintext_written",
    }
    if not isinstance(value, dict) or set(value) != required:
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    if value["name"] not in {PROFILE_K22, PROFILE_SCRATCH} or (expected_name and value["name"] != expected_name):
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    if value["pg_major"] != PROFILE_PG_MAJOR or value["pg_dump_major"] != PROFILE_PG_MAJOR:
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    if value["writers_quiesced_attested"] is not True or value["plaintext_written"] is not False:
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    for key in ("server_version_num", "migration_count"):
        if isinstance(value[key], bool) or not isinstance(value[key], int) or value[key] < 0:
            raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    if isinstance(value["migration_version"], bool) or not isinstance(value["migration_version"], int):
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    if not isinstance(value["recipient_sha256"], str) or not SHA256_RE.fullmatch(value["recipient_sha256"]):
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    if not isinstance(value["tables_sha256"], str) or not SHA256_RE.fullmatch(value["tables_sha256"]):
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    tables = value["tables"]
    if not isinstance(tables, list) or not tables or len(tables) > MAX_PROFILE_TABLES:
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    for item in tables:
        if (
            not isinstance(item, dict)
            or set(item) != {"table", "rows"}
            or not isinstance(item["table"], str)
            or not re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]{0,62}\.[A-Za-z_][A-Za-z0-9_]{0,62}", item["table"])
            or isinstance(item["rows"], bool)
            or not isinstance(item["rows"], int)
            or item["rows"] < 0
        ):
            raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    return value


def _profile_state_matches(state: dict[str, Any], expected: dict[str, Any]) -> bool:
    return (
        state["migration_version"] == expected["migration_version"]
        and state["migration_count"] == expected["migration_count"]
        and state["tables"] == expected["tables"]
        and state["tables_sha256"] == expected["tables_sha256"]
        and state["server_version_num"] // 10000 == expected["server_version_num"] // 10000
    )


def verify_restored_profile(
    connection: PgConnection,
    expected: dict[str, Any],
    *,
    psql_binary: str,
    timeout: int = DEFAULT_TIMEOUT_SECONDS,
) -> None:
    """Compare the restored database with the manifest before quarantine."""

    state = collect_profile_state(connection, psql_binary=psql_binary, timeout=timeout)
    if not _profile_state_matches(state, expected):
        raise fail(
            "restore_verification_failed",
            "The restored database does not match the backup manifest.",
        )


def ensure_target_empty(connection: PgConnection, *, psql_binary: str) -> None:
    output = _run_psql(
        connection,
        "SELECT count(*) FROM pg_catalog.pg_class c "
        "JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace "
        "WHERE left(n.nspname, 3) <> 'pg_' "
        "AND n.nspname <> 'information_schema' "
        "AND c.relkind IN ('r','p','v','m','f');\n",
        psql_binary=psql_binary,
    ).strip()
    if not output.isdigit() or int(output) != 0:
        raise fail("restore_target_not_empty", "The restore target must be a new empty database.")


def ensure_restore_gate(connection: PgConnection, *, psql_binary: str) -> None:
    """Close the public application gate and reject concurrent sessions."""

    if connection.profile == PROFILE_D0:
        # The D0 scratch database also revokes the application role, which
        # exists on the dedicated PG16 cluster.
        gate = (
            "REVOKE CONNECT ON DATABASE slacklogger_restore_test FROM PUBLIC;\n"
            "REVOKE CONNECT ON DATABASE slacklogger_restore_test FROM slacklogger_app;\n"
        )
    else:
        # The PG17 scratch cluster has no application role; only PUBLIC is closed.
        gate = f"REVOKE CONNECT ON DATABASE {connection.database} FROM PUBLIC;\n"
    output = _run_psql(
        connection,
        gate
        + "SELECT count(*) FROM pg_catalog.pg_stat_activity "
        "WHERE datname = current_database() AND pid <> pg_backend_pid();\n",
        psql_binary=psql_binary,
    ).strip()
    if not output.isdigit() or int(output) != 0:
        raise fail("restore_target_busy", "The restore target has another active session.")


def _version_manifest(
    archive_path: Path,
    archive_size: int,
    archive_sha256: str,
    versions: ToolVersions,
    ledger_info: dict[str, Any] | None,
    object_bundle_info: dict[str, Any] | None = None,
    profile_info: dict[str, Any] | None = None,
) -> dict[str, Any]:
    manifest = {
        "schema": MANIFEST_SCHEMA,
        "tool": TOOL_NAME,
        "tool_version": TOOL_VERSION,
        "backup_file": archive_path.name,
        "encrypted_bytes": archive_size,
        "encrypted_sha256": archive_sha256,
        "pg_dump_format": "custom",
        "pg_dump_version": versions.pg_dump,
        "age_version": versions.age,
        "quarantine_required": True,
        "created_at": datetime.now(timezone.utc).replace(microsecond=0).isoformat(),
        "deletion_ledger": ledger_info,
    }
    if object_bundle_info is not None:
        manifest["object_bundle"] = object_bundle_info
    if profile_info is not None:
        manifest["profile"] = profile_info
    return manifest


def manifest_path_for(archive_path: Path) -> Path:
    return Path(f"{archive_path}.manifest.json")


def write_manifest(archive_path: Path, manifest: dict[str, Any]) -> None:
    encoded = json.dumps(manifest, ensure_ascii=False, sort_keys=True, indent=2).encode("utf-8") + b"\n"
    _write_atomic_bytes(manifest_path_for(archive_path), encoded)


def read_manifest(archive_path: Path, manifest_path: Path | None = None) -> dict[str, Any]:
    path = manifest_path or manifest_path_for(archive_path)
    try:
        metadata = path.lstat()
        if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
            raise OSError
        value = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError, RecursionError) as exc:
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.") from exc
    if not isinstance(value, dict):
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    required = ("schema", "tool", "tool_version", "backup_file", "encrypted_bytes", "encrypted_sha256", "pg_dump_format", "age_version", "quarantine_required")
    if any(key not in value for key in required):
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    if value["schema"] != MANIFEST_SCHEMA or value["tool"] != TOOL_NAME or value["tool_version"] != TOOL_VERSION:
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    if value["pg_dump_format"] != "custom" or value["quarantine_required"] is not True:
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    if not isinstance(value["backup_file"], str) or value["backup_file"] != archive_path.name:
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    if isinstance(value["encrypted_bytes"], bool) or not isinstance(value["encrypted_bytes"], int) or value["encrypted_bytes"] <= 0:
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    if not isinstance(value["encrypted_sha256"], str) or not SHA256_RE.fullmatch(value["encrypted_sha256"]):
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    if not isinstance(value["pg_dump_version"], str) or not SAFE_VERSION_RE.fullmatch(value["pg_dump_version"]):
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    if not isinstance(value["age_version"], str) or not SAFE_VERSION_RE.fullmatch(value["age_version"]):
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    ledger_info = value.get("deletion_ledger")
    if (
        not isinstance(ledger_info, dict)
        or ledger_info.get("required_for_restore") is not True
        or isinstance(ledger_info.get("bytes"), bool)
        or not isinstance(ledger_info.get("bytes"), int)
        or ledger_info["bytes"] <= 0
        or not isinstance(ledger_info.get("sha256"), str)
        or not SHA256_RE.fullmatch(ledger_info["sha256"])
    ):
        raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    object_info = value.get("object_bundle")
    if object_info is not None:
        if (
            not isinstance(object_info, dict)
            or set(object_info)
            != {"bytes", "sha256", "required_for_restore"}
            or object_info.get("required_for_restore") is not True
            or isinstance(object_info.get("bytes"), bool)
            or not isinstance(object_info.get("bytes"), int)
            or object_info["bytes"] <= 0
            or object_info["bytes"] > object_bundle.MAX_BUNDLE_BYTES
            or not isinstance(object_info.get("sha256"), str)
            or not re.fullmatch(r"[0-9a-f]{64}", object_info["sha256"])
        ):
            raise fail("manifest_invalid", "The recovery manifest is invalid or unavailable.")
    if value.get("profile") is not None:
        _validate_profile_info(value["profile"], expected_name=None)
    return value


def verify_manifest(archive_path: Path, manifest_path: Path | None = None) -> dict[str, Any]:
    manifest = read_manifest(archive_path, manifest_path)
    size, digest = _sha256_file(archive_path)
    if size != manifest["encrypted_bytes"] or digest.lower() != manifest["encrypted_sha256"].lower():
        raise fail("manifest_mismatch", "The encrypted backup does not match its manifest.")
    try:
        with archive_path.open("rb") as stream:
            prefix = stream.read(len(b"age-encryption.org/v1"))
    except OSError as exc:
        raise fail("input_unavailable", "The encrypted backup is unavailable.") from exc
    if prefix != b"age-encryption.org/v1":
        raise fail("input_invalid", "The recovery input is not an age backup.")
    object_info = manifest.get("object_bundle")
    if object_info is not None:
        bundle_path = Path(f"{archive_path}.objects.tar.age")
        try:
            object_bundle.verify_bundle_file(
                bundle_path,
                expected_size=object_info["bytes"],
                expected_sha256=object_info["sha256"],
            )
        except object_bundle.BundleError as exc:
            raise _object_bundle_failure(exc) from exc
    return manifest


def _terminate(process: subprocess.Popen[bytes]) -> None:
    try:
        if process.poll() is None:
            process.kill()
        process.wait(timeout=10)
    except (OSError, subprocess.SubprocessError):
        pass


def _age_env(connection: PgConnection | None) -> dict[str, str]:
    """Environment for age: PATH and locale, plus the profile's private TMPDIR."""

    env = {"PATH": os.environ.get("PATH", ""), "LC_ALL": "C"}
    if connection is not None and connection.tmpdir is not None:
        env["TMPDIR"] = connection.tmpdir
    return env


def _verify_age_decryption(
    archive_path: Path,
    identity_path: Path,
    *,
    age_binary: str,
    timeout: int,
    connection: PgConnection | None = None,
) -> None:
    """Authenticate the complete age stream before opening pg_restore.

    Age may emit authenticated chunks before it discovers a final integrity
    failure. Sending this first pass to DEVNULL ensures pg_restore cannot
    commit a dump from a truncated or tampered stream. No decrypted bytes are
    written to a file.
    """

    age_env = _age_env(connection)
    try:
        encrypted = archive_path.open("rb")
    except OSError as exc:
        raise fail("input_unavailable", "The encrypted backup is unavailable.") from exc
    decrypt: subprocess.Popen[bytes] | None = None
    try:
        decrypt = subprocess.Popen(
            [age_binary, "--decrypt", "--identity", str(identity_path)],
            stdin=encrypted,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env=age_env,
        )
        try:
            decrypt_code = decrypt.wait(timeout=timeout)
        except subprocess.TimeoutExpired as exc:
            _terminate(decrypt)
            raise fail("pipeline_timeout", "The restore authentication timed out.") from exc
        if decrypt_code != 0:
            raise fail("restore_authentication_failed", "The encrypted restore authentication failed.")
    except RecoveryError:
        if decrypt is not None:
            _terminate(decrypt)
        raise
    except OSError as exc:
        if decrypt is not None:
            _terminate(decrypt)
        raise fail("restore_authentication_failed", "The encrypted restore authentication failed.") from exc
    finally:
        try:
            encrypted.close()
        except OSError:
            pass


def _run_backup_pipeline(
    output_partial: Path,
    connection: PgConnection,
    recipient: str,
    *,
    pg_dump_binary: str,
    age_binary: str,
    timeout: int,
    extra_dump_args: Sequence[str] = (),
) -> tuple[int, int]:
    pg_env = connection.pg_env()
    age_env = _age_env(connection)
    try:
        dump = subprocess.Popen(
            [
                pg_dump_binary,
                "--format=custom",
                "--no-owner",
                "--no-privileges",
                "--no-tablespaces",
                *extra_dump_args,
            ],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=pg_env,
        )
    except OSError as exc:
        raise _process_error("pg_dump_start_failed") from exc
    assert dump.stdout is not None
    output_fd: int | None = None
    output_identity: tuple[int, int] | None = None
    age: subprocess.Popen[bytes] | None = None
    pump_errors: list[str] = []
    pump_thread: threading.Thread | None = None
    try:
        output_fd = os.open(str(output_partial), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
        output_metadata = os.fstat(output_fd)
        output_identity = (output_metadata.st_dev, output_metadata.st_ino)
        age = subprocess.Popen(
            [age_binary, "--encrypt", "--recipient", recipient],
            stdin=subprocess.PIPE,
            stdout=output_fd,
            stderr=subprocess.DEVNULL,
            env=age_env,
        )
        assert age.stdin is not None

        def pump_dump() -> None:
            prefix = bytearray()
            try:
                while True:
                    chunk = dump.stdout.read(1024 * 1024)
                    if not chunk:
                        break
                    if len(prefix) < 5:
                        prefix.extend(chunk[: 5 - len(prefix)])
                    age.stdin.write(chunk)
                age.stdin.close()
                if bytes(prefix) != b"PGDMP":
                    pump_errors.append("invalid_dump_magic")
            except (BrokenPipeError, OSError):
                pump_errors.append("pipeline_io")
            finally:
                try:
                    dump.stdout.close()
                except OSError:
                    pass

        # Keep the dump stream bounded and inspect only its fixed magic prefix;
        # no plaintext archive is buffered or written to disk.
        pump_thread = threading.Thread(target=pump_dump, name="pg-dump-age-pump", daemon=True)
        pump_thread.start()
        # Popen duplicates the descriptor for the child.  Close the parent's
        # copy immediately so the final file is not held open after age exits.
        os.close(output_fd)
        output_fd = None
        try:
            age_code = age.wait(timeout=timeout)
        except subprocess.TimeoutExpired as exc:
            _terminate(age)
            _terminate(dump)
            raise fail("pipeline_timeout", "The backup pipeline timed out.") from exc
        if age_code != 0:
            _terminate(dump)
            raise fail("pipeline_failed", "The backup encryption pipeline failed.")
        try:
            dump_code = dump.wait(timeout=timeout)
        except subprocess.TimeoutExpired as exc:
            _terminate(dump)
            raise fail("pipeline_timeout", "The backup pipeline timed out.") from exc
        if dump_code != 0:
            raise fail("pipeline_failed", "The PostgreSQL dump failed.")
        if pump_thread is not None:
            pump_thread.join(timeout=10)
            if pump_thread.is_alive() or pump_errors:
                raise fail("pipeline_failed", "The PostgreSQL dump stream was invalid.")
    except RecoveryError:
        if age is not None:
            _terminate(age)
        _terminate(dump)
        if pump_thread is not None:
            pump_thread.join(timeout=10)
        _safe_unlink_owned(output_partial, output_identity)
        raise
    except OSError as exc:
        if age is not None:
            _terminate(age)
        _terminate(dump)
        if pump_thread is not None:
            pump_thread.join(timeout=10)
        _safe_unlink_owned(output_partial, output_identity)
        raise fail("pipeline_failed", "The backup encryption pipeline failed.") from exc
    finally:
        if pump_thread is not None and pump_thread.is_alive():
            _terminate(dump)
            pump_thread.join(timeout=10)
        if dump.stdout is not None:
            dump.stdout.close()
        if output_fd is not None:
            try:
                os.close(output_fd)
            except OSError:
                pass
    if output_identity is None or _path_identity(output_partial) != output_identity:
        _safe_unlink_owned(output_partial, output_identity)
        raise fail("pipeline_failed", "The encrypted backup output changed during creation.")
    return output_identity


def backup(
    output_path: Path,
    recipient_path: Path,
    ledger_path: Path | None = None,
    *,
    object_root: Path | None = None,
    synthetic_quiescent: bool = False,
    timeout: int = DEFAULT_TIMEOUT_SECONDS,
    pg_dump_binary: str | None = None,
    age_binary: str | None = None,
    psql_binary: str | None = None,
    profile: str = PROFILE_D0,
    writers_quiesced: bool = False,
) -> Path:
    require_profile_mode(profile)
    profile_backup = profile != PROFILE_D0
    connection = load_pg_connection(database_role="backup", profile=profile)
    recipient = read_recipient(recipient_path)
    if (object_root is None) != (not synthetic_quiescent):
        raise fail(
            "object_snapshot_requires_quiescence",
            "Object backups require an object root and --quiescent-synthetic.",
        )
    if profile_backup:
        # k22 and scratch backups are DB-only.  Object archives stay on the
        # reviewed D0 path so the production cluster gets no new object handling.
        if object_root is not None or synthetic_quiescent:
            raise fail("profile_object_unsupported", "Object archives are not supported for this profile.")
        if not writers_quiesced:
            raise fail(
                "writers_not_attested",
                "This profile requires --writers-quiesced for the whole backup window.",
            )
        if not output_path.is_absolute() or output_path.suffix != ".age":
            raise fail("destination_invalid", "The backup output must be an absolute .age path.")
        if not _outside_repo(output_path):
            raise fail("destination_invalid", "Backup outputs must be outside the repository.")
        _private_directory(str(output_path.parent), purpose="output")
    output_path = output_path.absolute()
    _ensure_new_destination(output_path)
    _ensure_new_destination(manifest_path_for(output_path))
    bundle_path: Path | None = None
    bundle_partial: Path | None = None
    snapshot: dict[str, Any] | None = None
    bundle_result: object_bundle.BundleResult | None = None
    if object_root is not None:
        bundle_path = Path(f"{output_path}.objects.tar.age")
        bundle_partial = Path(f"{bundle_path}.partial")
        _ensure_new_destination(bundle_path)
        try:
            source_root = object_bundle.validate_root(object_root, REPO_ROOT).resolve(
                strict=True
            )
            output_path.resolve(strict=False).relative_to(source_root)
        except object_bundle.BundleError as exc:
            raise _object_bundle_failure(exc) from exc
        except ValueError:
            pass
        except (OSError, RuntimeError) as exc:
            raise fail("object_root_invalid", "The object-store root is invalid.") from exc
        else:
            raise fail("destination_invalid", "Backup outputs must be outside the object-store root.")
    if ledger_path is None:
        raise fail("ledger_required", "A deletion ledger is required for backup.")
    _entries, ledger_size, ledger_digest = load_deletion_ledger(ledger_path)
    ledger_info: dict[str, Any] = {"bytes": ledger_size, "sha256": ledger_digest, "required_for_restore": True}
    pg_dump_binary = pg_dump_binary or _tool_path("SLACKLOGGER_PG_DUMP", "pg_dump")
    age_binary = age_binary or _tool_path("SLACKLOGGER_AGE", "age")
    if object_root is not None:
        psql_binary = psql_binary or _tool_path("SLACKLOGGER_PSQL", "psql")
        snapshot = load_object_snapshot(connection, psql_binary=psql_binary, timeout=timeout)
    versions = ToolVersions(tool_version(pg_dump_binary), tool_version(age_binary))
    profile_state: dict[str, Any] | None = None
    dump_args: tuple[str, ...] = ()
    if profile_backup:
        if _pg_major_from_version_line(versions.pg_dump) != PROFILE_PG_MAJOR:
            raise fail("tool_version_mismatch", "The pg_dump major version does not match the profile.")
        psql_binary = psql_binary or _tool_path("SLACKLOGGER_PSQL", "psql")
        # Read the migration, server and per-table row-count state before and
        # after the dump.  --serializable-deferrable pins the dump's own
        # snapshot; the two count reads are separate sessions, so a change
        # between them is rejected rather than trusted.
        profile_state = collect_profile_state(connection, psql_binary=psql_binary, timeout=timeout)
        dump_args = ("--serializable-deferrable",)
    partial = Path(f"{output_path}.partial")
    archive_identity: tuple[int, int] | None = None
    archive_partial_identity: tuple[int, int] | None = None
    bundle_published_identity: tuple[int, int] | None = None
    try:
        if object_root is not None and bundle_partial is not None and snapshot is not None:
            try:
                bundle_result = object_bundle.build_bundle(
                    bundle_partial,
                    object_root,
                    snapshot,
                    REPO_ROOT,
                    recipient=recipient,
                    age_binary=age_binary,
                    timeout=timeout,
                )
            except object_bundle.BundleError as exc:
                raise _object_bundle_failure(exc) from exc
        archive_partial_identity = _run_backup_pipeline(
            partial,
            connection,
            recipient,
            pg_dump_binary=pg_dump_binary,
            age_binary=age_binary,
            timeout=timeout,
            extra_dump_args=dump_args,
        )
        size, digest = _sha256_file(partial)
        if size <= 0:
            raise fail("pipeline_failed", "The encrypted backup is empty.")
        _fsync_file(partial)
        if _path_identity(partial) != archive_partial_identity:
            raise fail("pipeline_failed", "The encrypted backup output changed during creation.")
        if profile_state is not None:
            profile_after = collect_profile_state(connection, psql_binary=psql_binary, timeout=timeout)
            if profile_after != profile_state:
                raise fail(
                    "profile_state_changed",
                    "The database changed during the backup window; the backup was not published.",
                )
        if object_root is not None and snapshot is not None and bundle_result is not None:
            assert psql_binary is not None
            after_snapshot = load_object_snapshot(
                connection, psql_binary=psql_binary, timeout=timeout
            )
            try:
                after_snapshot_hash = object_bundle.snapshot_sha256(after_snapshot)
            except object_bundle.BundleError as exc:
                raise _object_bundle_failure(exc) from exc
            if (
                after_snapshot != snapshot
                or after_snapshot_hash != bundle_result.snapshot_sha256
            ):
                raise fail(
                    "object_snapshot_changed",
                    "The object snapshot changed during the backup operation.",
                )
            try:
                object_bundle.verify_source_inventory(
                    object_root,
                    after_snapshot,
                    bundle_result.inventory_sha256,
                    REPO_ROOT,
                )
            except object_bundle.BundleError as exc:
                raise _object_bundle_failure(exc) from exc
        archive_identity = archive_partial_identity
        _atomic_link_rename(partial, output_path)
        object_info: dict[str, Any] | None = None
        if bundle_path is not None and bundle_partial is not None and bundle_result is not None:
            if _path_identity(bundle_partial) != bundle_result.identity:
                raise fail("object_bundle_write_failed", "The encrypted object bundle changed during creation.")
            try:
                object_bundle.verify_bundle_file(
                    bundle_partial,
                    expected_size=bundle_result.size,
                    expected_sha256=bundle_result.sha256,
                )
            except object_bundle.BundleError as exc:
                raise _object_bundle_failure(exc) from exc
            _atomic_link_rename(bundle_partial, bundle_path)
            bundle_published_identity = bundle_result.identity
            object_info = {
                "bytes": bundle_result.size,
                "sha256": bundle_result.sha256,
                "required_for_restore": True,
            }
        profile_info: dict[str, Any] | None = None
        if profile_state is not None:
            profile_info = {
                "name": profile,
                "pg_major": PROFILE_PG_MAJOR,
                "pg_dump_major": _pg_major_from_version_line(versions.pg_dump),
                "server_version_num": profile_state["server_version_num"],
                "migration_version": profile_state["migration_version"],
                "migration_count": profile_state["migration_count"],
                "recipient_sha256": hashlib.sha256(recipient.encode("utf-8")).hexdigest(),
                "tables": profile_state["tables"],
                "tables_sha256": profile_state["tables_sha256"],
                "writers_quiesced_attested": True,
                "plaintext_written": False,
            }
        manifest = _version_manifest(
            output_path, size, digest, versions, ledger_info, object_info, profile_info
        )
        write_manifest(output_path, manifest)
    except RecoveryError:
        _safe_unlink_owned(partial, archive_partial_identity)
        _safe_unlink_owned(output_path, archive_identity)
        if bundle_partial is not None and bundle_result is not None:
            _safe_unlink_owned(bundle_partial, bundle_result.identity)
        if bundle_path is not None:
            _safe_unlink_owned(
                bundle_path,
                bundle_published_identity
                or (bundle_result.identity if bundle_result is not None else None),
            )
        raise
    except OSError as exc:
        _safe_unlink_owned(partial, archive_partial_identity)
        _safe_unlink_owned(output_path, archive_identity)
        if bundle_partial is not None and bundle_result is not None:
            _safe_unlink_owned(bundle_partial, bundle_result.identity)
        if bundle_path is not None:
            _safe_unlink_owned(
                bundle_path,
                bundle_published_identity
                or (bundle_result.identity if bundle_result is not None else None),
            )
        raise fail("backup_failed", "The encrypted backup failed.") from exc
    return output_path


def _run_restore_pipeline(
    archive_path: Path,
    connection: PgConnection,
    identity_path: Path,
    *,
    pg_restore_binary: str,
    age_binary: str,
    timeout: int,
) -> None:
    age_env = _age_env(connection)
    pg_env = connection.pg_env()
    try:
        encrypted = archive_path.open("rb")
    except OSError as exc:
        raise fail("input_unavailable", "The encrypted backup is unavailable.") from exc
    decrypt: subprocess.Popen[bytes] | None = None
    restore: subprocess.Popen[bytes] | None = None
    try:
        decrypt = subprocess.Popen(
            [age_binary, "--decrypt", "--identity", str(identity_path)],
            stdin=encrypted,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env=age_env,
        )
        assert decrypt.stdout is not None
        restore = subprocess.Popen(
            [
                pg_restore_binary,
                "--exit-on-error",
                "--single-transaction",
                "--no-owner",
                "--no-privileges",
                "--no-tablespaces",
                "--no-comments",
                "--dbname",
                connection.database,
            ],
            stdin=decrypt.stdout,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env=pg_env,
        )
        decrypt.stdout.close()
        decrypt.stdout = None
        encrypted.close()
        restore_code = restore.wait(timeout=timeout)
        decrypt_code = decrypt.wait(timeout=timeout)
        if decrypt_code != 0 or restore_code != 0:
            raise fail("restore_pipeline_failed", "The encrypted restore pipeline failed.")
    except subprocess.TimeoutExpired as exc:
        if restore is not None:
            _terminate(restore)
        if decrypt is not None:
            _terminate(decrypt)
        raise fail("pipeline_timeout", "The restore pipeline timed out.") from exc
    except RecoveryError:
        if restore is not None:
            _terminate(restore)
        if decrypt is not None:
            _terminate(decrypt)
        raise
    except OSError as exc:
        if restore is not None:
            _terminate(restore)
        if decrypt is not None:
            _terminate(decrypt)
        raise fail("restore_pipeline_failed", "The encrypted restore pipeline failed.") from exc
    finally:
        try:
            encrypted.close()
        except OSError:
            pass
        if decrypt is not None and decrypt.stdout is not None:
            decrypt.stdout.close()


def restore(
    archive_path: Path,
    identity_path: Path,
    deletion_ledger_path: Path,
    *,
    manifest_path: Path | None = None,
    object_root: Path | None = None,
    object_identity_path: Path | None = None,
    timeout: int = DEFAULT_TIMEOUT_SECONDS,
    pg_restore_binary: str | None = None,
    age_binary: str | None = None,
    psql_binary: str | None = None,
    profile: str = PROFILE_D0,
) -> None:
    require_profile_mode(profile)
    connection = load_pg_connection(database_role="restore", profile=profile)
    refuse_production_restore(connection)
    identity = read_identity(identity_path)
    archive_path = archive_path.absolute()
    manifest = verify_manifest(archive_path, manifest_path)
    profile_info = manifest.get("profile")
    if (profile == PROFILE_D0) != (profile_info is None):
        # A D0 backup is never restored into the PG17 scratch profile, and a
        # PG17 profile backup is never restored through the D0 path.
        raise fail("profile_mismatch", "The backup profile does not match the restore profile.")
    entries, _ledger_size, _ledger_digest = load_deletion_ledger(deletion_ledger_path)
    object_info = manifest.get("object_bundle")
    if profile != PROFILE_D0 and object_info is not None:
        raise fail("profile_object_unsupported", "Object archives are not supported for this profile.")
    initial_object_info = object_info
    if object_info is None and (object_root is not None or object_identity_path is not None):
        raise fail("object_restore_configuration", "Object restore settings do not match this backup.")
    if object_info is not None and (object_root is None or object_identity_path is None):
        raise fail(
            "object_restore_required",
            "This backup includes encrypted objects; an object root and separate identity are required.",
        )
    object_identity: str | None = None
    if object_identity_path is not None:
        object_identity = read_identity(object_identity_path)
    pg_restore_binary = pg_restore_binary or _tool_path("SLACKLOGGER_PG_RESTORE", "pg_restore")
    age_binary = age_binary or _tool_path("SLACKLOGGER_AGE", "age")
    psql_binary = psql_binary or _tool_path("SLACKLOGGER_PSQL", "psql")
    if profile != PROFILE_D0:
        if _pg_major_from_version_line(tool_version(pg_restore_binary)) != PROFILE_PG_MAJOR:
            raise fail("tool_version_mismatch", "The pg_restore major version does not match the profile.")
    stage: object_bundle.StagedBundle | None = None
    try:
        ensure_restore_gate(connection, psql_binary=psql_binary)
        ensure_target_empty(connection, psql_binary=psql_binary)
        _verify_age_decryption(
            archive_path,
            Path(identity),
            age_binary=age_binary,
            timeout=timeout,
            connection=connection,
        )
        # Recheck the archive and any companion bundle after the authentication
        # pass before opening pg_restore's second stream.
        manifest = verify_manifest(archive_path, manifest_path)
        if manifest.get("object_bundle") != initial_object_info or manifest.get("profile") != profile_info:
            raise fail("manifest_mismatch", "The recovery manifest changed during restore.")
        object_info = initial_object_info
        if object_info is not None:
            if object_root is None or object_identity is None:
                raise fail("object_restore_required", "Object restore settings are required.")
            try:
                stage = object_bundle.verify_and_stage(
                    Path(f"{archive_path}.objects.tar.age"),
                    object_root,
                    REPO_ROOT,
                    expected_size=object_info["bytes"],
                    expected_sha256=object_info["sha256"],
                    archive_identity_path=Path(identity),
                    object_identity_path=Path(object_identity),
                    age_binary=age_binary,
                    timeout=timeout,
                )
            except object_bundle.BundleError as exc:
                raise _object_bundle_failure(exc) from exc
        ensure_restore_gate(connection, psql_binary=psql_binary)
        _run_restore_pipeline(
            archive_path,
            connection,
            Path(identity),
            pg_restore_binary=pg_restore_binary,
            age_binary=age_binary,
            timeout=timeout,
        )
        if profile_info is not None:
            # Compare the restored tables before the quarantine UPDATEs change
            # state columns; the manifest counts describe the dumped rows.
            verify_restored_profile(connection, profile_info, psql_binary=psql_binary, timeout=timeout)
        # Quarantine and deletion-ledger reapplication remain one transaction.
        ensure_restore_gate(connection, psql_binary=psql_binary)
        _run_psql(connection, quarantine_sql(entries), psql_binary=psql_binary, timeout=timeout)
        if stage is not None:
            restored_snapshot = load_object_snapshot(
                connection, psql_binary=psql_binary, timeout=timeout
            )
            if restored_snapshot != stage.snapshot:
                raise fail(
                    "object_snapshot_mismatch",
                    "Restored database object metadata does not match the encrypted object bundle.",
                )
            try:
                object_bundle.publish_stage(stage)
            except object_bundle.BundleError as exc:
                raise _object_bundle_failure(exc) from exc
            stage = None
    finally:
        if stage is not None:
            object_bundle.cleanup_stage(stage)


def _validate_review_token_destination(path: Path) -> Path:
    if (
        not path.is_absolute()
        or any(part in (".", "..") for part in path.parts)
        or path.name in {"", ".", ".."}
    ):
        raise fail("key_location", "The synthetic review token path is invalid.")
    try:
        parent = path.parent.resolve(strict=True)
        metadata = parent.stat()
    except (OSError, RuntimeError) as exc:
        raise fail("key_location", "The synthetic review token directory is unavailable.") from exc
    if parent == Path("/") or not stat.S_ISDIR(metadata.st_mode):
        raise fail("key_location", "The synthetic review token directory is invalid.")
    if os.name == "posix" and stat.S_IMODE(metadata.st_mode) != 0o700:
        raise fail("key_permissions", "The synthetic review token directory must be mode 0700.")
    canonical_path = parent / path.name
    if not _outside_repo(canonical_path):
        raise fail("key_location", "Recovery keys must be outside the repository.")
    if _lexists(canonical_path):
        raise fail("destination_exists", "The synthetic review token destination already exists.")
    return canonical_path


def _create_review_token(path: Path) -> tuple[Path, str, str, tuple[int, int]]:
    """Create a fresh private A-principal token without returning its value."""

    token_path = _validate_review_token_destination(path)
    token = f"slk_{secrets.token_hex(32)}"
    token_digest = hashlib.sha256(token.encode("ascii")).hexdigest()
    session_id = str(uuid.uuid4())
    descriptor: int | None = None
    identity: tuple[int, int] | None = None
    try:
        descriptor = os.open(
            token_path,
            os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0),
            0o600,
        )
        metadata = os.fstat(descriptor)
        if not stat.S_ISREG(metadata.st_mode):
            raise OSError("token destination is not a regular file")
        identity = (metadata.st_dev, metadata.st_ino)
        if os.name == "posix":
            os.fchmod(descriptor, 0o600)
        with os.fdopen(descriptor, "wb") as stream:
            descriptor = None
            stream.write(token.encode("ascii"))
            stream.flush()
            os.fsync(stream.fileno())
        directory_fd = os.open(str(token_path.parent), os.O_RDONLY)
        try:
            os.fsync(directory_fd)
        finally:
            os.close(directory_fd)
    except OSError as exc:
        if descriptor is not None:
            try:
                os.close(descriptor)
            except OSError:
                pass
        _safe_unlink_owned(token_path, identity)
        raise fail("synthetic_token_write_failed", "The synthetic review token could not be stored.") from exc
    return token_path, session_id, token_digest, identity


def review_synthetic_scope(
    archive_path: Path,
    identity_path: Path,
    deletion_ledger_path: Path,
    object_root: Path,
    object_identity_path: Path,
    token_path: Path,
    *,
    workspace_id: str,
    channel_id: str,
    principal_id: str,
    confirm_scope: str,
    synthetic_only: bool,
    timeout: int = DEFAULT_TIMEOUT_SECONDS,
    age_binary: str | None = None,
    psql_binary: str | None = None,
) -> Path:
    """Explicitly reopen only the fixed D0 fixture-A API read scope.

    Restore itself remains quarantined. This separate operation revalidates
    the encrypted backup and exact restored object inventory, commits a fresh
    quarantine plus the supplied current deletion ledger, then uses one
    fail-closed transaction to enable only principal/workspace/channel A,
    eligible age-verified attachments, and one new opaque API session.
    """

    require_d0()
    if (
        not synthetic_only
        or workspace_id != SYNTHETIC_REVIEW_WORKSPACE_ID
        or channel_id != SYNTHETIC_REVIEW_CHANNEL_ID
        or principal_id != SYNTHETIC_REVIEW_PRINCIPAL_ID
        or confirm_scope != SYNTHETIC_REVIEW_CONFIRMATION
    ):
        raise fail(
            "synthetic_review_confirmation_required",
            "Review requires explicit confirmation of the fixed D0 fixture-A scope.",
        )

    connection = load_pg_connection(database_role="restore")
    archive_path = archive_path.absolute()
    identity = read_identity(identity_path)
    object_identity = read_identity(object_identity_path)
    manifest = verify_manifest(archive_path)
    object_info = manifest.get("object_bundle")
    if not isinstance(object_info, dict):
        raise fail(
            "object_restore_required",
            "Synthetic review requires the encrypted attachment bundle from this restore.",
        )
    entries, _ledger_size, _ledger_digest = load_deletion_ledger(deletion_ledger_path)
    safe_token_path = _validate_review_token_destination(token_path)
    age_binary = age_binary or _tool_path("SLACKLOGGER_AGE", "age")
    psql_binary = psql_binary or _tool_path("SLACKLOGGER_PSQL", "psql")

    ensure_synthetic_review_preconditions(connection, psql_binary=psql_binary)
    _verify_age_decryption(
        archive_path,
        Path(identity),
        age_binary=age_binary,
        timeout=timeout,
    )
    snapshot = load_object_snapshot(
        connection, psql_binary=psql_binary, timeout=timeout
    )
    if not any(
        row["workspace_id"] == SYNTHETIC_REVIEW_WORKSPACE_ID
        for row in snapshot["files"]
    ):
        raise fail(
            "synthetic_review_attachment_missing",
            "The fixed D0 fixture-A scope has no restorable attachment object.",
        )
    try:
        object_bundle.verify_restored_bundle(
            Path(f"{archive_path}.objects.tar.age"),
            object_root,
            REPO_ROOT,
            snapshot,
            expected_size=object_info["bytes"],
            expected_sha256=object_info["sha256"],
            archive_identity_path=Path(identity),
            object_identity_path=Path(object_identity),
            age_binary=age_binary,
            timeout=timeout,
        )
    except object_bundle.BundleError as exc:
        raise _object_bundle_failure(exc) from exc

    # Apply the latest supplied deletion ledger in a complete quarantine
    # transaction before attempting any explicit scope activation. If any later
    # check or transaction fails, this committed state remains unavailable.
    _run_psql(
        connection,
        quarantine_sql(entries),
        psql_binary=psql_binary,
        timeout=timeout,
    )
    post_ledger_snapshot = load_object_snapshot(
        connection, psql_binary=psql_binary, timeout=timeout
    )
    if post_ledger_snapshot != snapshot:
        raise fail(
            "object_snapshot_mismatch",
            "The restored database object inventory changed during synthetic review.",
        )
    try:
        object_bundle.verify_restored_bundle(
            Path(f"{archive_path}.objects.tar.age"),
            object_root,
            REPO_ROOT,
            post_ledger_snapshot,
            expected_size=object_info["bytes"],
            expected_sha256=object_info["sha256"],
            archive_identity_path=Path(identity),
            object_identity_path=Path(object_identity),
            age_binary=age_binary,
            timeout=timeout,
        )
    except object_bundle.BundleError as exc:
        raise _object_bundle_failure(exc) from exc

    created_token_path: Path | None = None
    created_token_identity: tuple[int, int] | None = None
    try:
        created_token_path, session_id, token_digest, created_token_identity = (
            _create_review_token(safe_token_path)
        )
        _run_psql(
            connection,
            synthetic_review_activation_sql(session_id, token_digest),
            psql_binary=psql_binary,
            timeout=timeout,
        )
    except RecoveryError:
        if created_token_path is not None:
            _safe_unlink_owned(created_token_path, created_token_identity)
        raise
    except OSError as exc:
        if created_token_path is not None:
            _safe_unlink_owned(created_token_path, created_token_identity)
        raise fail("synthetic_token_write_failed", "The synthetic review token could not be stored.") from exc
    return created_token_path


def testkeygen(output_dir: Path, *, synthetic_only: bool, age_keygen_binary: str | None = None) -> tuple[Path, Path]:
    require_d0()
    if not synthetic_only:
        raise fail("synthetic_only_required", "testkeygen requires --synthetic-only.")
    output_dir = output_dir.absolute()
    if not _outside_repo(output_dir):
        raise fail("key_location", "Recovery keys must be outside the repository.")
    if output_dir.exists():
        try:
            metadata = output_dir.lstat()
        except OSError as exc:
            raise fail("destination_invalid", "The key output directory is invalid.") from exc
        if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISDIR(metadata.st_mode):
            raise fail("destination_invalid", "The key output directory is invalid.")
    try:
        output_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        if os.name == "posix":
            os.chmod(output_dir, 0o700)
    except OSError as exc:
        raise fail("destination_invalid", "The key output directory is unavailable.") from exc
    private = output_dir / "synthetic.agekey"
    recipient = output_dir / "synthetic.recipient"
    _ensure_new_destination(private)
    _ensure_new_destination(recipient)
    private_partial = Path(f"{private}.partial")
    keygen = age_keygen_binary or _tool_path("SLACKLOGGER_AGE_KEYGEN", "age-keygen")
    try:
        result = subprocess.run(
            [keygen, "-o", str(private_partial)],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env={"PATH": os.environ.get("PATH", ""), "LC_ALL": "C"},
            check=False,
            timeout=30,
        )
    except (OSError, subprocess.SubprocessError) as exc:
        _safe_unlink(private_partial)
        raise _process_error("keygen_failed") from exc
    if result.returncode != 0:
        _safe_unlink(private_partial)
        raise fail("keygen_failed", "The synthetic key generation failed.")
    try:
        _private_file(private_partial, purpose="")
        # age-keygen writes its informational public-key comment to stderr.
        # Derive the recipient from the generated private file instead of
        # depending on that informational stream.
        try:
            public_result = subprocess.run(
                [keygen, "-y", str(private_partial)],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                env={"PATH": os.environ.get("PATH", ""), "LC_ALL": "C"},
                check=False,
                timeout=30,
            )
        except (OSError, subprocess.SubprocessError) as exc:
            raise fail("keygen_failed", "The synthetic key generation failed.") from exc
        if public_result.returncode != 0:
            raise fail("keygen_failed", "The synthetic key generation failed.")
        lines = public_result.stdout.decode("utf-8", "strict").splitlines()
        candidates = [line.strip() for line in lines if line.strip() and not line.lstrip().startswith("#")]
        if len(candidates) != 1:
            raise fail("keygen_failed", "The synthetic key generation failed.")
        public = candidates[0]
        if not public.startswith("age1") or any(character.isspace() for character in public):
            raise fail("keygen_failed", "The synthetic key generation failed.")
        _atomic_link_rename(private_partial, private)
        _write_atomic_bytes(recipient, (public + "\n").encode("ascii"))
    except RecoveryError:
        _safe_unlink(private_partial)
        _safe_unlink(private)
        _safe_unlink(recipient)
        raise
    except (UnicodeDecodeError, OSError, StopIteration) as exc:
        _safe_unlink(private_partial)
        _safe_unlink(private)
        _safe_unlink(recipient)
        raise fail("keygen_failed", "The synthetic key generation failed.") from exc
    return private, recipient


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="D0 encrypted logical backup and quarantine restore.")
    subparsers = parser.add_subparsers(dest="command", required=True)

    backup_parser = subparsers.add_parser("backup")
    backup_parser.add_argument("--output", type=Path, required=True)
    backup_parser.add_argument("--recipient-file", type=Path, required=True)
    backup_parser.add_argument("--deletion-ledger", type=Path, required=True)
    backup_parser.add_argument("--object-root", type=Path)
    backup_parser.add_argument(
        "--quiescent-synthetic",
        action="store_true",
        help="Attest that all synthetic DB/object writers remain quiesced for this complete-set backup.",
    )
    backup_parser.add_argument(
        "--profile",
        choices=[PROFILE_D0, PROFILE_K22, PROFILE_SCRATCH],
        default=PROFILE_D0,
        help="Connection profile; k22 and pg17-scratch require their own SLACKLOGGER_MODE.",
    )
    backup_parser.add_argument(
        "--writers-quiesced",
        action="store_true",
        help="Required for k22/pg17-scratch: attest that writers stay stopped for the whole backup window.",
    )

    restore_parser = subparsers.add_parser("restore")
    restore_parser.add_argument("--input", type=Path, required=True)
    restore_parser.add_argument("--identity-file", type=Path, required=True)
    restore_parser.add_argument("--deletion-ledger", type=Path, required=True)
    restore_parser.add_argument("--manifest", type=Path)
    restore_parser.add_argument("--object-root", type=Path)
    restore_parser.add_argument("--object-identity-file", type=Path)
    restore_parser.add_argument(
        "--profile",
        choices=[PROFILE_D0, PROFILE_SCRATCH],
        default=PROFILE_D0,
        help="Restore profile; the k22 production cluster is never a restore target.",
    )

    review_parser = subparsers.add_parser(
        "review-synthetic",
        help="Explicitly reopen only the fixed D0 fixture-A API read scope after restore.",
    )
    review_parser.add_argument("--input", type=Path, required=True)
    review_parser.add_argument("--identity-file", type=Path, required=True)
    review_parser.add_argument("--deletion-ledger", type=Path, required=True)
    review_parser.add_argument("--object-root", type=Path, required=True)
    review_parser.add_argument("--object-identity-file", type=Path, required=True)
    review_parser.add_argument("--token-file", type=Path, required=True)
    review_parser.add_argument("--workspace-id", required=True)
    review_parser.add_argument("--channel-id", required=True)
    review_parser.add_argument("--principal-id", required=True)
    review_parser.add_argument("--confirm-scope", required=True)
    review_parser.add_argument("--synthetic-only", action="store_true")

    verify_parser = subparsers.add_parser("manifestverify")
    verify_parser.add_argument("--input", type=Path, required=True)
    verify_parser.add_argument("--manifest", type=Path)

    keygen_parser = subparsers.add_parser("testkeygen")
    keygen_parser.add_argument("--synthetic-only", action="store_true")
    keygen_parser.add_argument("--output-dir", type=Path, required=True)
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = _build_parser()
    args = parser.parse_args(argv)
    try:
        if args.command == "backup":
            backup(
                args.output,
                args.recipient_file,
                args.deletion_ledger,
                object_root=args.object_root,
                synthetic_quiescent=args.quiescent_synthetic,
                profile=args.profile,
                writers_quiesced=args.writers_quiesced,
            )
        elif args.command == "restore":
            restore(
                args.input,
                args.identity_file,
                args.deletion_ledger,
                manifest_path=args.manifest,
                object_root=args.object_root,
                object_identity_path=args.object_identity_file,
                profile=args.profile,
            )
        elif args.command == "review-synthetic":
            require_d0()
            token_path = review_synthetic_scope(
                args.input,
                args.identity_file,
                args.deletion_ledger,
                args.object_root,
                args.object_identity_file,
                args.token_file,
                workspace_id=args.workspace_id,
                channel_id=args.channel_id,
                principal_id=args.principal_id,
                confirm_scope=args.confirm_scope,
                synthetic_only=args.synthetic_only,
            )
            print(f"synthetic-review: fixed D0 scope A authorization enabled; token file: {token_path}")
        elif args.command == "manifestverify":
            require_d0()
            verify_manifest(args.input, args.manifest)
        elif args.command == "testkeygen":
            require_d0()
            testkeygen(args.output_dir, synthetic_only=args.synthetic_only)
        else:
            raise fail("command_invalid", "The recovery command is invalid.")
    except RecoveryError as exc:
        print(exc.message, file=sys.stderr)
        return 2
    except (OSError, ValueError, subprocess.SubprocessError):
        print("The recovery command failed.", file=sys.stderr)
        return 2
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
