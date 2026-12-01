#!/usr/bin/env python3
"""Run the recovery contract against two root-prepared D0 databases.

This runner never creates roles or databases.  The caller must prepare an
isolated source database and a new empty restore database, then provide the
decomposed loopback PG environment expected by ``recovery.py``.  It is
deliberately opt-in because it mutates the restore database.
"""

from __future__ import annotations

import argparse
import os
import stat
import sys
from pathlib import Path
from typing import Sequence


REPO_ROOT = Path(__file__).resolve().parents[2]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from scripts.recovery import recovery as rec  # noqa: E402


def _set_database(database: str) -> str | None:
    previous = os.environ.get("PGDATABASE")
    os.environ["PGDATABASE"] = database
    return previous


def _restore_database(previous: str | None) -> None:
    if previous is None:
        os.environ.pop("PGDATABASE", None)
    else:
        os.environ["PGDATABASE"] = previous


def _quarantine_counts(connection: rec.PgConnection, *, psql_binary: str) -> list[int]:
    sql = """
SET search_path TO public;
SELECT
  (SELECT count(*) FROM sessions WHERE revoked_at IS NULL),
  (SELECT count(*) FROM principals WHERE status <> 'disabled'),
  (SELECT count(*) FROM memberships WHERE state <> 'unknown'),
  (SELECT count(*) FROM channel_grants WHERE expires_at IS NULL OR expires_at > now()),
  (SELECT count(*) FROM collection_targets WHERE enabled),
  (SELECT count(*) FROM workspaces WHERE state <> 'disabled'),
  (SELECT count(*) FROM embedding_models WHERE state = 'ready'),
  (SELECT count(*) FROM embeddings WHERE state = 'ready'),
  (SELECT count(*) FROM jobs WHERE state IN ('queued', 'running', 'retry_wait')),
  (SELECT count(*) FROM files WHERE state = 'ready'),
  (SELECT count(*) FROM deletion_tombstones);
"""
    output = rec._run_psql(connection, sql, psql_binary=psql_binary).strip()
    fields = output.split("|")
    if len(fields) != 11 or any(not field.isdigit() for field in fields):
        raise rec.fail("integration_failed", "The recovery verification query returned invalid output.")
    return [int(field) for field in fields]


def _verify_application_gate(connection: rec.PgConnection, *, psql_binary: str) -> None:
    output = rec._run_psql(
        connection,
        "SELECT has_database_privilege('slacklogger_app', current_database(), 'CONNECT');\n",
        psql_binary=psql_binary,
    ).strip()
    if output != "f":
        raise rec.fail("integration_failed", "The restore database application gate is open.")


def _restored_object_count(root: Path) -> int:
    count = 0
    try:
        for workspace in root.iterdir():
            metadata = workspace.lstat()
            if (
                stat.S_ISLNK(metadata.st_mode)
                or not stat.S_ISDIR(metadata.st_mode)
                or (os.name == "posix" and stat.S_IMODE(metadata.st_mode) != 0o700)
            ):
                raise rec.fail("integration_failed", "The restored object root contains an invalid path.")
            for object_path in workspace.iterdir():
                object_metadata = object_path.lstat()
                if (
                    stat.S_ISLNK(object_metadata.st_mode)
                    or not stat.S_ISREG(object_metadata.st_mode)
                    or (os.name == "posix" and stat.S_IMODE(object_metadata.st_mode) & 0o077)
                    or object_metadata.st_size <= 0
                    or object_metadata.st_size > rec.object_bundle.MAX_OBJECT_CIPHERTEXT_BYTES
                ):
                    raise rec.fail("integration_failed", "A restored encrypted object is invalid.")
                count += 1
    except OSError as exc:
        raise rec.fail("integration_failed", "The restored object root is unavailable.") from exc
    return count


def run(
    *,
    work_dir: Path,
    recipient_file: Path,
    identity_file: Path,
    deletion_ledger: Path,
    source_database: str,
    target_database: str,
    source_object_root: Path | None = None,
    restore_object_root: Path | None = None,
    object_identity_file: Path | None = None,
    quiescent_synthetic: bool = False,
) -> None:
    rec.require_d0()
    if source_database not in rec.BACKUP_DATABASES or target_database != rec.RESTORE_DATABASE:
        raise rec.fail("configuration_invalid", "The integration database names are not allowed.")
    if source_database == target_database:
        raise rec.fail("configuration_invalid", "The source and restore databases must differ.")
    object_args = (source_object_root, restore_object_root, object_identity_file)
    if any(value is not None for value in object_args) and not all(
        value is not None for value in object_args
    ):
        raise rec.fail("configuration_invalid", "All object recovery paths are required together.")
    if source_object_root is not None:
        if not quiescent_synthetic:
            raise rec.fail(
                "object_snapshot_requires_quiescence",
                "Object integration requires --quiescent-synthetic.",
            )
        try:
            rec.object_bundle.validate_root(source_object_root, rec.REPO_ROOT)
            rec.object_bundle.validate_root(
                restore_object_root, rec.REPO_ROOT, require_empty=True
            )
        except rec.object_bundle.BundleError as exc:
            raise rec._object_bundle_failure(exc) from exc
        if source_object_root.resolve() == restore_object_root.resolve():
            raise rec.fail("configuration_invalid", "Source and restore object roots must differ.")
    elif quiescent_synthetic:
        raise rec.fail(
            "configuration_invalid",
            "--quiescent-synthetic is valid only with object-store paths.",
        )
    work_dir = work_dir.absolute()
    if not rec._outside_repo(work_dir):
        raise rec.fail("destination_invalid", "The integration output directory must be outside the repository.")
    try:
        work_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
        os.chmod(work_dir, 0o700)
    except OSError as exc:
        raise rec.fail("destination_invalid", "The integration output directory is unavailable.") from exc
    archive = work_dir / "integration-backup.age"
    previous = os.environ.get("PGDATABASE")
    _set_database(source_database)
    try:
        rec.backup(
            archive,
            recipient_file,
            deletion_ledger,
            object_root=source_object_root,
            synthetic_quiescent=quiescent_synthetic,
        )
        manifest = rec.verify_manifest(archive)
        ledger_entries, _size, _digest = rec.load_deletion_ledger(deletion_ledger)
        ledger_info = manifest.get("deletion_ledger")
        if not isinstance(ledger_info, dict) or ledger_info.get("required_for_restore") is not True:
            raise rec.fail("integration_failed", "The backup manifest does not require the deletion ledger.")
        if source_object_root is not None:
            object_info = manifest.get("object_bundle")
            if (
                not isinstance(object_info, dict)
                or object_info.get("required_for_restore") is not True
            ):
                raise rec.fail(
                    "integration_failed",
                    "The synthetic source did not produce a required encrypted object bundle.",
                )
        _set_database(target_database)
        rec.restore(
            archive,
            identity_file,
            deletion_ledger,
            object_root=restore_object_root,
            object_identity_path=object_identity_file,
        )
        if source_object_root is not None and _restored_object_count(restore_object_root) <= 0:
            raise rec.fail(
                "integration_failed",
                "The synthetic source did not restore any encrypted objects.",
            )
        connection = rec.load_pg_connection(database_role="restore")
        psql_binary = rec._tool_path("SLACKLOGGER_PSQL", "psql")
        _verify_application_gate(connection, psql_binary=psql_binary)
        counts = _quarantine_counts(connection, psql_binary=psql_binary)
        if any(counts[index] != 0 for index in range(10)):
            raise rec.fail("integration_failed", "The restored database is not quarantined.")
        if counts[10] < len(ledger_entries):
            raise rec.fail("integration_failed", "The deletion ledger was not reapplied.")
    finally:
        _restore_database(previous)


def _parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="Opt-in isolated D0 recovery integration runner.")
    parser.add_argument("--run", action="store_true", help="Allow the runner to mutate the prepared restore database.")
    parser.add_argument("--synthetic-only", action="store_true", help="Confirm that both databases contain synthetic D0 data.")
    parser.add_argument("--work-dir", type=Path, required=True)
    parser.add_argument("--recipient-file", type=Path, required=True)
    parser.add_argument("--identity-file", type=Path, required=True)
    parser.add_argument("--deletion-ledger", type=Path, required=True)
    parser.add_argument("--source-database", default="slacklogger_dev")
    parser.add_argument("--target-database", default=rec.RESTORE_DATABASE)
    parser.add_argument("--source-object-root", type=Path)
    parser.add_argument("--restore-object-root", type=Path)
    parser.add_argument("--object-identity-file", type=Path)
    parser.add_argument("--quiescent-synthetic", action="store_true")
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = _parser().parse_args(argv)
    try:
        if not args.run or not args.synthetic_only:
            raise rec.fail("synthetic_only_required", "The integration runner requires --run and --synthetic-only.")
        run(
            work_dir=args.work_dir,
            recipient_file=args.recipient_file,
            identity_file=args.identity_file,
            deletion_ledger=args.deletion_ledger,
            source_database=args.source_database,
            target_database=args.target_database,
            source_object_root=args.source_object_root,
            restore_object_root=args.restore_object_root,
            object_identity_file=args.object_identity_file,
            quiescent_synthetic=args.quiescent_synthetic,
        )
    except rec.RecoveryError as exc:
        print(exc.message, file=sys.stderr)
        return 2
    except (OSError, ValueError):
        print("The recovery integration failed.", file=sys.stderr)
        return 2
    print("Recovery integration passed.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
