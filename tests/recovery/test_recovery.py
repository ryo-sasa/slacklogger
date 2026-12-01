from __future__ import annotations

import hashlib
import contextlib
import io
import json
import os
import stat
import subprocess
import sys
import tempfile
import textwrap
import unittest
from pathlib import Path
from unittest.mock import patch


REPO_ROOT = Path(__file__).resolve().parents[2]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from scripts.recovery import recovery as rec  # noqa: E402


WORKSPACE_ID = "11111111-1111-4111-8111-111111111111"
CHANNEL_ID = "22222222-2222-4222-8222-222222222222"
FILE_ID = "33333333-3333-4333-8333-333333333333"
OBJECT_ID = "44444444-4444-4444-8444-444444444444"


class RecoveryUnitTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="slacklogger-recovery-test-"))
        self.bin = self.tmp / "bin"
        self.bin.mkdir()
        self.capture = self.tmp / "psql-input.bin"
        self.restore_args = self.tmp / "pg-restore-args.txt"
        self.object_snapshot = {
            "schema": "slacklogger-object-snapshot-v1",
            "files": [],
            "allocations": [],
            "retirements": [],
            "registry": [],
        }
        self._old_env = {name: os.environ.get(name) for name in (
            "SLACKLOGGER_MODE", "PGHOST", "PGPORT", "PGDATABASE", "PGUSER",
            "PGPASSWORD",
        )}
        os.environ.update({
            "SLACKLOGGER_MODE": "d0",
            "PGHOST": "127.0.0.1",
            "PGPORT": "55432",
            "PGDATABASE": "slacklogger_dev",
            "PGUSER": "slacklogger_owner",
            "PGPASSWORD": "synthetic-test-password",
        })
        self.recipient = self.tmp / "recipient"
        self.recipient.write_text("age1syntheticrecipient\n", encoding="ascii")
        self.recipient.chmod(0o600)
        self.identity = self.tmp / "identity"
        self.identity.write_text("AGE-SECRET-KEY-1SYNTHETIC\n", encoding="ascii")
        self.identity.chmod(0o600)
        self._write_tools()

    def tearDown(self) -> None:
        for name, value in self._old_env.items():
            if value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = value
        for path in sorted(self.tmp.rglob("*"), reverse=True):
            if path.is_file() or path.is_symlink():
                path.unlink()
            elif path.is_dir():
                path.rmdir()
        self.tmp.rmdir()

    def _write_executable(self, name: str, source: str) -> Path:
        path = self.bin / name
        content = textwrap.dedent(source).lstrip()
        if not content.startswith("#!"):
            content = "#!/usr/bin/env python3\n" + content
        path.write_text(content, encoding="utf-8")
        path.chmod(0o700)
        return path

    def _write_tools(
        self,
        *,
        dump_failure: bool = False,
        dump_invalid: bool = False,
        age_failure: bool = False,
        target_count: int = 0,
        restore_failure: bool = False,
        review_activation_failure: bool = False,
        review_preflight_failure: bool = False,
    ) -> None:
        capture = repr(str(self.capture))
        restore_args = repr(str(self.restore_args))
        object_snapshot = repr(json.dumps(self.object_snapshot, sort_keys=True))
        self.pg_dump = self._write_executable(
            "pg_dump",
            f"""
            #!/usr/bin/env python3
            import sys
            if '--version' in sys.argv:
                print('pg_dump (PostgreSQL) 16.15')
                raise SystemExit(0)
            # pg_dump's default output is stdout.  PostgreSQL 16 treats
            # --file=- as a literal filename, which would leave the pipe
            # empty and create a stray '-' file in the working directory.
            if '--file=-' in sys.argv:
                raise SystemExit(24)
            if {dump_failure!r}:
                raise SystemExit(17)
            payload = b'NOT-A-PG-DUMP\\n' if {dump_invalid!r} else b'PGDMP-SYNTHETIC\\n'
            sys.stdout.buffer.write(payload)
            """,
        )
        self.age = self._write_executable(
            "age",
            f"""
            #!/usr/bin/env python3
            from pathlib import Path
            import sys
            if '--version' in sys.argv:
                print('age 1.1.1')
                raise SystemExit(0)
            if {age_failure!r}:
                raise SystemExit(18)
            if '--encrypt' in sys.argv:
                data = sys.stdin.buffer.read()
                sys.stdout.buffer.write(b'age-encryption.org/v1\\n' + bytes(value ^ 165 for value in data))
                raise SystemExit(0)
            if '--decrypt' in sys.argv:
                identity = Path(sys.argv[sys.argv.index('--identity') + 1]).read_text()
                if 'WRONG' in identity:
                    raise SystemExit(19)
                data = sys.stdin.buffer.read()
                header = b'age-encryption.org/v1\\n'
                if not data.startswith(header):
                    raise SystemExit(20)
                sys.stdout.buffer.write(bytes(value ^ 165 for value in data[len(header):]))
                raise SystemExit(0)
            raise SystemExit(21)
            """,
        )
        self.psql = self._write_executable(
            "psql",
            f"""
            from pathlib import Path
            import sys
            data = sys.stdin.buffer.read()
            with Path({capture}).open('ab') as stream:
                stream.write(data + b'\\n--END--\\n')
            query = data.decode('utf-8', 'replace')
            if '-- slacklogger-synthetic-review-preflight' in query:
                sys.stdout.write('not_ready\\n' if {review_preflight_failure!r} else 'ready\\n')
            elif 'INSERT INTO sessions' in query and {review_activation_failure!r}:
                raise SystemExit(42)
            elif 'pg_stat_activity' in query:
                sys.stdout.write('0\\n')
            elif 'pg_class' in query:
                sys.stdout.write('{target_count}\\n')
            elif 'file_object_uuid_allocations' in query:
                sys.stdout.write({object_snapshot} + '\\n')
            """,
        )
        self.pg_restore = self._write_executable(
            "pg_restore",
            f"""
            from pathlib import Path
            import sys
            Path({restore_args}).write_text(' '.join(sys.argv[1:]), encoding='utf-8')
            if {restore_failure!r}:
                raise SystemExit(22)
            if not sys.stdin.buffer.read().startswith(b'PGDMP-SYNTHETIC'):
                raise SystemExit(23)
            """,
        )
        self.age_keygen = self._write_executable(
            "age-keygen",
            """
            from pathlib import Path
            import os
            import sys
            if '-y' in sys.argv:
                print('age1syntheticrecipient')
                raise SystemExit(0)
            output = Path(sys.argv[sys.argv.index('-o') + 1])
            output.write_text('AGE-SECRET-KEY-1SYNTHETIC\\n', encoding='ascii')
            os.chmod(output, 0o600)
            print('# public key: age1syntheticrecipient', file=sys.stderr)
            """,
        )

    def _ledger(self) -> Path:
        path = self.tmp / "deletion-ledger.json"
        path.write_text(json.dumps({
            "schema": "slacklogger-deletion-ledger-v1",
            "entries": [{
                "workspace_id": WORKSPACE_ID,
                "channel_id": CHANNEL_ID,
                "source_ts": "1700000000.000001",
                "deleted_version": "1700000001.000002",
                "deleted_version_micros": 1700000001000002,
                "policy_version": 4,
            }],
        }), encoding="utf-8")
        return path

    def _backup(self, *, output: Path | None = None, ledger: Path | None = None) -> Path:
        archive = output or self.tmp / "backup.age"
        return rec.backup(
            archive,
            self.recipient,
            ledger or self._ledger(),
            timeout=10,
            pg_dump_binary=str(self.pg_dump),
            age_binary=str(self.age),
        )

    def _object_dirs(self) -> tuple[Path, Path]:
        source = self.tmp / "source-objects"
        workspace = source / WORKSPACE_ID
        workspace.mkdir(parents=True)
        source.chmod(0o700)
        workspace.chmod(0o700)
        target = self.tmp / "restore-objects"
        target.mkdir(mode=0o700)
        target.chmod(0o700)
        return source, target

    def _snapshot_with_object(self, plaintext: bytes) -> dict[str, object]:
        return {
            "schema": "slacklogger-object-snapshot-v1",
            "files": [{
                "file_id": FILE_ID,
                "workspace_id": WORKSPACE_ID,
                "object_ref": OBJECT_ID,
                "size_bytes": len(plaintext),
                "checksum_sha256": hashlib.sha256(plaintext).hexdigest(),
            }],
            "allocations": [{
                "workspace_id": WORKSPACE_ID,
                "object_ref": OBJECT_ID,
                "owner_file_id": FILE_ID,
            }],
            "retirements": [],
            "registry": [],
        }

    def _write_ciphertext_fixture(self, path: Path, plaintext: bytes) -> None:
        path.write_bytes(
            b"age-encryption.org/v1\n" + bytes(value ^ 165 for value in plaintext)
        )
        path.chmod(0o600)

    def _backup_with_object(self) -> tuple[Path, Path, Path, bytes]:
        plaintext = b"synthetic attachment payload"
        source, target = self._object_dirs()
        object_path = source / WORKSPACE_ID / f"{OBJECT_ID}.age"
        self._write_ciphertext_fixture(object_path, plaintext)
        self.object_snapshot = self._snapshot_with_object(plaintext)
        self._write_tools()
        archive = rec.backup(
            self.tmp / "with-objects.age",
            self.recipient,
            self._ledger(),
            object_root=source,
            synthetic_quiescent=True,
            timeout=10,
            pg_dump_binary=str(self.pg_dump),
            age_binary=str(self.age),
            psql_binary=str(self.psql),
        )
        return archive, source, target, plaintext

    def test_connection_requires_dedicated_pg16_endpoint_and_owner(self) -> None:
        connection = rec.load_pg_connection(database_role="backup")
        self.assertEqual(connection.host, "127.0.0.1")
        self.assertEqual(connection.port, "55432")

        for port in ("5432", "55433"):
            os.environ["PGPORT"] = port
            with self.assertRaisesRegex(rec.RecoveryError, "configuration_invalid"):
                rec.load_pg_connection(database_role="backup")
        os.environ["PGPORT"] = "55432"

        for host in ("127.0.0.2", "::1"):
            os.environ["PGHOST"] = host
            with self.assertRaisesRegex(rec.RecoveryError, "configuration_invalid"):
                rec.load_pg_connection(database_role="backup")
        os.environ["PGHOST"] = "127.0.0.1"

        os.environ["PGHOST"] = "localhost"
        with self.assertRaisesRegex(rec.RecoveryError, "configuration_invalid"):
            rec.load_pg_connection(database_role="backup")
        os.environ["PGHOST"] = "127.0.0.1"
        os.environ["PGUSER"] = "slacklogger_app"
        with self.assertRaisesRegex(rec.RecoveryError, "configuration_invalid"):
            rec.load_pg_connection(database_role="backup")
        os.environ["PGUSER"] = "slacklogger_owner"
        os.environ["PGDATABASE"] = "other_database"
        with self.assertRaisesRegex(rec.RecoveryError, "configuration_invalid"):
            rec.load_pg_connection(database_role="backup")

    def test_ledger_and_quarantine_sql_are_strict_and_body_free(self) -> None:
        entries, size, digest = rec.load_deletion_ledger(self._ledger())
        self.assertEqual(len(entries), 1)
        self.assertGreater(size, 0)
        self.assertEqual(len(digest), 64)
        sql = rec.quarantine_sql(entries)
        self.assertIn("UPDATE sessions SET revoked_at", sql)
        self.assertIn("UPDATE principals SET status = 'disabled'", sql)
        self.assertIn("UPDATE memberships SET state = 'unknown'", sql)
        self.assertIn("INSERT INTO deletion_tombstones", sql)
        self.assertIn("body_text = NULL", sql)
        self.assertNotIn("synthetic-test-password", sql)
        self.assertNotIn("message body", sql)

    def test_ledger_rejects_alias_timestamps_and_boolean_versions(self) -> None:
        path = self.tmp / "bad-ledger.json"
        path.write_text(json.dumps({
            "schema": "slacklogger-deletion-ledger-v1",
            "entries": [{
                "workspace_id": WORKSPACE_ID,
                "channel_id": CHANNEL_ID,
                "source_ts": "0170000000.000001",
                "deleted_version": "1700000001.000002",
                "deleted_version_micros": True,
                "policy_version": 1,
            }],
        }), encoding="utf-8")
        with self.assertRaisesRegex(rec.RecoveryError, "ledger_invalid"):
            rec.load_deletion_ledger(path)

    def test_backup_manifest_verify_and_overwrite_refusal(self) -> None:
        archive = self._backup()
        self.assertEqual(stat.S_IMODE(archive.stat().st_mode), 0o600)
        manifest = rec.verify_manifest(archive)
        self.assertEqual(manifest["pg_dump_format"], "custom")
        self.assertTrue(manifest["quarantine_required"])
        self.assertFalse((Path(f"{archive}.partial")).exists())
        with self.assertRaisesRegex(rec.RecoveryError, "destination_exists"):
            self._backup(output=archive)

        archive.write_bytes(archive.read_bytes() + b"tamper")
        with self.assertRaisesRegex(rec.RecoveryError, "manifest_mismatch"):
            rec.verify_manifest(archive)

    def test_object_backup_requires_quiescence_and_records_bundle_integrity(self) -> None:
        plaintext = b"synthetic attachment payload"
        source, _target = self._object_dirs()
        self._write_ciphertext_fixture(
            source / WORKSPACE_ID / f"{OBJECT_ID}.age", plaintext
        )
        self.object_snapshot = self._snapshot_with_object(plaintext)
        self._write_tools()
        output = self.tmp / "quiescence-required.age"
        with self.assertRaisesRegex(rec.RecoveryError, "object_snapshot_requires_quiescence"):
            rec.backup(
                output,
                self.recipient,
                self._ledger(),
                object_root=source,
                synthetic_quiescent=False,
                pg_dump_binary=str(self.pg_dump),
                age_binary=str(self.age),
                psql_binary=str(self.psql),
            )
        self.assertFalse(output.exists())
        self.assertFalse(Path(f"{output}.objects.tar.age.partial").exists())

        archive = rec.backup(
            output,
            self.recipient,
            self._ledger(),
            object_root=source,
            synthetic_quiescent=True,
            timeout=10,
            pg_dump_binary=str(self.pg_dump),
            age_binary=str(self.age),
            psql_binary=str(self.psql),
        )
        manifest = rec.verify_manifest(archive)
        bundle_info = manifest["object_bundle"]
        bundle_path = Path(f"{archive}.objects.tar.age")
        self.assertEqual(stat.S_IMODE(bundle_path.stat().st_mode), 0o600)
        self.assertEqual(
            set(bundle_info), {"bytes", "sha256", "required_for_restore"}
        )
        bundle_bytes = bundle_path.read_bytes()
        self.assertNotIn(b"AGE-SECRET-KEY-1SYNTHETIC", bundle_bytes)
        self.assertNotIn(b"age1syntheticrecipient", bundle_bytes)
        for sensitive_value in (
            WORKSPACE_ID.encode("ascii"),
            FILE_ID.encode("ascii"),
            OBJECT_ID.encode("ascii"),
            self.object_snapshot["files"][0]["checksum_sha256"].encode("ascii"),
        ):
            self.assertNotIn(sensitive_value, bundle_bytes)
        external_manifest = Path(f"{archive}.manifest.json").read_text(encoding="utf-8")
        self.assertNotIn(WORKSPACE_ID, external_manifest)
        self.assertNotIn(FILE_ID, external_manifest)
        self.assertNotIn(OBJECT_ID, external_manifest)
        self.assertNotIn(
            self.object_snapshot["files"][0]["checksum_sha256"], external_manifest
        )
        with self.assertRaisesRegex(rec.RecoveryError, "destination_exists"):
            rec.backup(
                output,
                self.recipient,
                self._ledger(),
                object_root=source,
                synthetic_quiescent=True,
                pg_dump_binary=str(self.pg_dump),
                age_binary=str(self.age),
                psql_binary=str(self.psql),
            )

    def test_object_restore_verifies_checksum_and_keeps_database_quarantined(self) -> None:
        archive, _source, target, plaintext = self._backup_with_object()
        os.environ["PGDATABASE"] = rec.RESTORE_DATABASE
        rec.restore(
            archive,
            self.identity,
            self._ledger(),
            object_root=target,
            object_identity_path=self.identity,
            timeout=10,
            pg_restore_binary=str(self.pg_restore),
            age_binary=str(self.age),
            psql_binary=str(self.psql),
        )
        restored = target / WORKSPACE_ID / f"{OBJECT_ID}.age"
        self.assertTrue(restored.is_file())
        self.assertEqual(
            restored.read_bytes(),
            b"age-encryption.org/v1\n" + bytes(value ^ 165 for value in plaintext),
        )
        sql = self.capture.read_text(encoding="utf-8")
        self.assertIn("UPDATE sessions SET revoked_at", sql)
        self.assertIn("UPDATE files SET state = 'pending'", sql)
        self.assertFalse(any(path.name.startswith(".slacklogger-objects-restore-") for path in target.iterdir()))
        restore_args = self.restore_args.read_text(encoding="utf-8")
        self.assertIn("--single-transaction", restore_args)
        self.assertNotIn("--clean", restore_args)

    def test_object_restore_rejects_missing_bundle_or_key_and_bundle_tampering(self) -> None:
        archive, _source, target, _plaintext = self._backup_with_object()
        os.environ["PGDATABASE"] = rec.RESTORE_DATABASE
        with self.assertRaisesRegex(rec.RecoveryError, "object_restore_required"):
            rec.restore(
                archive,
                self.identity,
                self._ledger(),
                pg_restore_binary=str(self.pg_restore),
                age_binary=str(self.age),
                psql_binary=str(self.psql),
            )
        self.assertFalse(self.restore_args.exists())

        bundle_path = Path(f"{archive}.objects.tar.age")
        bundle_path.write_bytes(bundle_path.read_bytes() + b"tamper")
        with self.assertRaisesRegex(rec.RecoveryError, "object_bundle_mismatch"):
            rec.restore(
                archive,
                self.identity,
                self._ledger(),
                object_root=target,
                object_identity_path=self.identity,
                pg_restore_binary=str(self.pg_restore),
                age_binary=str(self.age),
                psql_binary=str(self.psql),
            )
        self.assertFalse(self.restore_args.exists())
        self.assertEqual(list(target.iterdir()), [])

    def test_synthetic_review_requires_the_exact_scope_confirmation_before_database_access(self) -> None:
        archive, _source, target, _plaintext = self._backup_with_object()
        token_dir = self.tmp / "review-tokens"
        token_dir.mkdir(mode=0o700)
        token_dir.chmod(0o700)
        captured_before = self.capture.read_bytes()
        with self.assertRaisesRegex(
            rec.RecoveryError, "synthetic_review_confirmation_required"
        ):
            rec.review_synthetic_scope(
                archive,
                self.identity,
                self._ledger(),
                target,
                self.identity,
                token_dir / "principal-a.token",
                workspace_id=rec.SYNTHETIC_REVIEW_WORKSPACE_ID,
                channel_id=rec.SYNTHETIC_REVIEW_CHANNEL_ID,
                principal_id=rec.SYNTHETIC_REVIEW_PRINCIPAL_ID,
                confirm_scope="D0-FIXTURE-A-C_SYN_A-PRINCIPAL-A",
                synthetic_only=False,
                psql_binary=str(self.psql),
                age_binary=str(self.age),
            )
        self.assertFalse(token_dir.joinpath("principal-a.token").exists())
        self.assertEqual(self.capture.read_bytes(), captured_before)

    def test_synthetic_review_refuses_a_target_that_is_not_still_quarantined(self) -> None:
        archive, _source, target, _plaintext = self._backup_with_object()
        os.environ["PGDATABASE"] = rec.RESTORE_DATABASE
        self._write_tools(review_preflight_failure=True)
        token_dir = self.tmp / "review-tokens"
        token_dir.mkdir(mode=0o700)
        token_dir.chmod(0o700)
        token_path = token_dir / "principal-a.token"

        with self.assertRaisesRegex(
            rec.RecoveryError, "synthetic_review_precondition_failed"
        ):
            rec.review_synthetic_scope(
                archive,
                self.identity,
                self._ledger(),
                target,
                self.identity,
                token_path,
                workspace_id=rec.SYNTHETIC_REVIEW_WORKSPACE_ID,
                channel_id=rec.SYNTHETIC_REVIEW_CHANNEL_ID,
                principal_id=rec.SYNTHETIC_REVIEW_PRINCIPAL_ID,
                confirm_scope=rec.SYNTHETIC_REVIEW_CONFIRMATION,
                synthetic_only=True,
                timeout=10,
                age_binary=str(self.age),
                psql_binary=str(self.psql),
            )
        self.assertFalse(token_path.exists())
        captured = self.capture.read_text(encoding="utf-8")
        self.assertNotIn("UPDATE sessions SET revoked_at", captured)
        self.assertNotIn("GRANT CONNECT ON DATABASE slacklogger_restore_test", captured)
        self.assertNotIn("GRANT USAGE ON SCHEMA public TO slacklogger_app", captured)
        self.assertNotIn("GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES", captured)

    def test_synthetic_review_reapplies_ledger_then_atomically_opens_only_fixture_a(self) -> None:
        archive, _source, target, _plaintext = self._backup_with_object()
        os.environ["PGDATABASE"] = rec.RESTORE_DATABASE
        rec.restore(
            archive,
            self.identity,
            self._ledger(),
            object_root=target,
            object_identity_path=self.identity,
            timeout=10,
            pg_restore_binary=str(self.pg_restore),
            age_binary=str(self.age),
            psql_binary=str(self.psql),
        )
        token_dir = self.tmp / "review-tokens"
        token_dir.mkdir(mode=0o700)
        token_dir.chmod(0o700)
        token_path = token_dir / "principal-a.token"

        result = rec.review_synthetic_scope(
            archive,
            self.identity,
            self._ledger(),
            target,
            self.identity,
            token_path,
            workspace_id=rec.SYNTHETIC_REVIEW_WORKSPACE_ID,
            channel_id=rec.SYNTHETIC_REVIEW_CHANNEL_ID,
            principal_id=rec.SYNTHETIC_REVIEW_PRINCIPAL_ID,
            confirm_scope=rec.SYNTHETIC_REVIEW_CONFIRMATION,
            synthetic_only=True,
            timeout=10,
            age_binary=str(self.age),
            psql_binary=str(self.psql),
        )
        self.assertEqual(result, token_path.parent.resolve() / token_path.name)
        self.assertEqual(stat.S_IMODE(token_path.stat().st_mode), 0o600)
        token = token_path.read_text(encoding="ascii")
        self.assertRegex(token, r"^slk_[0-9a-f]{64}$")

        sql_calls = self.capture.read_bytes().split(b"\n--END--\n")
        review_sql = [part.decode("utf-8") for part in sql_calls if b"review_open" in part]
        self.assertEqual(len(review_sql), 1)
        activation = review_sql[0]
        self.assertIn("\\set review_session_id ", activation)
        self.assertIn("\\set review_token_digest_hex ", activation)
        self.assertIn("\nBEGIN;", activation)
        self.assertIn("LOCK TABLE principals, sessions", activation)
        self.assertIn("UPDATE principals SET status = 'enabled'", activation)
        self.assertIn("UPDATE workspaces SET state = 'enabled'", activation)
        self.assertIn("UPDATE collection_targets SET enabled = true", activation)
        self.assertIn("UPDATE memberships", activation)
        self.assertIn("UPDATE files f SET state = 'ready'", activation)
        self.assertIn("file_object_uuid_registry", activation)
        self.assertIn("file_object_retirements", activation)
        self.assertIn("deletion_tombstones", activation)
        self.assertIn("GRANT USAGE ON SCHEMA public TO slacklogger_app", activation)
        self.assertIn(
            "GRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO slacklogger_app",
            activation,
        )
        self.assertIn(
            "GRANT USAGE, SELECT ON ALL SEQUENCES IN SCHEMA public TO slacklogger_app",
            activation,
        )
        self.assertIn(
            "REVOKE UPDATE, DELETE, TRUNCATE ON file_object_uuid_allocations FROM slacklogger_app",
            activation,
        )
        self.assertIn(
            "REVOKE UPDATE, DELETE, TRUNCATE ON file_object_uuid_registry FROM slacklogger_app",
            activation,
        )
        self.assertIn("GRANT CONNECT ON DATABASE slacklogger_restore_test TO slacklogger_app", activation)
        self.assertIn("REVOKE CONNECT ON DATABASE slacklogger_restore_test FROM PUBLIC, slacklogger_app", activation)
        self.assertIn("UPDATE embeddings SET state = 'stale'", self.capture.read_text(encoding="utf-8"))
        self.assertNotIn("UPDATE messages SET state = 'visible'", activation)
        self.assertNotIn(token, self.capture.read_text(encoding="utf-8"))

        # The operator-facing CLI prints only the protected file location, never
        # the bearer value stored there.
        stdout = io.StringIO()
        with contextlib.redirect_stdout(stdout):
            with patch.object(rec, "review_synthetic_scope", return_value=token_path):
                self.assertEqual(rec.main([
                    "review-synthetic",
                    "--input", str(archive),
                    "--identity-file", str(self.identity),
                    "--deletion-ledger", str(self._ledger()),
                    "--object-root", str(target),
                    "--object-identity-file", str(self.identity),
                    "--token-file", str(token_path),
                    "--workspace-id", rec.SYNTHETIC_REVIEW_WORKSPACE_ID,
                    "--channel-id", rec.SYNTHETIC_REVIEW_CHANNEL_ID,
                    "--principal-id", rec.SYNTHETIC_REVIEW_PRINCIPAL_ID,
                    "--confirm-scope", rec.SYNTHETIC_REVIEW_CONFIRMATION,
                    "--synthetic-only",
                ]), 0)
        self.assertIn(str(token_path), stdout.getvalue())
        self.assertNotIn(token, stdout.getvalue())

    def test_synthetic_review_activation_failure_keeps_new_token_unpublished(self) -> None:
        archive, _source, target, _plaintext = self._backup_with_object()
        os.environ["PGDATABASE"] = rec.RESTORE_DATABASE
        rec.restore(
            archive,
            self.identity,
            self._ledger(),
            object_root=target,
            object_identity_path=self.identity,
            timeout=10,
            pg_restore_binary=str(self.pg_restore),
            age_binary=str(self.age),
            psql_binary=str(self.psql),
        )
        self._write_tools(review_activation_failure=True)
        token_dir = self.tmp / "review-tokens"
        token_dir.mkdir(mode=0o700)
        token_dir.chmod(0o700)
        token_path = token_dir / "failed-review.token"

        with self.assertRaisesRegex(rec.RecoveryError, "database_tool_failed"):
            rec.review_synthetic_scope(
                archive,
                self.identity,
                self._ledger(),
                target,
                self.identity,
                token_path,
                workspace_id=rec.SYNTHETIC_REVIEW_WORKSPACE_ID,
                channel_id=rec.SYNTHETIC_REVIEW_CHANNEL_ID,
                principal_id=rec.SYNTHETIC_REVIEW_PRINCIPAL_ID,
                confirm_scope=rec.SYNTHETIC_REVIEW_CONFIRMATION,
                synthetic_only=True,
                timeout=10,
                age_binary=str(self.age),
                psql_binary=str(self.psql),
            )
        self.assertFalse(token_path.exists())
        captured = self.capture.read_text(encoding="utf-8")
        self.assertIn("INSERT INTO deletion_tombstones", captured)
        self.assertIn("BEGIN;", captured)
        self.assertIn("COMMIT;", captured)
        self.assertIn("GRANT CONNECT ON DATABASE slacklogger_restore_test TO slacklogger_app", captured)

    def test_synthetic_review_rejects_unexpected_or_retired_object_files_before_ledger_reopen(self) -> None:
        archive, _source, target, _plaintext = self._backup_with_object()
        os.environ["PGDATABASE"] = rec.RESTORE_DATABASE
        rec.restore(
            archive,
            self.identity,
            self._ledger(),
            object_root=target,
            object_identity_path=self.identity,
            timeout=10,
            pg_restore_binary=str(self.pg_restore),
            age_binary=str(self.age),
            psql_binary=str(self.psql),
        )
        unexpected = target / WORKSPACE_ID / "55555555-5555-4555-8555-555555555555.age"
        unexpected.write_bytes(b"age-encryption.org/v1\nsynthetic-retired-object")
        unexpected.chmod(0o600)
        token_dir = self.tmp / "review-tokens"
        token_dir.mkdir(mode=0o700)
        token_dir.chmod(0o700)
        token_path = token_dir / "principal-a.token"
        prior_sql = self.capture.read_text(encoding="utf-8")

        with self.assertRaisesRegex(rec.RecoveryError, "object_inventory_changed"):
            rec.review_synthetic_scope(
                archive,
                self.identity,
                self._ledger(),
                target,
                self.identity,
                token_path,
                workspace_id=rec.SYNTHETIC_REVIEW_WORKSPACE_ID,
                channel_id=rec.SYNTHETIC_REVIEW_CHANNEL_ID,
                principal_id=rec.SYNTHETIC_REVIEW_PRINCIPAL_ID,
                confirm_scope=rec.SYNTHETIC_REVIEW_CONFIRMATION,
                synthetic_only=True,
                timeout=10,
                age_binary=str(self.age),
                psql_binary=str(self.psql),
            )
        self.assertFalse(token_path.exists())
        after_sql = self.capture.read_text(encoding="utf-8")
        self.assertEqual(
            after_sql.count("UPDATE sessions SET revoked_at"),
            prior_sql.count("UPDATE sessions SET revoked_at"),
        )

    def test_object_backup_failure_cleans_only_its_partial_outputs(self) -> None:
        plaintext = b"synthetic attachment payload"
        source, _target = self._object_dirs()
        self._write_ciphertext_fixture(
            source / WORKSPACE_ID / f"{OBJECT_ID}.age", plaintext
        )
        self.object_snapshot = self._snapshot_with_object(plaintext)
        self._write_tools(dump_failure=True)
        output = self.tmp / "object-pipeline-failure.age"
        unrelated = Path(f"{output}.objects.tar.age.partial")
        # Let this invocation own the companion partial; preserve a distinct
        # caller-owned file at a neighboring path to catch broad cleanup.
        unrelated_keep = self.tmp / "unrelated.partial"
        unrelated_keep.write_bytes(b"keep")
        with self.assertRaisesRegex(rec.RecoveryError, "pipeline_failed"):
            rec.backup(
                output,
                self.recipient,
                self._ledger(),
                object_root=source,
                synthetic_quiescent=True,
                timeout=10,
                pg_dump_binary=str(self.pg_dump),
                age_binary=str(self.age),
                psql_binary=str(self.psql),
            )
        self.assertFalse(output.exists())
        self.assertFalse(Path(f"{output}.partial").exists())
        self.assertFalse(unrelated.exists())
        self.assertEqual(unrelated_keep.read_bytes(), b"keep")

    def test_object_backup_rejects_db_snapshot_drift_before_publishing(self) -> None:
        plaintext = b"synthetic attachment payload"
        source, _target = self._object_dirs()
        self._write_ciphertext_fixture(
            source / WORKSPACE_ID / f"{OBJECT_ID}.age", plaintext
        )
        before = self._snapshot_with_object(plaintext)
        after = json.loads(json.dumps(before))
        after["files"][0]["size_bytes"] += 1
        output = self.tmp / "snapshot-drift.age"
        self._write_tools()
        with patch.object(rec, "load_object_snapshot", side_effect=(before, after)):
            with self.assertRaisesRegex(rec.RecoveryError, "object_snapshot_changed"):
                rec.backup(
                    output,
                    self.recipient,
                    self._ledger(),
                    object_root=source,
                    synthetic_quiescent=True,
                    timeout=10,
                    pg_dump_binary=str(self.pg_dump),
                    age_binary=str(self.age),
                    psql_binary=str(self.psql),
                )
        self.assertFalse(output.exists())
        self.assertFalse(Path(f"{output}.partial").exists())
        self.assertFalse(Path(f"{output}.objects.tar.age").exists())
        self.assertFalse(Path(f"{output}.objects.tar.age.partial").exists())

    def test_backup_refuses_a_preexisting_manifest_before_running_tools(self) -> None:
        archive = self.tmp / "manifest-conflict.age"
        Path(f"{archive}.manifest.json").write_text("reserved", encoding="ascii")
        with self.assertRaisesRegex(rec.RecoveryError, "destination_exists"):
            self._backup(output=archive)
        self.assertFalse(archive.exists())
        self.assertFalse(Path(f"{archive}.partial").exists())

    def test_backup_requires_an_explicit_deletion_ledger(self) -> None:
        with self.assertRaisesRegex(rec.RecoveryError, "ledger_required"):
            rec.backup(
                self.tmp / "without-ledger.age",
                self.recipient,
                timeout=10,
                pg_dump_binary=str(self.pg_dump),
                age_binary=str(self.age),
            )

    def test_pipeline_failure_cleans_partial_output(self) -> None:
        self._write_tools(dump_failure=True)
        output = self.tmp / "dump-failure.age"
        with self.assertRaisesRegex(rec.RecoveryError, "pipeline_failed"):
            self._backup(output=output)
        self.assertFalse(output.exists())
        self.assertFalse(Path(f"{output}.partial").exists())

        self._write_tools(dump_invalid=True)
        output = self.tmp / "invalid-dump-magic.age"
        with self.assertRaisesRegex(rec.RecoveryError, "pipeline_failed"):
            self._backup(output=output)
        self.assertFalse(output.exists())
        self.assertFalse(Path(f"{output}.partial").exists())

        self._write_tools(age_failure=True)
        output = self.tmp / "age-failure.age"
        with self.assertRaisesRegex(rec.RecoveryError, "pipeline_failed"):
            self._backup(output=output)
        self.assertFalse(output.exists())
        self.assertFalse(Path(f"{output}.partial").exists())

    def test_restore_refuses_missing_or_wrong_key_and_nonempty_target(self) -> None:
        archive = self._backup()
        ledger = self._ledger()
        os.environ["PGDATABASE"] = rec.RESTORE_DATABASE
        with self.assertRaisesRegex(rec.RecoveryError, "key_unavailable"):
            rec.restore(
                archive,
                self.tmp / "missing-identity",
                ledger,
                pg_restore_binary=str(self.pg_restore),
                age_binary=str(self.age),
                psql_binary=str(self.psql),
            )

        wrong = self.tmp / "wrong-identity"
        wrong.write_text("AGE-SECRET-KEY-WRONG\n", encoding="ascii")
        wrong.chmod(0o600)
        with self.assertRaisesRegex(rec.RecoveryError, "restore_authentication_failed"):
            rec.restore(
                archive,
                wrong,
                ledger,
                pg_restore_binary=str(self.pg_restore),
                age_binary=str(self.age),
                psql_binary=str(self.psql),
            )
        self.assertFalse(self.restore_args.exists())

        self._write_tools(target_count=1)
        if self.restore_args.exists():
            self.restore_args.unlink()
        with self.assertRaisesRegex(rec.RecoveryError, "restore_target_not_empty"):
            rec.restore(
                archive,
                self.identity,
                ledger,
                pg_restore_binary=str(self.pg_restore),
                age_binary=str(self.age),
                psql_binary=str(self.psql),
            )
        self.assertFalse(self.restore_args.exists())

    def test_restore_quarantines_and_reapplies_ledger_without_clean(self) -> None:
        archive = self._backup()
        ledger = self._ledger()
        os.environ["PGDATABASE"] = rec.RESTORE_DATABASE
        rec.restore(
            archive,
            self.identity,
            ledger,
            pg_restore_binary=str(self.pg_restore),
            age_binary=str(self.age),
            psql_binary=str(self.psql),
        )
        sql = self.capture.read_text(encoding="utf-8")
        self.assertIn("UPDATE sessions SET revoked_at", sql)
        self.assertIn("UPDATE principals SET status = 'disabled'", sql)
        self.assertIn("state = 'unknown'", sql)
        self.assertIn("deletion_tombstones", sql)
        self.assertIn("body_text = NULL", sql)
        restore_args = self.restore_args.read_text(encoding="utf-8")
        self.assertIn("--single-transaction", restore_args)
        self.assertIn("--no-comments", restore_args)
        self.assertNotIn("--clean", restore_args)

    def test_restore_rejects_pg_restore_process_failure(self) -> None:
        archive = self._backup()
        ledger = self._ledger()
        self._write_tools(restore_failure=True)
        os.environ["PGDATABASE"] = rec.RESTORE_DATABASE
        with self.assertRaisesRegex(rec.RecoveryError, "restore_pipeline_failed"):
            rec.restore(
                archive,
                self.identity,
                ledger,
                pg_restore_binary=str(self.pg_restore),
                age_binary=str(self.age),
                psql_binary=str(self.psql),
            )

    def test_testkeygen_requires_explicit_synthetic_flag_and_is_private(self) -> None:
        keys = self.tmp / "keys"
        with self.assertRaisesRegex(rec.RecoveryError, "synthetic_only_required"):
            rec.testkeygen(keys, synthetic_only=False, age_keygen_binary=str(self.age_keygen))
        private, recipient = rec.testkeygen(keys, synthetic_only=True, age_keygen_binary=str(self.age_keygen))
        self.assertEqual(stat.S_IMODE(private.stat().st_mode), 0o600)
        self.assertEqual(stat.S_IMODE(recipient.stat().st_mode), 0o600)
        self.assertEqual(rec.read_recipient(recipient), "age1syntheticrecipient")
        with self.assertRaisesRegex(rec.RecoveryError, "destination_exists"):
            rec.testkeygen(keys, synthetic_only=True, age_keygen_binary=str(self.age_keygen))

    def test_key_files_reject_symlink_paths(self) -> None:
        recipient_link = self.tmp / "recipient-link"
        identity_link = self.tmp / "identity-link"
        recipient_link.symlink_to(self.recipient)
        identity_link.symlink_to(self.identity)
        with self.assertRaisesRegex(rec.RecoveryError, "key_invalid"):
            rec.read_recipient(recipient_link)
        with self.assertRaisesRegex(rec.RecoveryError, "key_invalid"):
            rec.read_identity(identity_link)

    def test_cli_manifestverify_requires_d0(self) -> None:
        archive = self._backup()
        os.environ["SLACKLOGGER_MODE"] = "production"
        self.assertEqual(rec.main(["manifestverify", "--input", str(archive)]), 2)


if __name__ == "__main__":
    unittest.main()
