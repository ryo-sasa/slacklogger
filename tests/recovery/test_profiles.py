"""Mac-side contract tests for the k22 and pg17-scratch recovery profiles.

No PostgreSQL, age or production endpoint is contacted.  External tools are
replaced by small scripts in a private temporary directory, and the psql
reads are answered from fixed synthetic state.
"""

from __future__ import annotations

import json
import os
import stat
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


K22_ENV = {
    "SLACKLOGGER_MODE": "k22-backup",
    "PGHOST": "/srv/slacklogger/k22/socket",
    "PGPORT": "55434",
    "PGDATABASE": "slacklogger_k22",
    "PGUSER": "slacklogger_backup_ro",
}
SCRATCH_SOURCE_ENV = {
    "SLACKLOGGER_MODE": "pg17-scratch",
    "PGPORT": "55611",
    "PGDATABASE": "slacklogger_scratch_source",
    "PGUSER": "scratch_owner",
}
SCRATCH_RESTORE_ENV = {
    "SLACKLOGGER_MODE": "pg17-scratch",
    "PGPORT": "55612",
    "PGDATABASE": "slacklogger_scratch_restore",
    "PGUSER": "scratch_owner",
}
CANNED_TABLES = "public|messages\npublic|sessions\n"
CANNED_DIGESTS = "public.messages|3\npublic.sessions|2\n"
TOUCHED_ENV = (
    "SLACKLOGGER_MODE",
    "PGHOST",
    "PGPORT",
    "PGDATABASE",
    "PGUSER",
    "PGPASSWORD",
    "PGPASSFILE",
    "SLACKLOGGER_RECOVERY_TMPDIR",
)


class ProfileContractTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="slacklogger-profile-test-"))
        self.tmp.chmod(0o700)
        self.bin = self.tmp / "bin"
        self.bin.mkdir(mode=0o700)
        self.capture = self.tmp / "tool-capture.jsonl"
        self.tmpdir = self.tmp / "tmpdir"
        self.tmpdir.mkdir(mode=0o700)
        self.output_dir = self.tmp / "out"
        self.output_dir.mkdir(mode=0o700)
        self.recipient = self.tmp / "recipient"
        self.recipient.write_text("age1syntheticprofilerecipient\n", encoding="ascii")
        self.recipient.chmod(0o600)
        self.identity = self.tmp / "identity"
        self.identity.write_text("AGE-SECRET-KEY-1SYNTHETICPROFILE\n", encoding="ascii")
        self.identity.chmod(0o600)
        self.ledger = self.tmp / "ledger.json"
        self.ledger.write_text(
            json.dumps({"schema": "slacklogger-deletion-ledger-v1", "entries": []}),
            encoding="utf-8",
        )
        self.ledger.chmod(0o600)
        self._old_env = {name: os.environ.get(name) for name in TOUCHED_ENV}
        for name in TOUCHED_ENV:
            os.environ.pop(name, None)
        self.dump_version = "pg_dump (PostgreSQL) 17.11 (Ubuntu 17.11-1.pgdg24.04+2)"
        self.restore_version = "pg_restore (PostgreSQL) 17.11"
        self.state_sequence: list[str] = [CANNED_DIGESTS]
        self.psql_calls: list[str] = []
        self._write_tools()

    def tearDown(self) -> None:
        for name, value in self._old_env.items():
            if value is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = value
        for path in sorted(self.tmp.rglob("*"), reverse=True):
            if path.is_symlink() or path.is_file():
                path.unlink()
            elif path.is_dir():
                path.rmdir()
        self.tmp.rmdir()

    # -- helpers -----------------------------------------------------------

    def _set_env(self, values: dict[str, str]) -> None:
        for name in TOUCHED_ENV:
            os.environ.pop(name, None)
        os.environ.update(values)
        os.environ["SLACKLOGGER_RECOVERY_TMPDIR"] = str(self.tmpdir)

    def _script(self, name: str, source: str) -> Path:
        path = self.bin / name
        path.write_text(textwrap.dedent(source).lstrip(), encoding="utf-8")
        path.chmod(0o700)
        return path

    def _write_tools(self) -> None:
        capture = repr(str(self.capture))
        self.pg_dump = self._script(
            "pg_dump",
            f"""
            #!/usr/bin/env python3
            import json, os, sys
            if '--version' in sys.argv:
                print({self.dump_version!r})
                raise SystemExit(0)
            with open({capture}, 'a', encoding='utf-8') as handle:
                handle.write(json.dumps({{'tool': 'pg_dump', 'argv': sys.argv[1:],
                    'env': sorted(os.environ)}}) + '\\n')
            sys.stdout.buffer.write(b'PGDMP' + b'SYNTHETIC-PROFILE-PAYLOAD\\n')
            """,
        )
        self.pg_restore = self._script(
            "pg_restore",
            f"""
            #!/usr/bin/env python3
            import json, sys
            if '--version' in sys.argv:
                print({self.restore_version!r})
                raise SystemExit(0)
            data = sys.stdin.buffer.read()
            with open({capture}, 'a', encoding='utf-8') as handle:
                handle.write(json.dumps({{'tool': 'pg_restore', 'argv': sys.argv[1:],
                    'magic': data[:5].decode('latin-1'), 'bytes': len(data)}}) + '\\n')
            """,
        )
        self.age = self._script(
            "age",
            f"""
            #!/usr/bin/env python3
            import json, os, sys
            from pathlib import Path
            HEADER = b'age-encryption.org/v1\\n'
            if '--version' in sys.argv:
                print('age 1.1.1')
                raise SystemExit(0)
            with open({capture}, 'a', encoding='utf-8') as handle:
                handle.write(json.dumps({{'tool': 'age', 'mode': sys.argv[1],
                    'tmpdir': os.environ.get('TMPDIR')}}) + '\\n')
            if '--encrypt' in sys.argv:
                data = sys.stdin.buffer.read()
                sys.stdout.buffer.write(HEADER + bytes(value ^ 165 for value in data))
                raise SystemExit(0)
            if '--decrypt' in sys.argv:
                identity = Path(sys.argv[sys.argv.index('--identity') + 1]).read_text()
                if 'WRONG' in identity:
                    raise SystemExit(19)
                raw = sys.stdin.buffer.read()
                if not raw.startswith(HEADER):
                    raise SystemExit(20)
                sys.stdout.buffer.write(bytes(value ^ 165 for value in raw[len(HEADER):]))
                raise SystemExit(0)
            raise SystemExit(2)
            """,
        )

    def _fake_bounded(self, connection, sql, *, psql_binary, timeout, max_output_bytes):
        if "current_setting('server_version_num')" in sql:
            return "170011\n"
        if "_sqlx_migrations" in sql:
            return "19|19\n"
        if "pg_class c" in sql and "relkind" in sql:
            return CANNED_TABLES
        if "count(*) FROM" in sql:
            value = self.state_sequence[0] if len(self.state_sequence) == 1 else self.state_sequence.pop(0)
            return value
        raise AssertionError("unexpected psql read")

    def _fake_run_psql(self, connection, sql, *, psql_binary, timeout=rec.DEFAULT_TIMEOUT_SECONDS):
        self.psql_calls.append(sql)
        if "pg_class c" in sql and "count(*)" in sql:
            return "0\n"
        if "pg_stat_activity" in sql:
            return "0\n"
        return ""

    def _k22_backup(self, output: Path | None = None) -> Path:
        self._set_env(K22_ENV)
        target = output or (self.output_dir / "k22-backup.age")
        with patch.object(rec, "_run_psql_bounded", side_effect=self._fake_bounded):
            return rec.backup(
                target,
                self.recipient,
                self.ledger,
                timeout=20,
                pg_dump_binary=str(self.pg_dump),
                age_binary=str(self.age),
                psql_binary="/nonexistent-psql",
                profile=rec.PROFILE_K22,
                writers_quiesced=True,
            )

    def _captured(self) -> list[dict]:
        if not self.capture.exists():
            return []
        return [json.loads(line) for line in self.capture.read_text(encoding="utf-8").splitlines()]

    # -- endpoint allowlist ---------------------------------------------------

    def test_k22_profile_accepts_only_the_fixed_backup_endpoint(self) -> None:
        self._set_env(K22_ENV)
        connection = rec.load_pg_connection(database_role="backup", profile=rec.PROFILE_K22)
        self.assertEqual(connection.host, rec.K22_SOCKET_DIR)
        self.assertEqual(connection.port, "55434")
        self.assertIsNone(connection.password)
        env = connection.pg_env()
        self.assertNotIn("PGPASSWORD", env)
        self.assertEqual(env["TMPDIR"], str(self.tmpdir))

    def test_k22_profile_rejects_restore_and_every_other_endpoint(self) -> None:
        variants = {
            "restore role": ({}, "restore"),
            "tcp loopback": ({"PGHOST": "127.0.0.1"}, "backup"),
            "dev port": ({"PGPORT": "55432"}, "backup"),
            "pg17 test port": ({"PGPORT": "55435"}, "backup"),
            "other database": ({"PGDATABASE": "slacklogger_dev"}, "backup"),
            "owner role": ({"PGUSER": "slacklogger_owner"}, "backup"),
            "wrong socket": ({"PGHOST": "/srv/slacklogger/other/socket"}, "backup"),
        }
        for label, (override, role) in variants.items():
            with self.subTest(label):
                self._set_env({**K22_ENV, **override})
                with self.assertRaises(rec.RecoveryError):
                    rec.load_pg_connection(database_role=role, profile=rec.PROFILE_K22)

    def test_k22_mode_is_required_and_d0_mode_is_not_accepted(self) -> None:
        self._set_env({**K22_ENV, "SLACKLOGGER_MODE": "d0"})
        with self.assertRaisesRegex(rec.RecoveryError, "mode_required"):
            rec.load_pg_connection(database_role="backup", profile=rec.PROFILE_K22)

    def test_password_env_and_non_private_tmpdir_are_refused(self) -> None:
        self._set_env({**K22_ENV, "PGPASSWORD": "must-not-be-used"})
        with self.assertRaisesRegex(rec.RecoveryError, "configuration_invalid"):
            rec.load_pg_connection(database_role="backup", profile=rec.PROFILE_K22)

        self._set_env(K22_ENV)
        self.tmpdir.chmod(0o755)
        try:
            with self.assertRaisesRegex(rec.RecoveryError, "configuration_invalid"):
                rec.load_pg_connection(database_role="backup", profile=rec.PROFILE_K22)
        finally:
            self.tmpdir.chmod(0o700)

    def test_passfile_must_be_private_and_is_passed_only_by_path(self) -> None:
        passfile = self.tmp / "pgpass"
        passfile.write_text("*:*:*:*:synthetic\n", encoding="utf-8")
        passfile.chmod(0o644)
        self._set_env({**K22_ENV, "PGPASSFILE": str(passfile)})
        with self.assertRaisesRegex(rec.RecoveryError, "key_permissions"):
            rec.load_pg_connection(database_role="backup", profile=rec.PROFILE_K22)
        passfile.chmod(0o600)
        connection = rec.load_pg_connection(database_role="backup", profile=rec.PROFILE_K22)
        self.assertEqual(connection.pg_env()["PGPASSFILE"], str(passfile))

    def test_scratch_profile_is_limited_to_its_port_range_and_databases(self) -> None:
        self._set_env({**SCRATCH_SOURCE_ENV, "PGHOST": str(self.tmp / "scratch-socket")})
        rec.load_pg_connection(database_role="backup", profile=rec.PROFILE_SCRATCH)
        rejected = {
            "k22 port": {"PGPORT": "55434"},
            "dev port": {"PGPORT": "55432"},
            "outside range": {"PGPORT": "55700"},
            "k22 host": {"PGHOST": rec.K22_SOCKET_DIR},
            "k22 subtree": {"PGHOST": "/srv/slacklogger/k22/scratch"},
            "relative host": {"PGHOST": "relative-socket"},
            "k22 database": {"PGDATABASE": "slacklogger_k22"},
            "owner role": {"PGUSER": "slacklogger_owner"},
        }
        for label, override in rejected.items():
            with self.subTest(label):
                self._set_env({**SCRATCH_SOURCE_ENV, "PGHOST": str(self.tmp / "scratch-socket"), **override})
                with self.assertRaises(rec.RecoveryError):
                    rec.load_pg_connection(database_role="backup", profile=rec.PROFILE_SCRATCH)

        self._set_env({**SCRATCH_SOURCE_ENV, "PGHOST": str(self.tmp / "scratch-socket")})
        with self.assertRaisesRegex(rec.RecoveryError, "configuration_invalid"):
            rec.load_pg_connection(database_role="restore", profile=rec.PROFILE_SCRATCH)

    def test_restore_production_guard_refuses_the_k22_endpoint(self) -> None:
        production = rec.PgConnection(
            host=rec.K22_SOCKET_DIR,
            port="55434",
            database="slacklogger_k22",
            user="slacklogger_backup_ro",
            password=None,
            profile=rec.PROFILE_K22,
        )
        with self.assertRaisesRegex(rec.RecoveryError, "restore_production_refused"):
            rec.refuse_production_restore(production)
        for host, port, database in (
            ("127.0.0.1", "55434", "slacklogger_restore_test"),
            (rec.K22_SOCKET_DIR, "55611", "slacklogger_scratch_restore"),
            ("/srv/slacklogger/k22/x", "55611", "slacklogger_scratch_restore"),
            ("/tmp/scratch", "55611", "slacklogger_k22"),
        ):
            with self.subTest(host=host, port=port, database=database):
                refused = rec.PgConnection(host, port, database, "scratch_owner", None)
                with self.assertRaisesRegex(rec.RecoveryError, "restore_production_refused"):
                    rec.refuse_production_restore(refused)

    # -- backup output and flags -----------------------------------------------

    def test_profile_backup_output_and_attestation_requirements(self) -> None:
        self._set_env(K22_ENV)

        def attempt(output: Path, *, writers: bool = True, object_root: Path | None = None) -> None:
            rec.backup(
                output,
                self.recipient,
                self.ledger,
                object_root=object_root,
                synthetic_quiescent=object_root is not None,
                timeout=20,
                pg_dump_binary=str(self.pg_dump),
                age_binary=str(self.age),
                psql_binary="/nonexistent-psql",
                profile=rec.PROFILE_K22,
                writers_quiesced=writers,
            )

        with self.assertRaisesRegex(rec.RecoveryError, "destination_invalid"):
            attempt(Path("relative.age"))
        with self.assertRaisesRegex(rec.RecoveryError, "destination_invalid"):
            attempt(self.output_dir / "plain.sql")
        with self.assertRaisesRegex(rec.RecoveryError, "destination_invalid"):
            attempt(rec.REPO_ROOT / "tests" / "no-such-dir" / "x.age")
        with self.assertRaisesRegex(rec.RecoveryError, "writers_not_attested"):
            attempt(self.output_dir / "w.age", writers=False)
        with self.assertRaisesRegex(rec.RecoveryError, "profile_object_unsupported"):
            attempt(self.output_dir / "o.age", object_root=self.tmp)
        self.output_dir.chmod(0o755)
        try:
            with self.assertRaisesRegex(rec.RecoveryError, "configuration_invalid"):
                attempt(self.output_dir / "p.age")
        finally:
            self.output_dir.chmod(0o700)
        self.assertEqual(list(self.output_dir.iterdir()), [])
        self.assertEqual(self._captured(), [], "no backup tool may start before the checks pass")

    # -- backup pipeline and manifest --------------------------------------------

    def test_k22_backup_is_streamed_encrypted_and_manifest_records_profile(self) -> None:
        archive = self._k22_backup()
        self.assertEqual(stat.S_IMODE(archive.stat().st_mode), 0o600)

        calls = self._captured()
        dump = [call for call in calls if call["tool"] == "pg_dump"]
        self.assertEqual(len(dump), 1)
        argv = dump[0]["argv"]
        self.assertIn("--format=custom", argv)
        self.assertIn("--serializable-deferrable", argv)
        self.assertFalse(any(item in {"-f", "--file"} or item.startswith("--file=") for item in argv))
        self.assertFalse("PGPASSWORD" in dump[0]["env"])
        encrypts = [call for call in calls if call["tool"] == "age"]
        self.assertEqual([call["mode"] for call in encrypts], ["--encrypt"])
        self.assertEqual(encrypts[0]["tmpdir"], str(self.tmpdir))

        self.assertEqual(sorted(path.name for path in self.output_dir.iterdir()),
                         ["k22-backup.age", "k22-backup.age.manifest.json"])
        data = archive.read_bytes()
        self.assertTrue(data.startswith(b"age-encryption.org/v1\n"))
        self.assertNotIn(b"SYNTHETIC-PROFILE-PAYLOAD", data)
        self.assertNotIn(b"PGDMP", data)

        manifest = rec.verify_manifest(archive)
        profile = manifest["profile"]
        self.assertEqual(profile["name"], rec.PROFILE_K22)
        self.assertEqual(profile["pg_dump_major"], 17)
        self.assertEqual(profile["migration_version"], 19)
        self.assertEqual(profile["migration_count"], 19)
        self.assertEqual(profile["tables"][0], {"table": "public.messages", "rows": 3})
        self.assertNotIn("row_hash_sum", json.dumps(manifest))
        self.assertFalse(profile["plaintext_written"])
        self.assertTrue(profile["writers_quiesced_attested"])
        self.assertRegex(profile["recipient_sha256"], r"^[0-9a-f]{64}$")
        self.assertNotIn("PGPASSWORD", json.dumps(manifest))

    def test_state_change_between_reads_publishes_nothing(self) -> None:
        self.state_sequence = [CANNED_DIGESTS, "public.messages|4\npublic.sessions|2\n"]
        with self.assertRaisesRegex(rec.RecoveryError, "profile_state_changed"):
            self._k22_backup()
        self.assertEqual(list(self.output_dir.iterdir()), [])

    def test_pg_dump_major_must_match_the_profile(self) -> None:
        self.dump_version = "pg_dump (PostgreSQL) 16.15"
        self._write_tools()
        with self.assertRaisesRegex(rec.RecoveryError, "tool_version_mismatch"):
            self._k22_backup()
        self.assertEqual(list(self.output_dir.iterdir()), [])

    def test_no_plaintext_file_is_created_in_the_working_tree(self) -> None:
        self._k22_backup()
        leftovers = [
            path for path in self.tmp.rglob("*")
            if path.is_file() and path.suffix in {".sql", ".dump", ".tar", ".partial"}
        ]
        self.assertEqual(leftovers, [])
        self.assertEqual(list(self.tmpdir.iterdir()), [])

    # -- manifest validation ---------------------------------------------------

    def test_manifest_profile_block_rejects_plaintext_flag_and_extra_keys(self) -> None:
        archive = self._k22_backup()
        manifest_path = Path(f"{archive}.manifest.json")
        original = json.loads(manifest_path.read_text(encoding="utf-8"))
        for mutate in (
            lambda item: item["profile"].__setitem__("plaintext_written", True),
            lambda item: item["profile"].__setitem__("unexpected", "x"),
            lambda item: item["profile"].__setitem__("name", "d0"),
            lambda item: item["profile"].__setitem__("writers_quiesced_attested", False),
        ):
            with self.subTest():
                broken = json.loads(json.dumps(original))
                mutate(broken)
                manifest_path.write_text(json.dumps(broken), encoding="utf-8")
                with self.assertRaisesRegex(rec.RecoveryError, "manifest_invalid"):
                    rec.read_manifest(archive)
        manifest_path.write_text(json.dumps(original), encoding="utf-8")
        rec.read_manifest(archive)

    # -- SQL shape ------------------------------------------------------------

    def test_count_sql_selects_counts_only_and_rejects_unsafe_identifiers(self) -> None:
        sql = rec._table_count_sql([("public", "messages"), ("public", "sessions")])
        self.assertIn('count(*) FROM "public"."messages"', sql)
        self.assertNotIn("ORDER BY", sql.upper())
        self.assertNotIn("sha256", sql.lower())
        self.assertNotIn("md5", sql.lower())
        self.assertNotIn("SELECT *", sql)
        self.assertNotIn("body_text", sql)

        self._set_env(K22_ENV)
        connection = rec.load_pg_connection(database_role="backup", profile=rec.PROFILE_K22)
        def fake(_connection, sql, **_kwargs):
            if "current_setting" in sql:
                return "170011\n"
            if "_sqlx_migrations" in sql:
                return "19|19\n"
            return "public|bad name\n"

        with patch.object(rec, "_run_psql_bounded", side_effect=fake):
            with self.assertRaisesRegex(rec.RecoveryError, "profile_state_invalid"):
                rec.collect_profile_state(connection, psql_binary="psql")

    # -- restore -----------------------------------------------------------------

    def _scratch_restore(self, archive: Path, *, manifest_path: Path | None = None) -> None:
        self._set_env(SCRATCH_RESTORE_ENV)
        os.environ["PGHOST"] = str(self.tmp / "scratch-restore-socket")
        with patch.object(rec, "_run_psql", side_effect=self._fake_run_psql), patch.object(
            rec, "_run_psql_bounded", side_effect=self._fake_bounded
        ):
            rec.restore(
                archive,
                self.identity,
                self.ledger,
                manifest_path=manifest_path,
                timeout=20,
                pg_restore_binary=str(self.pg_restore),
                age_binary=str(self.age),
                psql_binary="/nonexistent-psql",
                profile=rec.PROFILE_SCRATCH,
            )

    def test_k22_backup_restores_into_scratch_only_after_digest_match(self) -> None:
        archive = self._k22_backup()
        self.state_sequence = [CANNED_DIGESTS]
        self._scratch_restore(archive)
        restore_calls = [call for call in self._captured() if call["tool"] == "pg_restore"]
        self.assertEqual(len(restore_calls), 1)
        argv = restore_calls[0]["argv"]
        self.assertIn("--single-transaction", argv)
        self.assertIn("--exit-on-error", argv)
        self.assertNotIn("--clean", argv)
        self.assertEqual(restore_calls[0]["magic"], "PGDMP")
        decrypts = [call for call in self._captured() if call["tool"] == "age" and call["mode"] == "--decrypt"]
        self.assertEqual(len(decrypts), 2, "authentication pass plus the pg_restore stream")
        self.assertTrue(all(call["tmpdir"] == str(self.tmpdir) for call in decrypts))
        self.assertTrue(any("UPDATE sessions" in sql for sql in self.psql_calls))
        gate = [sql for sql in self.psql_calls if "REVOKE CONNECT" in sql]
        self.assertTrue(gate)
        self.assertNotIn("slacklogger_app", gate[0])

    def test_restore_digest_mismatch_stops_before_quarantine(self) -> None:
        archive = self._k22_backup()
        self.state_sequence = ["public.messages|2\npublic.sessions|2\n"]
        with self.assertRaisesRegex(rec.RecoveryError, "restore_verification_failed"):
            self._scratch_restore(archive)
        self.assertFalse(any("UPDATE sessions" in sql for sql in self.psql_calls))

    def test_profile_manifest_is_not_restored_through_the_d0_path(self) -> None:
        archive = self._k22_backup()
        self._set_env({
            "SLACKLOGGER_MODE": "d0",
            "PGHOST": "127.0.0.1",
            "PGPORT": "55432",
            "PGDATABASE": "slacklogger_restore_test",
            "PGUSER": "slacklogger_owner",
            "PGPASSWORD": "synthetic-test-password",
        })
        with self.assertRaisesRegex(rec.RecoveryError, "profile_mismatch"):
            rec.restore(
                archive,
                self.identity,
                self.ledger,
                timeout=20,
                pg_restore_binary=str(self.pg_restore),
                age_binary=str(self.age),
                psql_binary="/nonexistent-psql",
            )

    def test_scratch_restore_refuses_the_production_endpoint(self) -> None:
        archive = self._k22_backup()
        self._set_env({**SCRATCH_RESTORE_ENV, "PGHOST": str(self.tmp / "scratch-restore-socket"), "PGPORT": "55434"})
        with self.assertRaisesRegex(rec.RecoveryError, "configuration_invalid"):
            rec.restore(
                archive,
                self.identity,
                self.ledger,
                timeout=20,
                pg_restore_binary=str(self.pg_restore),
                age_binary=str(self.age),
                psql_binary="/nonexistent-psql",
                profile=rec.PROFILE_SCRATCH,
            )

    def test_cli_requires_the_matching_mode_for_each_profile(self) -> None:
        self._set_env({"SLACKLOGGER_MODE": "d0"})
        status = rec.main([
            "backup",
            "--output", str(self.output_dir / "x.age"),
            "--recipient-file", str(self.recipient),
            "--deletion-ledger", str(self.ledger),
            "--profile", rec.PROFILE_K22,
            "--writers-quiesced",
        ])
        self.assertEqual(status, 2)
        self.assertEqual(list(self.output_dir.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
