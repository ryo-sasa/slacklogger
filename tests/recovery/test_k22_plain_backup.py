"""Mac-side unit tests for scripts/recovery/k22_plain_backup.py.

No ssh, PostgreSQL, diskutil or /Volumes path is contacted.  Remote and local
tool access is replaced by patched functions, and file tests use private
temporary directories outside the repository.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import io
import json
import os
import re
import shlex
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch


REPO_ROOT = Path(__file__).resolve().parents[2]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from scripts.recovery import k22_plain_backup as kpb  # noqa: E402


K22_ENV = {
    "SLACKLOGGER_MODE": "k22-backup",
    "PGHOST": "/srv/slacklogger/k22/socket",
    "PGPORT": "55434",
    "PGDATABASE": "slacklogger_k22",
    "PGUSER": "slacklogger_backup_ro",
}
SCRATCH_SOURCE_ENV = {
    "SLACKLOGGER_MODE": "pg17-scratch",
    "PGHOST": "/tmp/plain-backup-test/sock-src",
    "PGPORT": "55631",
    "PGDATABASE": "slacklogger_scratch_source",
    "PGUSER": "slacklogger_backup_ro",
}
SCRATCH_RESTORE_ENV = {
    "SLACKLOGGER_MODE": "pg17-scratch",
    "PGHOST": "/tmp/plain-backup-test/sock-restore",
    "PGPORT": "55632",
    "PGDATABASE": "slacklogger_scratch_restore",
    "PGUSER": "scratch_owner",
}
GOOD_ROLE = {
    "role_name": "slacklogger_backup_ro",
    "rolsuper": False,
    "rolcreatedb": False,
    "rolcreaterole": False,
    "rolbypassrls": False,
    "rolcanlogin": True,
    "read_all_data": True,
}
K22_OWNER_ENV = dict(K22_ENV, PGUSER="slacklogger_owner")
SCRATCH_OWNER_SOURCE_ENV = dict(SCRATCH_SOURCE_ENV, PGUSER="slacklogger_owner")
OWNER_ROLE = {
    "role_name": "slacklogger_owner",
    "rolsuper": False,
    "rolcreatedb": False,
    "rolcreaterole": False,
    "rolbypassrls": False,
    "rolcanlogin": True,
    "read_only_tx": True,
    "read_all_data": False,
}
WRITE_WORD_RE = re.compile(
    r"\b(INSERT|UPDATE|DELETE|MERGE|DROP|CREATE|ALTER|TRUNCATE|GRANT|REVOKE|COPY|COMMENT|VACUUM|SET)\b",
    re.IGNORECASE,
)
GOOD_SERVER = {
    "server_version": "17.11",
    "server_version_num": "170011",
    "database_name": "slacklogger_scratch_source",
    "database_bytes": 1000,
}
GOOD_MIGRATION = {"max_version": 20260101000000, "migration_count": 15}
GOOD_COUNTS = [
    {"schema_name": "public", "table_name": "messages", "row_count": 600},
    {"schema_name": "public", "table_name": "_sqlx_migrations", "row_count": 15},
]
PG_DUMP_VERSION = b"pg_dump (PostgreSQL) 17.11 (Ubuntu 17.11-1.pgdg24.04+2)\n"
TOC_TEXT = b"; Archive created\n203; 1259 16386 TABLE public messages slacklogger_backup_ro\n3000; 0 16386 TABLE DATA public messages slacklogger_backup_ro\n"
DISKUTIL_TEXT = """   Device Identifier:         disk7s1
   Device Node:               /dev/disk7s1
   Volume Name:               S
   Mount Point:               /Volumes/S
   File System Personality:   APFS
   Encrypted:                 No
   FileVault:                 No
"""
TOUCHED_ENV = (
    "SLACKLOGGER_MODE",
    "PGHOST",
    "PGPORT",
    "PGDATABASE",
    "PGUSER",
    "PGPASSWORD",
    "PGPASSFILE",
)


def _env_patch(values: dict[str, str]):
    base = {key: value for key, value in os.environ.items() if key not in TOUCHED_ENV}
    base.update(values)
    return patch.dict(os.environ, base, clear=True)


class _FakeProc:
    def __init__(self, data: bytes, returncode: int = 0) -> None:
        self.stdout = io.BytesIO(data)
        self.stderr = io.BytesIO(b"remote diagnostics that must not be printed")
        self._returncode = returncode
        self.killed = False

    def wait(self) -> int:
        return self._returncode

    def kill(self) -> None:
        self.killed = True


class ArgumentAndEndpointTests(unittest.TestCase):
    def test_k22_backup_endpoint_is_accepted_only_when_exact(self) -> None:
        with _env_patch(K22_ENV):
            ep = kpb.load_endpoint("k22", restore=False)
        self.assertEqual(ep.host, "/srv/slacklogger/k22/socket")
        self.assertEqual(ep.port, "55434")

    def test_k22_profile_is_refused_for_restore(self) -> None:
        with _env_patch(K22_ENV), self.assertRaises(kpb.ToolError) as ctx:
            kpb.load_endpoint("k22", restore=True)
        self.assertEqual(ctx.exception.code, "profile_forbidden")

    def test_mode_must_match_profile(self) -> None:
        env = dict(K22_ENV, SLACKLOGGER_MODE="d0")
        with _env_patch(env), self.assertRaises(kpb.ToolError) as ctx:
            kpb.load_endpoint("k22", restore=False)
        self.assertEqual(ctx.exception.code, "mode_required")

    def test_k22_other_port_database_or_role_is_refused(self) -> None:
        for key, value in (("PGPORT", "55600"), ("PGDATABASE", "other_db"), ("PGUSER", "postgres")):
            env = dict(K22_ENV, **{key: value})
            with self.subTest(key=key), _env_patch(env), self.assertRaises(kpb.ToolError):
                kpb.load_endpoint("k22", restore=False)

    def test_scratch_profile_refuses_k22_port_database_and_socket(self) -> None:
        cases = [
            {"PGPORT": "55434"},
            {"PGPORT": "5432"},
            {"PGDATABASE": "slacklogger_k22"},
            {"PGHOST": "/srv/slacklogger/k22/socket"},
            {"PGHOST": "/srv/slacklogger/k22/other"},
        ]
        for case in cases:
            env = dict(SCRATCH_SOURCE_ENV, **case)
            with self.subTest(case=case), _env_patch(env), self.assertRaises(kpb.ToolError):
                kpb.load_endpoint("pg17-scratch", restore=False)

    def test_scratch_restore_requires_scratch_restore_database_and_owner(self) -> None:
        with _env_patch(SCRATCH_RESTORE_ENV):
            ep = kpb.load_endpoint("pg17-scratch", restore=True)
        self.assertEqual(ep.port, "55632")
        env = dict(SCRATCH_RESTORE_ENV, PGDATABASE="slacklogger_scratch_source")
        with _env_patch(env), self.assertRaises(kpb.ToolError):
            kpb.load_endpoint("pg17-scratch", restore=True)

    def test_pgpassword_is_refused_even_when_empty(self) -> None:
        for value in ("", "secret-value"):
            env = dict(K22_ENV, PGPASSWORD=value)
            with self.subTest(value=bool(value)), _env_patch(env), self.assertRaises(kpb.ToolError) as ctx:
                kpb.load_endpoint("k22", restore=False)
            self.assertEqual(ctx.exception.code, "password_env_refused")

    def test_passfile_must_be_plain_absolute_remote_path(self) -> None:
        env = dict(K22_ENV, PGPASSFILE="relative/passfile")
        with _env_patch(env), self.assertRaises(kpb.ToolError):
            kpb.load_endpoint("k22", restore=False)
        env = dict(K22_ENV, PGPASSFILE="/home/slackdev/.secrets/pass file")
        with _env_patch(env), self.assertRaises(kpb.ToolError):
            kpb.load_endpoint("k22", restore=False)

    def test_host_alias_rejects_option_like_values(self) -> None:
        with self.assertRaises(kpb.ToolError):
            kpb.validate_host("-oProxyCommand=evil")
        self.assertEqual(kpb.validate_host("slacklogger-wsl"), "slacklogger-wsl")

    def test_cli_has_no_volume_or_plaintext_escape_hatch(self) -> None:
        parser = kpb._build_parser()
        with self.assertRaises(SystemExit), contextlib.redirect_stderr(io.StringIO()):
            parser.parse_args(
                [
                    "backup",
                    "--profile",
                    "pg17-scratch",
                    "--output-dir",
                    "/Volumes/S",
                    "--owner-accepts-plaintext",
                    "--writers-quiesced",
                    "--allow-nonvolume-for-test",
                ]
            )

    def test_required_flags_are_checked_before_any_contact(self) -> None:
        with patch.object(kpb, "run_remote_capture", side_effect=AssertionError("no contact")):
            with self.assertRaises(kpb.ToolError) as ctx:
                kpb.cmd_backup(
                    _ns(profile="k22", output_dir="/Volumes/S", owner_accepts_plaintext=False, writers_quiesced=True)
                )
            self.assertEqual(ctx.exception.code, "owner_acceptance_required")
            with self.assertRaises(kpb.ToolError) as ctx:
                kpb.cmd_backup(
                    _ns(profile="k22", output_dir="/Volumes/S", owner_accepts_plaintext=True, writers_quiesced=False)
                )
            self.assertEqual(ctx.exception.code, "snapshot_mode_required")


class OutputDirectoryTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(os.path.realpath(self._tmp.name))
        self.volumes_root = f"{self.root}/"
        self.repo = self.root / "fake-repo"
        self.repo.mkdir(mode=0o700)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _parent(self, name: str, mode: int = 0o700) -> Path:
        path = self.root / name
        path.mkdir(mode=0o700)
        os.chmod(path, mode)
        return path

    def test_path_outside_volumes_is_refused(self) -> None:
        with self.assertRaises(kpb.ToolError) as ctx:
            kpb.validate_output_parent("/tmp/somewhere")
        self.assertEqual(ctx.exception.code, "output_refused")
        with self.assertRaises(kpb.ToolError):
            kpb.validate_output_parent("/Volumes/")

    def test_repository_path_is_refused(self) -> None:
        parent = self.repo / "private"
        parent.mkdir(mode=0o700)
        with self.assertRaises(kpb.ToolError):
            kpb.validate_output_parent(
                str(parent), volumes_root=self.volumes_root, repo_root=self.repo
            )

    def test_parent_must_be_owner_only_directory(self) -> None:
        open_parent = self._parent("open", mode=0o755)
        with self.assertRaises(kpb.ToolError):
            kpb.validate_output_parent(str(open_parent), volumes_root=self.volumes_root, repo_root=self.repo)

    def test_valid_private_parent_is_accepted(self) -> None:
        parent = self._parent("private")
        resolved = kpb.validate_output_parent(str(parent), volumes_root=self.volumes_root, repo_root=self.repo)
        self.assertEqual(resolved, parent)

    def test_symlink_parent_is_refused(self) -> None:
        target = self._parent("target")
        link = self.root / "link"
        os.symlink(target, link)
        with self.assertRaises(kpb.ToolError):
            kpb.validate_output_parent(str(link), volumes_root=self.volumes_root, repo_root=self.repo)

    def test_existing_run_directory_name_is_not_overwritten(self) -> None:
        parent = self._parent("collision")
        with patch.object(kpb.secrets, "token_hex", return_value="abcd1234"), patch.object(
            kpb, "validate_output_parent", return_value=parent
        ), patch.object(kpb, "volume_info", return_value={"volume_name": "S", "mount_point": "/Volumes/S", "file_system": "APFS", "device_node": "x", "encrypted": "No", "filevault": "No"}), patch.object(
            kpb, "remote_preflight", return_value={"server": GOOD_SERVER, "role": GOOD_ROLE}
        ), patch.object(kpb, "free_bytes", return_value=10**12), patch.object(kpb, "_run_stamp", return_value="20261011T000000Z"), _env_patch(K22_ENV):
            (parent / "k22-plain-backup-20261011T000000Z-abcd1234").mkdir(mode=0o700)
            with self.assertRaises(kpb.ToolError) as ctx:
                kpb.cmd_backup(
                    _ns(profile="k22", output_dir=str(parent), owner_accepts_plaintext=True, writers_quiesced=True, ssh_host="slacklogger-wsl")
                )
            self.assertEqual(ctx.exception.code, "output_exists")

    def test_insufficient_space_is_refused_before_dump(self) -> None:
        parent = self._parent("space")
        with patch.object(kpb, "validate_output_parent", return_value=parent), patch.object(
            kpb, "volume_info", return_value={"volume_name": "S", "mount_point": "/Volumes/S", "file_system": "APFS", "device_node": "x", "encrypted": "No", "filevault": "No"}
        ), patch.object(kpb, "remote_preflight", return_value={"server": dict(GOOD_SERVER, database_bytes=10**10), "role": GOOD_ROLE}), patch.object(
            kpb, "free_bytes", return_value=10**9
        ), patch.object(kpb, "stream_remote_dump", side_effect=AssertionError("must not dump")), _env_patch(K22_ENV):
            with self.assertRaises(kpb.ToolError) as ctx:
                kpb.cmd_backup(
                    _ns(profile="k22", output_dir=str(parent), owner_accepts_plaintext=True, writers_quiesced=True, ssh_host="slacklogger-wsl")
                )
            self.assertEqual(ctx.exception.code, "insufficient_space")
        self.assertEqual(list(parent.iterdir()), [])


class RemotePreflightTests(unittest.TestCase):
    def _run(self, *, role=None, server_num="170011", dump_version=PG_DUMP_VERSION, restore=False):
        role = GOOD_ROLE if role is None else role
        queries = {
            kpb.ROLE_SQL: role,
            kpb.SERVER_SQL: dict(GOOD_SERVER, server_version_num=server_num),
        }

        def fake_query(endpoint, host, sql):
            return queries[sql]

        with _env_patch(SCRATCH_SOURCE_ENV):
            endpoint = kpb.load_endpoint("pg17-scratch", restore=False)
        with patch.object(kpb, "run_remote_capture", return_value=(0, dump_version)), patch.object(
            kpb, "remote_query_json", side_effect=fake_query
        ):
            return kpb.remote_preflight(endpoint, "slacklogger-wsl", restore=restore)

    def test_good_backup_role_and_pg17_are_accepted(self) -> None:
        result = self._run()
        self.assertEqual(result["role"]["role_name"], "slacklogger_backup_ro")

    def test_superuser_role_is_refused(self) -> None:
        bad = dict(GOOD_ROLE, rolsuper=True)
        with self.assertRaises(kpb.ToolError) as ctx:
            self._run(role=bad)
        self.assertEqual(ctx.exception.code, "role_refused")

    def test_role_other_than_backup_role_is_refused(self) -> None:
        bad = dict(GOOD_ROLE, role_name="slacklogger_owner")
        with self.assertRaises(kpb.ToolError):
            self._run(role=bad)

    def test_role_without_pg_read_all_data_is_refused(self) -> None:
        bad = dict(GOOD_ROLE, read_all_data=False)
        with self.assertRaises(kpb.ToolError):
            self._run(role=bad)

    def test_createdb_or_bypassrls_is_refused(self) -> None:
        for key in ("rolcreatedb", "rolcreaterole", "rolbypassrls"):
            bad = dict(GOOD_ROLE, **{key: True})
            with self.subTest(key=key), self.assertRaises(kpb.ToolError):
                self._run(role=bad)

    def test_pg16_dump_or_server_is_refused(self) -> None:
        with self.assertRaises(kpb.ToolError) as ctx:
            self._run(dump_version=b"pg_dump (PostgreSQL) 16.4\n")
        self.assertEqual(ctx.exception.code, "tool_version_mismatch")
        with self.assertRaises(kpb.ToolError) as ctx:
            self._run(server_num="160004")
        self.assertEqual(ctx.exception.code, "server_version_mismatch")


class RemoteQueryParsingTests(unittest.TestCase):
    def test_multiline_json_aggregate_output_is_parsed_as_one_value(self) -> None:
        output = b'BEGIN\n[{"schema_name":"public","table_name":"a","row_count":1}, \n {"schema_name":"public","table_name":"b","row_count":2}]\nCOMMIT\n'
        names = (_names_text([{"schema_name": "public", "table_name": "a"}, {"schema_name": "public", "table_name": "b"}]) + "\n").encode("utf-8")

        def fake_capture(host, command, **kwargs):
            return (0, output) if "json_agg" in command else (0, names)

        with patch.object(kpb, "run_remote_capture", side_effect=fake_capture):
            rows = kpb.remote_table_counts(_scratch_endpoint(), "slacklogger-wsl")
        self.assertEqual([row["table"] for row in rows], ["a", "b"])
        self.assertEqual(sum(row["rows"] for row in rows), 3)

    def test_non_json_remote_output_is_refused(self) -> None:
        with patch.object(kpb, "run_remote_capture", return_value=(0, b"WARNING: something\n")):
            with self.assertRaises(kpb.ToolError) as ctx:
                kpb.remote_query_json(_scratch_endpoint(), "slacklogger-wsl", kpb.ROLE_SQL)
        self.assertEqual(ctx.exception.code, "remote_query_invalid")


def _scratch_endpoint():
    with _env_patch(SCRATCH_SOURCE_ENV):
        return kpb.load_endpoint("pg17-scratch", restore=False)


class RemoteCommandShapeTests(unittest.TestCase):
    def setUp(self) -> None:
        with _env_patch(SCRATCH_SOURCE_ENV):
            self.ep = kpb.load_endpoint("pg17-scratch", restore=False)

    def test_dump_command_streams_to_stdout_without_file_or_password(self) -> None:
        command = kpb.remote_dump_command(self.ep)
        self.assertIn("pg_dump --format=custom --serializable-deferrable", command)
        self.assertNotIn("--file", command)
        self.assertNotIn("-f ", command)
        self.assertNotIn("PGPASSWORD", command)
        self.assertIn(f"TMPDIR={kpb.REMOTE_TMPDIR}", command)
        self.assertNotIn("PGPASSFILE", command)

    def test_passfile_is_remote_path_only_when_given(self) -> None:
        ep = kpb.Endpoint(
            profile="pg17-scratch",
            host=self.ep.host,
            port=self.ep.port,
            database=self.ep.database,
            user=self.ep.user,
            passfile="/home/slackdev/.config/passfile",
        )
        command = kpb.remote_dump_command(ep)
        self.assertIn("PGPASSFILE=/home/slackdev/.config/passfile", command)
        self.assertNotIn("PGPASSWORD", command)

    def test_restore_command_names_database_and_never_writes_sql_to_stdout(self) -> None:
        command = kpb.remote_restore_command(self.ep)
        self.assertIn("pg_restore --no-owner --no-privileges --exit-on-error", command)
        self.assertIn("--single-transaction", command)
        self.assertIn("-d slacklogger_scratch_source", command)

    def test_counting_sql_is_read_only_and_has_no_row_content(self) -> None:
        wrapper = kpb.build_table_counts_sql("SELECT 1")
        self.assertIn("READ ONLY DEFERRABLE", wrapper)
        for sql in (kpb.TABLE_COUNT_SQL_BUILDER, wrapper):
            self.assertNotRegex(sql.upper(), r"\b(INSERT|UPDATE|DELETE|DROP|ALTER|CREATE|TRUNCATE)\b")


def _names_text(rows) -> str:
    """Build the step-1 text the way the catalog builder does (%L literal, %I identifier)."""

    pieces = []
    for row in rows:
        schema, table = row["schema_name"], row["table_name"]
        pieces.append(
            f"SELECT '{schema}'::text AS schema_name, '{table}'::text AS table_name, "
            f"count(*)::bigint AS row_count FROM \"{schema}\".\"{table}\""
        )
    return " UNION ALL ".join(pieces)


COUNT_WRAPPER_PREFIX = "BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE; SELECT coalesce"
GOOD_NAMES_TEXT = _names_text(GOOD_COUNTS)


class TwoStepCountTests(unittest.TestCase):
    def test_source_never_uses_xml_counting_functions(self) -> None:
        source = Path(kpb.__file__).read_text(encoding="utf-8")
        self.assertNotIn("query_to_xml", source)
        self.assertNotIn("xpath", source.lower())

    def test_catalog_builder_reads_only_the_catalog(self) -> None:
        self.assertIn("pg_class", kpb.TABLE_COUNT_SQL_BUILDER)
        self.assertNotIn("query_to_xml", kpb.TABLE_COUNT_SQL_BUILDER)
        kpb.assert_owner_read_only_sql(kpb.TABLE_COUNT_SQL_BUILDER)

    def test_generated_shape_is_accepted_and_counted(self) -> None:
        self.assertEqual(kpb.assert_generated_count_sql(GOOD_NAMES_TEXT), 2)

    def test_table_names_that_look_like_keywords_are_accepted(self) -> None:
        # %I leaves a plain lowercase name unquoted, so "comment" and "set" can
        # appear bare after FROM.  Both forms must pass the structural check.
        pieces = [
            "SELECT 'public'::text AS schema_name, 'comment'::text AS table_name, count(*)::bigint AS row_count FROM public.comment",
            "SELECT 'public'::text AS schema_name, 'set'::text AS table_name, count(*)::bigint AS row_count FROM \"public\".\"set\"",
            "SELECT 'public'::text AS schema_name, 'lock'::text AS table_name, count(*)::bigint AS row_count FROM public.lock",
            "SELECT 'public'::text AS schema_name, 'do'::text AS table_name, count(*)::bigint AS row_count FROM public.do",
        ]
        self.assertEqual(kpb.assert_generated_count_sql(" UNION ALL ".join(pieces)), 4)

    def test_quoted_name_with_quote_and_semicolon_is_accepted_as_data(self) -> None:
        text = (
            "SELECT 'public'::text AS schema_name, 'a;''b'::text AS table_name, count(*)::bigint AS row_count "
            "FROM \"public\".\"a;'b\""
        )
        self.assertEqual(kpb.assert_generated_count_sql(text), 1)

    def test_write_or_ddl_injected_into_generated_text_is_refused(self) -> None:
        bad = [
            GOOD_NAMES_TEXT + "; DROP TABLE messages",
            GOOD_NAMES_TEXT + " UNION ALL DELETE FROM messages",
            GOOD_NAMES_TEXT.replace("count(*)", "set_config('x','y',false)"),
            "SELECT 1 AS schema_name",
            "",
        ]
        for text in bad:
            with self.subTest(text=text[:60]), self.assertRaises(kpb.ToolError) as ctx:
                kpb.assert_generated_count_sql(text)
            self.assertEqual(ctx.exception.code, "owner_sql_refused")

    def test_empty_catalog_returns_no_rows_without_step_two(self) -> None:
        calls = []

        def fake_text(ep, host, sql):
            calls.append(sql)
            return ""

        ep = _endpoint_for_tests()
        with patch.object(kpb, "remote_text_query", side_effect=fake_text), patch.object(
            kpb, "remote_query_json", side_effect=AssertionError("step two must not run")
        ):
            self.assertEqual(kpb.remote_table_counts(ep, "slacklogger-wsl"), [])
        self.assertEqual(calls, [kpb.TABLE_COUNT_SQL_BUILDER])

    def test_step_one_text_is_fed_into_step_two_and_rows_are_normalized(self) -> None:
        sent = []

        def fake_json(ep, host, sql, *, guard_sql=None):
            sent.append((sql, guard_sql))
            return list(reversed(GOOD_COUNTS))

        ep = _endpoint_for_tests()
        with patch.object(kpb, "remote_text_query", return_value=GOOD_NAMES_TEXT), patch.object(
            kpb, "remote_query_json", side_effect=fake_json
        ):
            rows = kpb.remote_table_counts(ep, "slacklogger-wsl")
        self.assertEqual(
            rows,
            [
                {"schema": "public", "table": "_sqlx_migrations", "rows": 15},
                {"schema": "public", "table": "messages", "rows": 600},
            ],
        )
        sql, guard = sent[0]
        self.assertTrue(sql.startswith(COUNT_WRAPPER_PREFIX))
        self.assertIn(GOOD_NAMES_TEXT, sql)
        self.assertEqual(guard, kpb.build_table_counts_sql("SELECT 1"))

    def test_row_count_must_match_catalog_list(self) -> None:
        ep = _endpoint_for_tests()
        with patch.object(kpb, "remote_text_query", return_value=GOOD_NAMES_TEXT), patch.object(
            kpb, "remote_query_json", return_value=GOOD_COUNTS[:1]
        ), self.assertRaises(kpb.ToolError) as ctx:
            kpb.remote_table_counts(ep, "slacklogger-wsl")
        self.assertEqual(ctx.exception.code, "remote_query_invalid")

    def test_duplicate_table_rows_are_refused(self) -> None:
        duplicate = [GOOD_COUNTS[0], GOOD_COUNTS[0]]
        ep = _endpoint_for_tests()
        with patch.object(kpb, "remote_text_query", return_value=GOOD_NAMES_TEXT), patch.object(
            kpb, "remote_query_json", return_value=duplicate
        ), self.assertRaises(kpb.ToolError) as ctx:
            kpb.remote_table_counts(ep, "slacklogger-wsl")
        self.assertEqual(ctx.exception.code, "remote_query_invalid")


def _endpoint_for_tests():
    with _env_patch(K22_ENV):
        return kpb.load_endpoint("k22", restore=False)


class StreamingTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.dir = Path(self._tmp.name)
        os.chmod(self.dir, 0o700)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_stream_writes_hash_and_size(self) -> None:
        payload = b"PGDMP" + b"x" * (3 * kpb.CHUNK_BYTES + 17)
        sink = io.BytesIO()
        with patch.object(kpb.subprocess, "Popen", return_value=_FakeProc(payload)):
            total, digest = kpb.stream_remote_dump("slacklogger-wsl", "dump", sink)
        self.assertEqual(total, len(payload))
        self.assertEqual(digest, hashlib.sha256(payload).hexdigest())
        self.assertEqual(sink.getvalue(), payload)

    def test_non_custom_format_output_is_refused(self) -> None:
        proc = _FakeProc(b"-- SQL dump\nCREATE TABLE x();\n")
        with patch.object(kpb.subprocess, "Popen", return_value=proc), self.assertRaises(kpb.ToolError) as ctx:
            kpb.stream_remote_dump("slacklogger-wsl", "dump", io.BytesIO())
        self.assertEqual(ctx.exception.code, "dump_format_invalid")
        self.assertTrue(proc.killed)

    def test_remote_failure_is_reported_without_stderr_text(self) -> None:
        with patch.object(kpb.subprocess, "Popen", return_value=_FakeProc(b"PGDMPabc", returncode=1)), self.assertRaises(
            kpb.ToolError
        ) as ctx:
            kpb.stream_remote_dump("slacklogger-wsl", "dump", io.BytesIO())
        self.assertEqual(ctx.exception.code, "pg_dump_failed")
        self.assertNotIn("diagnostics", ctx.exception.message)

    def test_failed_backup_leaves_no_partial_or_dump(self) -> None:
        parent = self.dir / "parent"
        parent.mkdir(mode=0o700)
        with _env_patch(SCRATCH_SOURCE_ENV):
            patches = [
                patch.object(kpb, "validate_output_parent", return_value=parent),
                patch.object(kpb, "volume_info", return_value={"volume_name": "S", "mount_point": "/Volumes/S", "file_system": "APFS", "device_node": "x", "encrypted": "No", "filevault": "No"}),
                patch.object(kpb, "remote_preflight", return_value={"server": GOOD_SERVER, "role": GOOD_ROLE}),
                patch.object(kpb, "free_bytes", return_value=10**12),
            ]
            for item in patches:
                item.start()
            try:
                with patch.object(kpb.subprocess, "Popen", return_value=_FakeProc(b"PGDMPpartial", returncode=1)):
                    with self.assertRaises(kpb.ToolError):
                        kpb.cmd_backup(
                            _ns(profile="pg17-scratch", output_dir=str(parent), owner_accepts_plaintext=True, writers_quiesced=True, ssh_host="slacklogger-wsl")
                        )
            finally:
                for item in patches:
                    item.stop()
        self.assertEqual(list(parent.iterdir()), [])


class ManifestAndAcceptanceTests(unittest.TestCase):
    def _manifest(self, mode: str = kpb.MODE_QUIESCED, env: dict | None = None, role: dict | None = None) -> dict:
        with _env_patch(env or SCRATCH_SOURCE_ENV):
            ep = kpb.load_endpoint("pg17-scratch" if env is None else "k22", restore=False)
        counts = [
            {"schema": "public", "table": "messages", "rows": 600},
            {"schema": "public", "table": "_sqlx_migrations", "rows": 15},
        ]
        return kpb.build_manifest(
            ep=ep,
            created_at="2026-10-11T00:00:00Z",
            ssh_host="slacklogger-wsl",
            volume={"volume_name": "S", "mount_point": "/Volumes/S", "file_system": "APFS", "device_node": "/dev/disk7s1", "encrypted": "No", "filevault": "No"},
            preflight={"server": GOOD_SERVER, "role": role or GOOD_ROLE},
            dump_bytes=12345,
            dump_sha256="a" * 64,
            dump_tool_line="pg_dump (PostgreSQL) 17.11",
            elapsed_seconds=1.5,
            toc={"entries": 3, "table_data_entries": 1},
            counts=counts,
            migration=GOOD_MIGRATION,
            passfile_used=False,
            mode=mode,
        )

    def test_manifest_declares_plaintext_fields_and_no_secret(self) -> None:
        manifest = self._manifest()
        self.assertTrue(manifest["plaintext"])
        self.assertTrue(manifest["owner_accepted_plaintext"])
        self.assertFalse(manifest["remote"]["plaintext_on_remote_disk"])
        self.assertEqual(manifest["encryption"], "none")
        self.assertEqual(manifest["volume"]["encrypted"], "No")
        self.assertEqual(manifest["volume"]["filevault"], "No")
        text = json.dumps(manifest, ensure_ascii=False)
        for forbidden in ("PGPASSWORD", "postgres://", "PGHOST", "/srv/slacklogger", "PGPASSFILE", "owner-repair"):
            self.assertNotIn(forbidden, text)

    def test_manifest_table_digest_matches_listing(self) -> None:
        manifest = self._manifest()
        expected = hashlib.sha256(
            "public.messages|600\npublic._sqlx_migrations|15\n".encode("utf-8")
        ).hexdigest()
        self.assertEqual(manifest["tables"]["tables_sha256"], expected)
        self.assertFalse(manifest["tables"]["reference_only"])

    def test_quiesced_manifest_fields_are_fixed(self) -> None:
        manifest = self._manifest(mode=kpb.MODE_QUIESCED)
        self.assertEqual(manifest["backup_mode"], "writers_quiesced")
        self.assertIs(manifest["writers_quiesced"], True)
        self.assertEqual(manifest["snapshot"], "serializable_deferrable")
        self.assertEqual(manifest["purpose"], "pre_migration_final")
        self.assertNotIn("writers_quiesced_attested", manifest)
        self.assertIn("writers_quiesced_window", manifest["consistency"])
        self.assertIs(manifest["owner_role"]["used"], False)

    def test_live_manifest_fields_are_fixed(self) -> None:
        manifest = self._manifest(mode=kpb.MODE_LIVE)
        self.assertEqual(manifest["backup_mode"], "live_snapshot")
        self.assertIs(manifest["writers_quiesced"], False)
        self.assertEqual(manifest["snapshot"], "serializable_deferrable")
        self.assertEqual(
            manifest["consistency"],
            "transaction_snapshot (writes during dump are excluded; counts are reference values)",
        )
        self.assertEqual(manifest["purpose"], "safety_copy_not_final_pre_migration")
        self.assertIs(manifest["tables"]["reference_only"], True)
        self.assertIn("reference", manifest["tables"]["note"])

    def test_owner_manifest_records_acceptance_and_unverified_identity(self) -> None:
        manifest = self._manifest(mode=kpb.MODE_LIVE, env=K22_OWNER_ENV, role=OWNER_ROLE)
        self.assertEqual(manifest["profile"]["role"], "slacklogger_owner")
        self.assertIs(manifest["owner_role"]["used"], True)
        self.assertEqual(manifest["owner_role"]["acceptance"], kpb.OWNER_ROLE_ACCEPTANCE_SENTENCE)
        self.assertIn("not cryptographically verified", manifest["remote"]["role_identity"])
        self.assertIs(manifest["owner_role"]["read_only_transaction_checked"], True)

    def test_acceptance_text_is_the_fixed_sentence_with_time_and_location(self) -> None:
        text = kpb.build_acceptance_text(
            created_at="2026-10-11T00:00:00Z",
            output_dir=Path("/Volumes/S/x"),
            mode=kpb.MODE_QUIESCED,
            owner_role=False,
        )
        lines = text.decode("utf-8").splitlines()
        self.assertEqual(lines[0], "ownerの判断により、このバックアップは暗号化されていない。SSDはMacから出さない。")
        self.assertIn("2026-10-11T00:00:00Z", lines[1])
        self.assertIn("/Volumes/S/x", lines[2])
        self.assertNotIn(kpb.LIVE_SNAPSHOT_ACCEPTANCE_SENTENCE, lines)
        self.assertIn("writers_quiesced: true", lines)

    def test_live_acceptance_text_records_snapshot_fields_and_owner_role(self) -> None:
        text = kpb.build_acceptance_text(
            created_at="2026-10-11T00:00:00Z",
            output_dir=Path("/Volumes/S/x"),
            mode=kpb.MODE_LIVE,
            owner_role=True,
        ).decode("utf-8")
        for line in (
            kpb.LIVE_SNAPSHOT_ACCEPTANCE_SENTENCE,
            "writers_quiesced: false",
            "snapshot: serializable_deferrable",
            "consistency: transaction_snapshot (writes during dump are excluded; counts are reference values)",
            "purpose: safety_copy_not_final_pre_migration",
            kpb.OWNER_ROLE_ACCEPTANCE_SENTENCE,
        ):
            self.assertIn(line, text)

    def test_diskutil_fields_are_parsed_as_facts(self) -> None:
        info = kpb.parse_diskutil_info(DISKUTIL_TEXT)
        self.assertEqual(info["volume_name"], "S")
        self.assertEqual(info["encrypted"], "No")
        self.assertEqual(info["filevault"], "No")
        self.assertEqual(kpb.parse_diskutil_info("")["encrypted"], "unknown")

    def test_toc_counts_are_entries_only(self) -> None:
        with patch.object(kpb, "run_remote_capture", return_value=(0, TOC_TEXT)):
            counts = kpb.remote_toc_count("slacklogger-wsl", Path("/Volumes/S/x"))
        self.assertEqual(counts, {"entries": 2, "table_data_entries": 1})


class VerifyRestoreTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = Path(os.path.realpath(self._tmp.name))
        os.chmod(self.root, 0o700)
        self.input = self.root / "backup"
        self.input.mkdir(mode=0o700)
        self.dump = b"PGDMP" + b"d" * 4096
        (self.input / kpb.DUMP_NAME).write_bytes(self.dump)
        os.chmod(self.input / kpb.DUMP_NAME, 0o600)
        digest = hashlib.sha256(self.dump).hexdigest()
        manifest = {
            "schema": kpb.MANIFEST_SCHEMA,
            "profile": {"name": "pg17-scratch"},
            "plaintext": True,
            "encryption": "none",
            "backup_mode": kpb.MODE_QUIESCED,
            "writers_quiesced": True,
            "owner_accepted_plaintext": True,
            "remote": {"plaintext_on_remote_disk": False},
            "dump": {"file": kpb.DUMP_NAME, "sha256": digest, "bytes": len(self.dump)},
            "tables": {
                "rows": [{"schema": "public", "table": "messages", "rows": 600}, {"schema": "public", "table": "_sqlx_migrations", "rows": 15}],
                "tables_sha256": kpb.tables_digest(
                    sorted(
                        [{"schema": "public", "table": "messages", "rows": 600}, {"schema": "public", "table": "_sqlx_migrations", "rows": 15}],
                        key=lambda item: (item["schema"], item["table"]),
                    )
                ),
            },
            "server": {"migration_max_version": GOOD_MIGRATION["max_version"]},
        }
        (self.input / kpb.MANIFEST_NAME).write_text(json.dumps(manifest), encoding="utf-8")
        os.chmod(self.input / kpb.MANIFEST_NAME, 0o600)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_manifest_recording_remote_plaintext_copy_is_refused(self) -> None:
        path = self.input / kpb.MANIFEST_NAME
        value = json.loads(path.read_text(encoding="utf-8"))
        value["remote"]["plaintext_on_remote_disk"] = True
        path.write_text(json.dumps(value), encoding="utf-8")
        with self.assertRaises(kpb.ToolError) as ctx:
            kpb.load_manifest(path)
        self.assertEqual(ctx.exception.code, "manifest_invalid")

    def test_k22_profile_refused_without_any_remote_contact(self) -> None:
        with _env_patch(K22_ENV), patch.object(kpb, "run_remote_capture", side_effect=AssertionError("no contact")):
            with self.assertRaises(kpb.ToolError) as ctx:
                kpb.cmd_verify_restore(_ns(profile="k22", input_dir=str(self.input), ssh_host="slacklogger-wsl"))
        self.assertEqual(ctx.exception.code, "profile_forbidden")

    def test_k22_endpoint_on_scratch_profile_refused_without_contact(self) -> None:
        env = dict(SCRATCH_RESTORE_ENV, PGPORT="55434", PGHOST="/srv/slacklogger/k22/socket", PGDATABASE="slacklogger_k22")
        with _env_patch(env), patch.object(kpb, "run_remote_capture", side_effect=AssertionError("no contact")):
            with self.assertRaises(kpb.ToolError):
                kpb.cmd_verify_restore(_ns(profile="pg17-scratch", input_dir=str(self.input), ssh_host="slacklogger-wsl"))

    def _run_verify(self, *, empty_relations: int = 0, counts=None, restore_rc: int = 0, allow_row_delta=None):
        queries = {
            kpb.ROLE_SQL: dict(GOOD_ROLE, role_name="scratch_owner"),
            kpb.SERVER_SQL: GOOD_SERVER,
            kpb.EMPTY_TARGET_SQL: {"user_relations": empty_relations},
            kpb.MIGRATION_SQL: GOOD_MIGRATION,
        }

        actual = counts if counts is not None else GOOD_COUNTS

        def fake_text(endpoint, host, sql):
            self.assertEqual(sql, kpb.TABLE_COUNT_SQL_BUILDER)
            return _names_text(actual)

        def fake_query(endpoint, host, sql, *, guard_sql=None):
            if sql.startswith(COUNT_WRAPPER_PREFIX):
                return actual
            return queries[sql]

        def fake_capture(host, command, *, stdin_path=None):
            if stdin_path is not None:
                self.restore_calls.append(command)
                return restore_rc, b""
            return 0, PG_DUMP_VERSION.replace(b"pg_dump", b"pg_restore")

        self.restore_calls = []
        with _env_patch(SCRATCH_RESTORE_ENV), patch.object(
            kpb, "run_remote_capture", side_effect=fake_capture
        ), patch.object(kpb, "remote_query_json", side_effect=fake_query), patch.object(
            kpb, "remote_text_query", side_effect=fake_text
        ):
            return kpb.cmd_verify_restore(
                _ns(
                    profile="pg17-scratch",
                    input_dir=str(self.input),
                    ssh_host="slacklogger-wsl",
                    allow_row_delta=allow_row_delta,
                )
            )

    def _make_live(self) -> None:
        path = self.input / kpb.MANIFEST_NAME
        value = json.loads(path.read_text(encoding="utf-8"))
        value["backup_mode"] = kpb.MODE_LIVE
        value["writers_quiesced"] = False
        path.write_text(json.dumps(value), encoding="utf-8")

    def test_live_manifest_default_restore_is_exact_and_refused(self) -> None:
        self._make_live()
        with self.assertRaises(kpb.ToolError) as ctx:
            self._run_verify(
                counts=[
                    {"schema_name": "public", "table_name": "messages", "row_count": 601},
                    {"schema_name": "public", "table_name": "_sqlx_migrations", "row_count": 15},
                ]
            )
        self.assertEqual(ctx.exception.code, "row_count_mismatch")
        self.assertEqual(ctx.exception.details[0]["table"], "public.messages")
        self.assertEqual(ctx.exception.details[0]["delta"], 1)

    def test_live_manifest_with_row_delta_accepts_and_reports_differences(self) -> None:
        self._make_live()
        summary = self._run_verify(
            counts=[
                {"schema_name": "public", "table_name": "messages", "row_count": 601},
                {"schema_name": "public", "table_name": "_sqlx_migrations", "row_count": 15},
            ],
            allow_row_delta=5,
        )
        self.assertEqual(summary["status"], "ok")
        self.assertEqual(summary["row_check"], "live_tolerance_5")
        self.assertEqual([item["table"] for item in summary["table_differences"]], ["public.messages"])

    def test_live_manifest_row_delta_limit_is_enforced(self) -> None:
        self._make_live()
        with self.assertRaises(kpb.ToolError) as ctx:
            self._run_verify(
                counts=[
                    {"schema_name": "public", "table_name": "messages", "row_count": 620},
                    {"schema_name": "public", "table_name": "_sqlx_migrations", "row_count": 15},
                ],
                allow_row_delta=5,
            )
        self.assertEqual(ctx.exception.code, "row_count_mismatch")

    def test_quiesced_manifest_refuses_row_delta_before_restore(self) -> None:
        with self.assertRaises(kpb.ToolError) as ctx:
            self._run_verify(allow_row_delta=5)
        self.assertEqual(ctx.exception.code, "allow_row_delta_not_applicable")
        self.assertEqual(self.restore_calls, [])

    def test_good_restore_matches_manifest(self) -> None:
        summary = self._run_verify()
        self.assertEqual(summary["status"], "ok")
        self.assertEqual(summary["rows_total"], 615)
        self.assertEqual(len(self.restore_calls), 1)
        self.assertIn("--no-owner", self.restore_calls[0])

    def test_non_empty_target_is_refused_before_restore(self) -> None:
        with self.assertRaises(kpb.ToolError) as ctx:
            self._run_verify(empty_relations=2)
        self.assertEqual(ctx.exception.code, "target_not_empty")
        self.assertEqual(self.restore_calls, [])

    def test_digest_mismatch_is_refused_before_restore(self) -> None:
        tampered = bytearray(self.dump)
        tampered[2000] ^= 0x01
        (self.input / kpb.DUMP_NAME).write_bytes(bytes(tampered))
        with self.assertRaises(kpb.ToolError) as ctx:
            self._run_verify()
        self.assertEqual(ctx.exception.code, "digest_mismatch")
        self.assertEqual(self.restore_calls, [])

    def test_row_count_mismatch_is_reported(self) -> None:
        with self.assertRaises(kpb.ToolError) as ctx:
            self._run_verify(counts=[{"schema_name": "public", "table_name": "messages", "row_count": 599}])
        self.assertEqual(ctx.exception.code, "row_count_mismatch")

    def test_pg_restore_failure_is_reported(self) -> None:
        with self.assertRaises(kpb.ToolError) as ctx:
            self._run_verify(restore_rc=1)
        self.assertEqual(ctx.exception.code, "pg_restore_failed")


class OwnerRoleEndpointTests(unittest.TestCase):
    def test_owner_is_accepted_for_k22_backup_endpoint(self) -> None:
        with _env_patch(K22_OWNER_ENV):
            ep = kpb.load_endpoint("k22", restore=False)
        self.assertEqual(ep.user, "slacklogger_owner")

    def test_owner_is_refused_for_k22_restore(self) -> None:
        with _env_patch(K22_OWNER_ENV), self.assertRaises(kpb.ToolError) as ctx:
            kpb.load_endpoint("k22", restore=True)
        self.assertEqual(ctx.exception.code, "profile_forbidden")

    def test_owner_is_refused_for_scratch_restore(self) -> None:
        env = dict(SCRATCH_RESTORE_ENV, PGUSER="slacklogger_owner")
        with _env_patch(env), self.assertRaises(kpb.ToolError):
            kpb.load_endpoint("pg17-scratch", restore=True)

    def test_other_privileged_roles_are_refused_on_k22(self) -> None:
        for name in ("postgres", "slacklogger_app", "team_reader", "slacklogger_owner2", "scratch_owner"):
            env = dict(K22_ENV, PGUSER=name)
            with self.subTest(role=name), _env_patch(env), self.assertRaises(kpb.ToolError) as ctx:
                kpb.load_endpoint("k22", restore=False)
            self.assertEqual(ctx.exception.code, "role_refused")

    def test_owner_may_use_only_the_fixed_passfile_path(self) -> None:
        with _env_patch(dict(K22_OWNER_ENV, PGPASSFILE=kpb.OWNER_PASSFILE)):
            ep = kpb.load_endpoint("k22", restore=False)
        self.assertEqual(ep.passfile, kpb.OWNER_PASSFILE)
        for other in (
            "/srv/slacklogger/k22/secrets/other/new-auth.pgpass",
            "/home/slackdev/.pgpass",
            "/srv/slacklogger/k22/secrets/owner-repair-20261005T155528Z/",
        ):
            with self.subTest(path=other), _env_patch(dict(K22_OWNER_ENV, PGPASSFILE=other)), self.assertRaises(
                kpb.ToolError
            ) as ctx:
                kpb.load_endpoint("k22", restore=False)
            self.assertEqual(ctx.exception.code, "passfile_refused")

    def test_backup_role_passfile_rule_is_unchanged(self) -> None:
        with _env_patch(dict(K22_ENV, PGPASSFILE="/home/slackdev/.config/passfile")):
            ep = kpb.load_endpoint("k22", restore=False)
        self.assertEqual(ep.user, "slacklogger_backup_ro")

    def test_owner_is_accepted_for_scratch_source_only(self) -> None:
        with _env_patch(SCRATCH_OWNER_SOURCE_ENV):
            ep = kpb.load_endpoint("pg17-scratch", restore=False)
        self.assertEqual(ep.user, "slacklogger_owner")
        env = dict(SCRATCH_OWNER_SOURCE_ENV, PGDATABASE="slacklogger_scratch_restore")
        with _env_patch(env), self.assertRaises(kpb.ToolError):
            kpb.load_endpoint("pg17-scratch", restore=False)


class SnapshotModeAndOwnerFlagTests(unittest.TestCase):
    def _no_contact(self):
        return patch.multiple(
            kpb,
            run_remote_capture=patch_side_effect("no contact"),
            remote_query_json=patch_side_effect("no contact"),
        )

    def test_neither_snapshot_mode_is_refused(self) -> None:
        with _env_patch(K22_ENV), self._no_contact(), self.assertRaises(kpb.ToolError) as ctx:
            kpb.cmd_backup(_ns(profile="k22", output_dir="/Volumes/S", owner_accepts_plaintext=True))
        self.assertEqual(ctx.exception.code, "snapshot_mode_required")

    def test_both_snapshot_modes_are_refused(self) -> None:
        with _env_patch(K22_ENV), self._no_contact(), self.assertRaises(kpb.ToolError) as ctx:
            kpb.cmd_backup(
                _ns(
                    profile="k22",
                    output_dir="/Volumes/S",
                    owner_accepts_plaintext=True,
                    writers_quiesced=True,
                    live_snapshot_accepted=True,
                )
            )
        self.assertEqual(ctx.exception.code, "snapshot_mode_conflict")

    def test_select_snapshot_mode_returns_one_mode(self) -> None:
        self.assertEqual(
            kpb.select_snapshot_mode(writers_quiesced=True, live_snapshot_accepted=False), kpb.MODE_QUIESCED
        )
        self.assertEqual(
            kpb.select_snapshot_mode(writers_quiesced=False, live_snapshot_accepted=True), kpb.MODE_LIVE
        )

    def test_owner_without_read_only_flag_is_refused_before_contact(self) -> None:
        with _env_patch(K22_OWNER_ENV), self._no_contact(), self.assertRaises(kpb.ToolError) as ctx:
            kpb.cmd_backup(
                _ns(profile="k22", output_dir="/Volumes/S", owner_accepts_plaintext=True, live_snapshot_accepted=True)
            )
        self.assertEqual(ctx.exception.code, "owner_role_acceptance_required")

    def test_owner_flag_with_backup_role_is_refused_before_contact(self) -> None:
        with _env_patch(K22_ENV), self._no_contact(), self.assertRaises(kpb.ToolError) as ctx:
            kpb.cmd_backup(
                _ns(
                    profile="k22",
                    output_dir="/Volumes/S",
                    owner_accepts_plaintext=True,
                    live_snapshot_accepted=True,
                    owner_role_read_only_accepted=True,
                )
            )
        self.assertEqual(ctx.exception.code, "owner_role_flag_unexpected")

    def test_parser_exposes_both_modes_and_owner_flag(self) -> None:
        parser = kpb._build_parser()
        args = parser.parse_args(
            [
                "backup",
                "--profile",
                "k22",
                "--output-dir",
                "/Volumes/S/x",
                "--owner-accepts-plaintext",
                "--live-snapshot-accepted",
                "--owner-role-read-only-accepted",
            ]
        )
        self.assertTrue(args.live_snapshot_accepted)
        self.assertFalse(args.writers_quiesced)
        self.assertTrue(args.owner_role_read_only_accepted)


class OwnerPreflightTests(unittest.TestCase):
    def _preflight(self, role: dict, *, restore: bool = False):
        with _env_patch(K22_OWNER_ENV):
            ep = kpb.load_endpoint("k22", restore=False)
        seen: list[str] = []

        def fake_query(endpoint, host, sql):
            seen.append(sql)
            if sql == kpb.OWNER_ROLE_SQL:
                return role
            if sql == kpb.SERVER_SQL:
                return GOOD_SERVER
            raise AssertionError("unexpected statement")

        with patch.object(kpb, "run_remote_capture", return_value=(0, PG_DUMP_VERSION)), patch.object(
            kpb, "remote_query_json", side_effect=fake_query
        ):
            result = kpb.remote_preflight(ep, "slacklogger-wsl", restore=restore)
        return result, seen

    def test_read_only_owner_is_accepted_without_read_all_data(self) -> None:
        result, seen = self._preflight(OWNER_ROLE)
        self.assertEqual(result["role"]["role_name"], "slacklogger_owner")
        self.assertIn(kpb.OWNER_ROLE_SQL, seen)
        self.assertNotIn(kpb.ROLE_SQL, seen)

    def test_owner_role_check_runs_inside_read_only_transaction(self) -> None:
        self.assertTrue(kpb.OWNER_ROLE_SQL.startswith("BEGIN READ ONLY;"))
        self.assertIn("transaction_read_only", kpb.OWNER_ROLE_SQL)

    def test_owner_with_extra_privilege_or_wrong_identity_is_refused(self) -> None:
        cases = [
            dict(OWNER_ROLE, rolsuper=True),
            dict(OWNER_ROLE, rolcreatedb=True),
            dict(OWNER_ROLE, rolcreaterole=True),
            dict(OWNER_ROLE, rolbypassrls=True),
            dict(OWNER_ROLE, rolcanlogin=False),
            dict(OWNER_ROLE, read_only_tx=False),
            dict(OWNER_ROLE, role_name="slacklogger_backup_ro"),
        ]
        for role in cases:
            with self.subTest(role=role), self.assertRaises(kpb.ToolError) as ctx:
                self._preflight(role)
            self.assertEqual(ctx.exception.code, "role_refused")

    def test_owner_restore_path_is_not_possible(self) -> None:
        with _env_patch(K22_OWNER_ENV), self.assertRaises(kpb.ToolError):
            kpb.load_endpoint("k22", restore=True)


class OwnerSqlGuardTests(unittest.TestCase):
    def test_read_only_constants_pass_the_owner_guard(self) -> None:
        for sql in (
            kpb.ROLE_SQL,
            kpb.OWNER_ROLE_SQL,
            kpb.SERVER_SQL,
            kpb.MIGRATION_SQL,
            kpb.TABLE_COUNT_SQL_BUILDER,
            kpb.build_table_counts_sql("SELECT 1"),
            kpb.build_table_counts_sql(GOOD_NAMES_TEXT),
        ):
            with self.subTest(sql=sql[:40]):
                kpb.assert_owner_read_only_sql(sql)

    def test_write_ddl_and_locking_statements_are_refused(self) -> None:
        refused = [
            "INSERT INTO messages VALUES (1)",
            "insert into messages select 1",
            "UPDATE messages SET body = 'x'",
            "DELETE FROM messages",
            "DROP TABLE messages",
            "CREATE TABLE x (a int)",
            "ALTER TABLE messages ADD COLUMN c int",
            "TRUNCATE messages",
            "GRANT SELECT ON messages TO public",
            "SELECT * INTO copied FROM messages",
            "SELECT * FROM messages FOR UPDATE",
            "SELECT set_config('x', 'y', false)",
            "SELECT pg_advisory_lock(1)",
            "SELECT pg_terminate_backend(1)",
            "SELECT nextval('seq')",
            "COPY messages TO STDOUT",
            "BEGIN READ ONLY; DELETE FROM messages; COMMIT",
            "SELECT 1; DROP TABLE messages",
            "ROLLBACK",
            "CALL some_procedure()",
        ]
        for sql in refused:
            with self.subTest(sql=sql), self.assertRaises(kpb.ToolError) as ctx:
                kpb.assert_owner_read_only_sql(sql)
            self.assertEqual(ctx.exception.code, "owner_sql_refused")

    def test_owner_remote_query_refuses_write_before_any_ssh_call(self) -> None:
        with _env_patch(K22_OWNER_ENV):
            ep = kpb.load_endpoint("k22", restore=False)
        with patch.object(kpb.subprocess, "run", side_effect=AssertionError("no ssh")), self.assertRaises(
            kpb.ToolError
        ) as ctx:
            kpb.remote_query_json(ep, "slacklogger-wsl", "DELETE FROM messages")
        self.assertEqual(ctx.exception.code, "owner_sql_refused")

    def test_owner_dump_command_is_pg_dump_only(self) -> None:
        with _env_patch(K22_OWNER_ENV):
            ep = kpb.load_endpoint("k22", restore=False)
        command = kpb.remote_dump_command(ep)
        self.assertIn("pg_dump --format=custom --serializable-deferrable --no-password", command)
        self.assertIn("PGUSER=slacklogger_owner", command)
        for forbidden in ("psql", "--file", "-f ", "--no-owner", "PGPASSWORD", "pg_restore"):
            self.assertNotIn(forbidden, command)


class _RemoteRecorder:
    """Stands in for ssh.  Records every remote command and answers read-only queries."""

    def __init__(self, role: dict) -> None:
        self.commands: list[str] = []
        self.dump_commands: list[str] = []
        self._answers = {
            kpb.OWNER_ROLE_SQL: role,
            kpb.SERVER_SQL: GOOD_SERVER,
            kpb.MIGRATION_SQL: GOOD_MIGRATION,
        }
        self.count_sql: list[str] = []

    def run(self, argv, **kwargs):
        command = argv[-1]
        self.commands.append(command)
        if "--version" in command:
            out = PG_DUMP_VERSION
        elif "pg_restore --list" in command:
            out = TOC_TEXT
        elif " psql " in command:
            sql = shlex.split(command[command.index(" -c ") + len(" -c ") :])[0]
            if sql == kpb.TABLE_COUNT_SQL_BUILDER:
                out = GOOD_NAMES_TEXT.encode("utf-8") + b"\n"
            elif sql.startswith(COUNT_WRAPPER_PREFIX):
                self.count_sql.append(sql)
                out = b"BEGIN\n" + json.dumps(GOOD_COUNTS).encode("utf-8") + b"\nCOMMIT\n"
            else:
                out = b"BEGIN\n" + json.dumps(self._answers[sql]).encode("utf-8") + b"\nCOMMIT\n"
        else:
            raise AssertionError("unexpected remote command")
        return subprocess.CompletedProcess(argv, 0, stdout=out, stderr=b"")

    def popen(self, argv, **kwargs):
        self.dump_commands.append(argv[-1])
        return _FakeProc(b"PGDMP" + b"d" * 2048)


class OwnerEndToEndTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.parent = Path(os.path.realpath(self._tmp.name))
        os.chmod(self.parent, 0o700)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_owner_live_backup_issues_only_read_commands(self) -> None:
        recorder = _RemoteRecorder(OWNER_ROLE)
        volume = {"volume_name": "S", "mount_point": "/Volumes/S", "file_system": "APFS", "device_node": "x", "encrypted": "No", "filevault": "No"}
        with _env_patch(K22_OWNER_ENV), patch.object(
            kpb, "validate_output_parent", return_value=self.parent
        ), patch.object(kpb, "volume_info", return_value=volume), patch.object(
            kpb, "free_bytes", return_value=10**12
        ), patch.object(kpb.subprocess, "run", side_effect=recorder.run), patch.object(
            kpb.subprocess, "Popen", side_effect=recorder.popen
        ):
            summary = kpb.cmd_backup(
                _ns(
                    profile="k22",
                    output_dir=str(self.parent),
                    owner_accepts_plaintext=True,
                    live_snapshot_accepted=True,
                    owner_role_read_only_accepted=True,
                    ssh_host="slacklogger-wsl",
                )
            )
        self.assertEqual(summary["backup_mode"], kpb.MODE_LIVE)
        self.assertEqual(summary["backup_role"], "slacklogger_owner")
        self.assertEqual(len(recorder.dump_commands), 1)
        psql = [command for command in recorder.commands if " psql " in command]
        self.assertTrue(psql)
        for command in psql + recorder.dump_commands:
            self.assertIn("PGUSER=slacklogger_owner", command)
            self.assertNotIn("PGPASSWORD", command)
        for command in psql:
            sql = shlex.split(command[command.index(" -c ") + len(" -c ") :])[0]
            kpb.assert_owner_read_only_sql(sql)
            self.assertIsNone(WRITE_WORD_RE.search(sql), "a write or DDL word reached the owner session")
        run_dir = Path(summary["output_dir"])
        manifest = json.loads((run_dir / kpb.MANIFEST_NAME).read_text(encoding="utf-8"))
        self.assertIs(manifest["writers_quiesced"], False)
        self.assertEqual(manifest["owner_role"]["acceptance"], kpb.OWNER_ROLE_ACCEPTANCE_SENTENCE)
        acceptance = (run_dir / kpb.ACCEPTANCE_NAME).read_text(encoding="utf-8")
        self.assertIn(kpb.LIVE_SNAPSHOT_ACCEPTANCE_SENTENCE, acceptance)
        self.assertIn(kpb.OWNER_ROLE_ACCEPTANCE_SENTENCE, acceptance)


class RowDeltaTests(unittest.TestCase):
    def _manifest(self, mode: str) -> dict:
        rows = [{"schema": "public", "table": "a", "rows": 10}, {"schema": "public", "table": "b", "rows": 20}]
        return {
            "backup_mode": mode,
            "tables": {"rows": rows, "tables_sha256": kpb.tables_digest(rows)},
        }

    def _counts(self, a: int, b: int) -> list[dict]:
        return [{"schema": "public", "table": "a", "rows": a}, {"schema": "public", "table": "b", "rows": b}]

    def test_live_default_is_exact(self) -> None:
        with self.assertRaises(kpb.ToolError) as ctx:
            kpb.check_restored_counts(self._manifest(kpb.MODE_LIVE), self._counts(11, 20), allow_row_delta=None)
        self.assertEqual(ctx.exception.code, "row_count_mismatch")
        self.assertEqual(ctx.exception.details, [{"table": "public.a", "manifest_rows": 10, "restored_rows": 11, "delta": 1}])

    def test_live_exact_match_is_accepted(self) -> None:
        self.assertEqual(
            kpb.check_restored_counts(self._manifest(kpb.MODE_LIVE), self._counts(10, 20), allow_row_delta=None), []
        )

    def test_live_within_delta_is_accepted_and_differences_reported(self) -> None:
        result = kpb.check_restored_counts(self._manifest(kpb.MODE_LIVE), self._counts(7, 20), allow_row_delta=3)
        self.assertEqual(result, [{"table": "public.a", "manifest_rows": 10, "restored_rows": 7, "delta": -3}])

    def test_live_beyond_delta_is_refused_with_table_details(self) -> None:
        with self.assertRaises(kpb.ToolError) as ctx:
            kpb.check_restored_counts(self._manifest(kpb.MODE_LIVE), self._counts(10, 26), allow_row_delta=5)
        self.assertEqual(ctx.exception.code, "row_count_mismatch")
        self.assertEqual([item["table"] for item in ctx.exception.details], ["public.b"])

    def test_live_table_set_change_is_refused_even_with_delta(self) -> None:
        counts = [{"schema": "public", "table": "a", "rows": 10}]
        with self.assertRaises(kpb.ToolError) as ctx:
            kpb.check_restored_counts(self._manifest(kpb.MODE_LIVE), counts, allow_row_delta=100)
        self.assertEqual(ctx.exception.code, "row_count_mismatch")

    def test_quiesced_requires_exact_match_and_refuses_delta(self) -> None:
        manifest = self._manifest(kpb.MODE_QUIESCED)
        with self.assertRaises(kpb.ToolError) as ctx:
            kpb.check_restored_counts(manifest, self._counts(10, 21), allow_row_delta=None)
        self.assertEqual(ctx.exception.code, "row_count_mismatch")
        with self.assertRaises(kpb.ToolError) as ctx:
            kpb.check_restored_counts(manifest, self._counts(10, 20), allow_row_delta=1)
        self.assertEqual(ctx.exception.code, "allow_row_delta_not_applicable")
        self.assertEqual(kpb.check_restored_counts(manifest, self._counts(10, 20), allow_row_delta=None), [])

    def test_row_delta_argument_bounds(self) -> None:
        for text in ("0", "-1", "100001", "abc", "1.5"):
            with self.subTest(text=text), self.assertRaises(argparse.ArgumentTypeError):
                kpb._row_delta_arg(text)
        self.assertEqual(kpb._row_delta_arg("1"), 1)
        self.assertEqual(kpb._row_delta_arg("100000"), 100000)


def _ns(**values):
    defaults = {
        "owner_accepts_plaintext": False,
        "writers_quiesced": False,
        "live_snapshot_accepted": False,
        "owner_role_read_only_accepted": False,
        "allow_row_delta": None,
        "ssh_host": "slacklogger-wsl",
    }
    defaults.update(values)
    return argparse.Namespace(**defaults)


def patch_side_effect(message: str):
    def _raise(*args, **kwargs):
        raise AssertionError(message)

    return _raise


if __name__ == "__main__":
    unittest.main()
