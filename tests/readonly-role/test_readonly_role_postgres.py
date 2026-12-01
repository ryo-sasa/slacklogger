"""読み取り専用のロール slacklogger_readonly の試験（使い捨ての PostgreSQL 17、合成データだけ）。

pgvector 入りの PostgreSQL 17 が要る。無ければ DB の試験はスキップする（スキップは DB の動作の確認にならない）。
  python3 -B -m unittest discover -s tests/readonly-role -v
PATH の PostgreSQL に pgvector が無いときは、次の中で実行する。
  nix shell --impure --expr 'with builtins.getFlake "nixpkgs";
    legacyPackages.x86_64-linux.postgresql_17.withPackages (p: [ p.pgvector ])'
PostgreSQL の場所は SLACKLOGGER_TEST_PG_BIN でも指定できる。クラスタは /dev/shm（無ければ一時ディレクトリ）に作り、
終わったら消す。本番に似せて、データベース名は slacklogger_k22、所有者は superuser でない slacklogger_owner、
ソケットは trust、127.0.0.1 は scram-sha-256 にする。migrations/*.sql を全部当てる。
READONLY_ROLE_EXTRA_MIGRATIONS（: で区切ったファイルの並び）を指定すると、続けて当てる。
"""
from __future__ import annotations

import contextlib
import json
import os
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
ROLE_DIR = ROOT / "scripts" / "ops" / "readonly-role"
sys.path.insert(0, str(ROLE_DIR))
sys.path.insert(0, str(ROOT / "scripts" / "ops"))

import render  # noqa: E402
import slacklogger_health as H  # noqa: E402
from slacklogger_ops_common import parse_db_rows, parse_kv_lines  # noqa: E402

DB = "slacklogger_k22"
RO = "slacklogger_readonly"
OWNER = "slacklogger_owner"
APP = "slacklogger_app"
BODY = "synthetic-body-text"
WORKSPACE = "11111111-1111-4111-8111-111111111111"
CHANNEL = "22222222-2222-4222-8222-222222222222"
MESSAGE = "33333333-3333-4333-8333-333333333333"
SPEC = render.load_columns()


def find_pg_bin() -> Path | None:
    candidates = [os.environ.get("SLACKLOGGER_TEST_PG_BIN")]
    found = shutil.which("initdb")
    if found:
        candidates.append(str(Path(found).parent))
    for item in candidates:
        if not item:
            continue
        bin_dir = Path(item)
        if not (bin_dir / "initdb").exists() or not (bin_dir / "psql").exists():
            continue
        version = subprocess.run([str(bin_dir / "initdb"), "--version"], capture_output=True, text=True, check=False)
        share = bin_dir.parent / "share" / "postgresql" / "extension"
        if " 17." in version.stdout and (share / "vector.control").exists():
            return bin_dir
    return None


PG_BIN = find_pg_bin()


def free_port() -> int:
    with contextlib.closing(socket.socket()) as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


class Cluster:
    def __init__(self) -> None:
        base = "/dev/shm" if os.path.isdir("/dev/shm") else None
        self.dir = Path(tempfile.mkdtemp(prefix="sl-ro-", dir=base))
        self.data = self.dir / "data"
        self.port = free_port()
        self._run([str(PG_BIN / "initdb"), "-D", str(self.data), "-U", "postgres", "--auth=trust", "-E", "UTF8",
                   "--no-locale"])
        (self.data / "pg_hba.conf").write_text(
            "local all all trust\nhost all all 127.0.0.1/32 scram-sha-256\n", encoding="utf-8")
        options = "-c listen_addresses=127.0.0.1 -c port=%d -c unix_socket_directories=%s -c fsync=off" % (
            self.port, self.dir)
        self._run([str(PG_BIN / "pg_ctl"), "-D", str(self.data), "-o", options, "-l", str(self.dir / "log"), "-w",
                   "start"])

    @staticmethod
    def _run(args: list[str]) -> None:
        # pg_ctl で起動したサーバーが標準出力を引き継ぐので、パイプにしない。
        subprocess.run(args, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True, timeout=120)

    def stop(self) -> None:
        subprocess.run([str(PG_BIN / "pg_ctl"), "-D", str(self.data), "-m", "immediate", "stop"],
                       stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=False, timeout=60)
        shutil.rmtree(self.dir, ignore_errors=True)

    def args(self, user: str, db: str = DB) -> list[str]:
        return [str(PG_BIN / "psql"), "-X", "-q", "-t", "-A", "-F", "|", "-w", "-v", "ON_ERROR_STOP=1",
                "-v", "VERBOSITY=verbose", "-h", str(self.dir), "-p", str(self.port), "-U", user, "-d", db]

    def sql(self, user: str, *statements: str, db: str = DB) -> subprocess.CompletedProcess:
        args = self.args(user, db)
        for statement in statements:
            args += ["-c", statement]
        return subprocess.run(args, capture_output=True, text=True, timeout=60, check=False)

    def script(self, user: str, text: str, *extra: str, db: str = DB) -> subprocess.CompletedProcess:
        return subprocess.run(self.args(user, db) + list(extra) + ["-f", "-"], input=text, capture_output=True,
                              text=True, timeout=120, check=False)


SYNTHETIC_ROWS = """
INSERT INTO workspaces (id, slack_team_id, display_name) VALUES ('{ws}', 'T0SYNTHETIC', 'synthetic-workspace');
INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind)
    VALUES ('{ch}', '{ws}', 'C0SYNTHETIC', 'synthetic-channel', 'public');
INSERT INTO collection_targets (workspace_id, channel_id, enabled) VALUES ('{ws}', '{ch}', true);
INSERT INTO messages (id, workspace_id, channel_id, source_team_id, source_channel_id, source_ts, source_ts_micros,
        author_slack_user_id, body_text, content_version, source_version_micros, content_hash, created_at)
    VALUES ('{msg}', '{ws}', '{ch}', 'T0SYNTHETIC', 'C0SYNTHETIC', '1700000000.000001', 1700000000000001,
        'U0SYNTHETIC', '{body}', '1700000000.000001', 1700000000000001, '\\x00'::bytea, now());
INSERT INTO collector_channel_state (workspace_id, channel_id, source_team_id, source_channel_id, state_version,
        state_json)
    VALUES ('{ws}', '{ch}', 'T0SYNTHETIC', 'C0SYNTHETIC', 1,
        jsonb_build_object('observation', jsonb_build_object(
            'scan_through', (extract(epoch FROM now())::bigint - 3600)::text || '.000000',
            'blocked', 'store_uncertain')));
INSERT INTO public_collector_schedule (workspace_id, source_team_id, schedule_sha256, state_json)
    VALUES ('{ws}', 'T0SYNTHETIC', repeat('a', 64), jsonb_build_object(
        'version', 1, 'identity', repeat('a', 64), 'next_turn', 0, 'last_clock', 0, 'sequence', 0,
        'targets', jsonb_build_array(jsonb_build_object('channel_id', '{ch}',
            'observation', jsonb_build_object('blocked', true, 'continuation', false, 'failures', 0),
            'backfill', jsonb_build_object('blocked', false, 'complete', true)))));
""".format(ws=WORKSPACE, ch=CHANNEL, msg=MESSAGE, body=BODY)

SQLX_TABLE = """
CREATE TABLE _sqlx_migrations (version bigint PRIMARY KEY, description text NOT NULL,
    installed_on timestamptz NOT NULL DEFAULT now(), success boolean NOT NULL, checksum bytea NOT NULL,
    execution_time bigint NOT NULL);
"""


def must(result: subprocess.CompletedProcess, what: str) -> subprocess.CompletedProcess:
    if result.returncode != 0:
        raise AssertionError("%s: rc=%d %s" % (what, result.returncode, result.stderr[-2000:]))
    return result


def build_database(cluster: Cluster) -> None:
    must(cluster.sql("postgres", "CREATE ROLE %s LOGIN" % OWNER, "CREATE ROLE %s LOGIN" % APP,
                     "CREATE DATABASE %s OWNER %s" % (DB, OWNER), db="postgres"), "roles")
    # 本番の datacl には PUBLIC が無い。
    must(cluster.sql("postgres", "REVOKE ALL ON DATABASE %s FROM PUBLIC" % DB,
                     "GRANT CONNECT ON DATABASE %s TO %s" % (DB, APP), "CREATE EXTENSION vector"), "database")
    must(cluster.sql(OWNER, SQLX_TABLE), "sqlx table")
    files = sorted((ROOT / "migrations").glob("*.sql"))
    extra = [Path(p) for p in os.environ.get("READONLY_ROLE_EXTRA_MIGRATIONS", "").split(":") if p]
    for path in files + extra:
        must(cluster.script(OWNER, path.read_text(encoding="utf-8"), "--single-transaction"), path.name)
    must(cluster.script("postgres", SYNTHETIC_ROWS, "--single-transaction"), "synthetic rows")


def apply(cluster: Cluster, mode: str = "apply", commit: bool = True, user: str = "postgres"):
    extra = ["-v", "apply=1"] if commit else []
    return cluster.script(user, render.render(mode), *extra)


def tables_and_columns(cluster: Cluster) -> dict[str, list[str]]:
    out = must(cluster.sql(
        "postgres",
        "SELECT c.relname, string_agg(a.attname, ',' ORDER BY a.attnum) FROM pg_class c "
        "JOIN pg_namespace n ON n.oid = c.relnamespace "
        "JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped "
        "WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p', 'v', 'm', 'f') GROUP BY c.relname"), "catalog")
    return {line.split("|")[0]: line.split("|")[1].split(",") for line in out.stdout.splitlines()}


def unclassified(schema: dict[str, list[str]], spec: dict = SPEC) -> list[str]:
    """columns.json のどこにも書いていない表と列。新しい migration の表・列は、読めるか読めないかを必ず決める。"""
    missing: list[str] = []
    for table, columns in schema.items():
        if table in spec["hidden_tables"]:
            continue
        known: set[str] = set()
        for key in ("readable", "optional_readable", "hidden_columns"):
            known.update(spec[key].get(table, []))
        if table not in spec["readable"] and table not in spec["optional_readable"]:
            missing.append(table)
            continue
        missing += ["%s.%s" % (table, c) for c in columns if c not in known]
    return sorted(missing)


class ColumnListTests(unittest.TestCase):
    def test_no_table_or_column_is_both_readable_and_hidden(self):
        for table in SPEC["hidden_tables"]:
            self.assertNotIn(table, SPEC["readable"])
            self.assertNotIn(table, SPEC["optional_readable"])
        for table, columns in SPEC["hidden_columns"].items():
            readable = set(SPEC["readable"].get(table, [])) | set(SPEC["optional_readable"].get(table, []))
            self.assertEqual(readable & set(columns), set(), table)

    def test_bodies_names_secrets_and_user_ids_are_not_listed(self):
        banned = {"body_text", "content_hash", "payload", "token_digest", "name", "display_name",
                  "author_slack_user_id", "slack_user_id", "scope_json", "next_cursor", "source_cursor", "checksum",
                  "content_sha256", "source_name", "avatar_bytes", "principal_id", "lease_token", "subject"}
        for key in ("readable", "optional_readable"):
            for table, columns in SPEC[key].items():
                if table == "_sqlx_migrations":
                    continue  # checksum は migration の SQL のハッシュ
                self.assertEqual(banned & set(columns), set(), table)
        for table in ("sessions", "identity_links", "slack_identity_links", "principals", "slack_users",
                      "legacy_user_profiles", "browser_login_policies"):
            self.assertIn(table, SPEC["hidden_tables"])

    def test_render_commits_only_with_the_apply_variable(self):
        for mode in ("apply", "remove"):
            text = render.render(mode)
            self.assertIn("\\if :{?apply}\nCOMMIT;", text)
            self.assertIn("ROLLBACK;", text)
        check = render.render("check")
        self.assertIn("BEGIN READ ONLY;", check)
        self.assertNotIn("COMMIT;", check)
        for word in ("CREATE ROLE", "ALTER ROLE", "GRANT ", "REVOKE "):
            self.assertNotIn("\n" + word, check)


@unittest.skipIf(PG_BIN is None, "pgvector 入りの PostgreSQL 17 が無い（冒頭の実行方法を参照）")
class ReadonlyRolePostgresTests(unittest.TestCase):
    cluster: Cluster

    @classmethod
    def setUpClass(cls):
        cls.cluster = Cluster()
        try:
            build_database(cls.cluster)
            cls.dry = must(apply(cls.cluster, commit=False), "dry run")
            cls.role_after_dry = must(cls.cluster.sql(
                "postgres", "SELECT count(*) FROM pg_roles WHERE rolname = '%s'" % RO), "count").stdout.strip()
            cls.public_after_dry = cls._public_state(cls.cluster)
            cls.applied = must(apply(cls.cluster), "apply")
        except BaseException:
            cls.cluster.stop()
            raise

    @classmethod
    def tearDownClass(cls):
        cls.cluster.stop()

    @staticmethod
    def _public_state(cluster: Cluster) -> str:
        return must(cluster.sql(
            "postgres",
            "SELECT has_database_privilege('public', 'postgres', 'CONNECT'), "
            "has_database_privilege('public', 'postgres', 'TEMPORARY'), "
            "has_database_privilege('public', 'template1', 'CONNECT'), "
            "has_function_privilege('public', 'pg_catalog.lo_create(oid)', 'EXECUTE')"), "public").stdout.strip()

    def ro(self, *statements: str, db: str = DB) -> subprocess.CompletedProcess:
        return self.cluster.sql(RO, *statements, db=db)

    def assert_denied(self, statement: str, codes=("42501",), read_only_off: bool = True):
        statements = (["SET default_transaction_read_only = off"] if read_only_off else []) + [statement]
        result = self.ro(*statements)
        self.assertNotEqual(result.returncode, 0, "succeeded: %s" % statement)
        self.assertTrue(any("ERROR:  %s:" % c in result.stderr for c in codes),
                        "%s -> %s" % (statement, result.stderr[:400]))

    def assert_check(self, ok: bool, *words: str, user: str = "postgres"):
        result = apply(self.cluster, "check", commit=False, user=user)
        if ok:
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIn("readonly role check ok", result.stderr)
        else:
            self.assertNotEqual(result.returncode, 0, result.stdout)
            self.assertIn("readonly role check failed", result.stderr)
            for word in words:
                self.assertIn(word, result.stderr)

    # --- 作成と検査 ---
    def test_dry_run_changes_nothing(self):
        self.assertIn("rolled back (check only)", self.dry.stdout)
        self.assertEqual(self.role_after_dry, "0")
        self.assertEqual(self.public_after_dry, "t|t|t|t")
        self.assertIn("committed", self.applied.stdout)

    def test_check_passes_as_superuser_owner_and_readonly(self):
        for user in ("postgres", OWNER, RO):
            self.assert_check(True, user=user)

    def test_apply_is_idempotent_and_owner_cannot_run_it(self):
        must(apply(self.cluster), "second apply")
        self.assert_check(True)
        result = apply(self.cluster, user=OWNER)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("superuser", result.stderr)

    def test_role_attributes_and_session_settings(self):
        row = must(self.cluster.sql(
            "postgres",
            "SELECT rolcanlogin, rolsuper, rolinherit, rolcreaterole, rolcreatedb, rolreplication, rolbypassrls, "
            "rolconnlimit, rolpassword IS NULL FROM pg_authid WHERE rolname = '%s'" % RO), "attrs").stdout.strip()
        self.assertEqual(row, "t|f|f|f|f|f|f|3|t")
        shown = must(self.ro(
            "SHOW default_transaction_read_only", "SHOW statement_timeout",
            "SHOW idle_in_transaction_session_timeout", "SHOW lock_timeout", "SHOW temp_file_limit"), "show")
        self.assertEqual(shown.stdout.split(), ["on", "1min", "1min", "2s", "256MB"])

    def test_every_table_and_column_is_classified(self):
        self.assertEqual(unclassified(tables_and_columns(self.cluster)), [])

    def test_classification_notices_a_new_table_and_a_new_column(self):
        schema = tables_and_columns(self.cluster)
        schema["brand_new_table"] = ["id"]
        schema["messages"] = schema["messages"] + ["brand_new_column"]
        self.assertEqual(unclassified(schema), ["brand_new_table", "messages.brand_new_column"])

    def test_listed_columns_exist(self):
        schema = tables_and_columns(self.cluster)
        for table, columns in SPEC["readable"].items():
            self.assertEqual(sorted(set(columns) - set(schema.get(table, []))), [], table)

    # --- 読めるもの ---
    def test_every_listed_table_and_column_is_readable(self):
        schema = tables_and_columns(self.cluster)
        listed: dict[str, list[str]] = {t: list(c) for t, c in SPEC["readable"].items()}
        for table, columns in SPEC["optional_readable"].items():
            present = [c for c in columns if c in schema.get(table, [])]
            if present:
                listed.setdefault(table, []).extend(present)
        for table, columns in listed.items():
            result = self.ro("SELECT %s FROM public.%s LIMIT 1" % (", ".join(columns), table),
                             "SELECT count(*) FROM public.%s" % table)
            self.assertEqual(result.returncode, 0, "%s: %s" % (table, result.stderr))
        self.assertEqual(must(self.ro("SELECT source_ts FROM messages"), "ts").stdout.strip(), "1700000000.000001")

    def test_hidden_columns_and_tables_are_not_readable(self):
        schema = tables_and_columns(self.cluster)
        checked = 0
        for table, columns in SPEC["hidden_columns"].items():
            for column in columns:
                if column in schema.get(table, []):
                    self.assert_denied("SELECT %s FROM public.%s" % (column, table), read_only_off=False)
                    checked += 1
        for table in SPEC["hidden_tables"]:
            if table in schema:
                self.assert_denied("SELECT * FROM public.%s" % table, read_only_off=False)
                self.assert_denied("SELECT count(*) FROM public.%s" % table, read_only_off=False)
                checked += 1
        self.assertGreater(checked, 60)

    def test_bodies_cannot_be_reached_indirectly(self):
        for statement in (
            "SELECT * FROM messages",
            "SELECT count(*) FROM messages WHERE body_text LIKE 'synthetic%'",
            "SELECT id FROM messages ORDER BY body_text",
            "SELECT to_jsonb(m) FROM messages m",
            "SELECT m FROM messages m",
            "COPY messages TO STDOUT",
        ):
            self.assert_denied(statement, read_only_off=False)
        stats = must(self.ro("SELECT count(*) FROM pg_stats WHERE tablename = 'messages' AND attname = 'body_text'"),
                     "stats")
        self.assertEqual(stats.stdout.strip(), "0")

    def test_server_secrets_are_not_readable(self):
        for statement in ("SELECT rolpassword FROM pg_authid", "SELECT passwd FROM pg_shadow",
                          "SELECT * FROM pg_hba_file_rules", "SELECT pg_read_file('pg_hba.conf')",
                          "SELECT pg_read_binary_file('PG_VERSION')", "SELECT pg_ls_dir('.')"):
            self.assert_denied(statement, read_only_off=False)

    # --- 書けないもの ---
    def test_writes_fail_with_the_default_settings(self):
        for statement in ("DELETE FROM messages", "INSERT INTO workspaces DEFAULT VALUES",
                          "CREATE TABLE public.x (a int)", "TRUNCATE messages"):
            self.assert_denied(statement, codes=("42501", "25006"), read_only_off=False)

    def test_every_table_refuses_insert_update_delete_truncate_after_read_only_is_off(self):
        schema = tables_and_columns(self.cluster)
        self.assertGreaterEqual(len(schema), 56)
        for table, columns in schema.items():
            for statement in (
                "INSERT INTO public.%s DEFAULT VALUES" % table,
                "UPDATE public.%s SET %s = DEFAULT" % (table, columns[-1]),
                "DELETE FROM public.%s" % table,
                "TRUNCATE public.%s" % table,
            ):
                # 428C9: GENERATED ALWAYS の列への代入は、権限より先に拒否される。
                self.assert_denied(statement, codes=("42501", "428C9"))
        self.assertEqual(must(self.cluster.sql("postgres", "SELECT body_text FROM messages"), "row").stdout.strip(),
                         BODY)

    def test_create_temp_copy_large_object_and_other_writes_fail_after_read_only_is_off(self):
        target = str(self.cluster.dir / "copy-out")
        for statement in (
            "CREATE TABLE public.x (a int)", "CREATE TABLE x (a int)", "CREATE SCHEMA x",
            "CREATE TEMP TABLE x (a int)", "CREATE TEMPORARY TABLE x AS SELECT 1", "SELECT 1 INTO TEMP x",
            "CREATE VIEW public.v AS SELECT 1",
            "CREATE MATERIALIZED VIEW public.mv AS SELECT 1",
            "CREATE FUNCTION public.f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "CREATE SEQUENCE public.s", "CREATE TYPE public.t AS ENUM ('a')",
            "CREATE EXTENSION pg_trgm", "CREATE DATABASE x", "CREATE ROLE x",
            "CREATE INDEX ON messages (id)", "ALTER TABLE messages ADD COLUMN x int", "DROP TABLE messages",
            "COMMENT ON TABLE messages IS 'x'", "CREATE PUBLICATION p FOR TABLE messages",
            "COPY (SELECT 1) TO '%s'" % target, "COPY messages (id) TO '%s'" % target,
            "COPY (SELECT 1) TO PROGRAM 'touch %s'" % target, "COPY workspaces FROM '/etc/hostname'",
            "COPY workspaces (id) FROM STDIN",
            "SELECT lo_create(0)", "SELECT lo_creat(-1)", "SELECT lo_from_bytea(0, 'x'::bytea)",
            "SELECT lo_import('/etc/hostname')", "SELECT lo_export(1, '%s')" % target,
            "SELECT nextval('ingestion_ledger_attempts_attempt_order_seq')",
            "SELECT setval('ingestion_ledger_attempts_attempt_order_seq', 100)",
            "SELECT id FROM messages FOR UPDATE", "SELECT id FROM messages FOR SHARE",
            "SET ROLE %s" % OWNER, "SET ROLE postgres", "SET SESSION AUTHORIZATION postgres",
            "SET temp_file_limit = -1", "ALTER ROLE %s SET temp_file_limit = -1" % RO,
            "ALTER ROLE %s SUPERUSER" % RO, "ALTER ROLE %s CREATEDB" % RO,
            "ALTER ROLE %s CONNECTION LIMIT 100" % RO, "ALTER ROLE %s PASSWORD 'x'" % APP,
            "ALTER SYSTEM SET work_mem = '1GB'", "CHECKPOINT",
        ):
            self.assert_denied(statement)
        self.assert_denied("DO $$ BEGIN DELETE FROM messages; END $$")
        lock = self.ro("SET default_transaction_read_only = off", "BEGIN; LOCK TABLE messages IN EXCLUSIVE MODE")
        self.assertIn("ERROR:  42501:", lock.stderr)
        self.assertFalse(os.path.exists(target))
        counts = must(self.cluster.sql("postgres", "SELECT count(*) FROM pg_largeobject_metadata"), "lo")
        self.assertEqual(counts.stdout.strip(), "0")

    def test_grant_without_grant_option_gives_nothing(self):
        self.ro("SET default_transaction_read_only = off", "GRANT SELECT (state) ON messages TO PUBLIC")
        self.ro("SET default_transaction_read_only = off", "GRANT CONNECT ON DATABASE %s TO PUBLIC" % DB)
        row = must(self.cluster.sql(
            "postgres", "SELECT has_column_privilege('public', 'public.messages', 'state', 'SELECT'), "
                        "has_database_privilege('public', '%s', 'CONNECT')" % DB), "public").stdout.strip()
        self.assertEqual(row, "f|f")

    def test_other_databases_refuse_the_role(self):
        for db in ("postgres", "template1"):
            result = self.ro("SELECT 1", db=db)
            self.assertNotEqual(result.returncode, 0, db)
            self.assertIn("permission denied for database", result.stderr)

    def test_other_roles_keep_what_they_had(self):
        must(self.cluster.sql(APP, "SELECT body_text FROM messages",
                              "UPDATE messages SET updated_at = now()"), "app")
        must(self.cluster.sql(OWNER, "SELECT count(*) FROM sessions"), "owner")

    def test_tcp_login_is_refused_because_there_is_no_password(self):
        result = subprocess.run(
            [str(PG_BIN / "psql"), "-X", "-w", "-h", "127.0.0.1", "-p", str(self.cluster.port), "-U", RO, "-d", DB,
             "-c", "SELECT 1"], env=dict(os.environ, PGPASSWORD="guess"), capture_output=True, text=True,
            timeout=60, check=False)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("password authentication failed", result.stderr)

    def test_connection_limit_is_three(self):
        held = [subprocess.Popen(self.cluster.args(RO) + ["-c", "SELECT pg_sleep(20)"], stdout=subprocess.DEVNULL,
                                 stderr=subprocess.DEVNULL) for _ in range(3)]
        try:
            for _ in range(100):
                count = must(self.cluster.sql(
                    "postgres", "SELECT count(*) FROM pg_stat_activity WHERE usename = '%s'" % RO), "n").stdout.strip()
                if count == "3":
                    break
                time.sleep(0.1)
            self.assertEqual(count, "3")
            result = self.ro("SELECT 1")
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("too many connections for role", result.stderr)
        finally:
            must(self.cluster.sql(
                "postgres", "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '%s'" % RO), "kill")
            for proc in held:
                proc.wait(timeout=30)
            for _ in range(100):
                if must(self.cluster.sql("postgres", "SELECT count(*) FROM pg_stat_activity WHERE usename = '%s'" % RO),
                        "n").stdout.strip() == "0":
                    break
                time.sleep(0.1)

    # --- 後から増える表と、想定との違い ---
    def test_new_tables_and_columns_are_not_readable(self):
        must(self.cluster.sql(OWNER, "CREATE TABLE later_table (secret text)",
                              "ALTER TABLE channels ADD COLUMN later_column text"), "ddl")
        try:
            self.assert_denied("SELECT * FROM later_table", read_only_off=False)
            self.assert_denied("SELECT later_column FROM channels", read_only_off=False)
            self.assert_denied("INSERT INTO later_table VALUES ('x')")
            self.assert_check(True)
        finally:
            must(self.cluster.sql(OWNER, "DROP TABLE later_table",
                                  "ALTER TABLE channels DROP COLUMN later_column"), "undo")

    def drift(self, change: str, undo: str, *words: str, user: str = "postgres"):
        must(self.cluster.sql(user, change), change)
        try:
            self.assert_check(False, *words)
        finally:
            must(self.cluster.sql(user, undo), undo)
        self.assert_check(True)

    def test_check_finds_drift(self):
        self.drift("GRANT INSERT ON messages TO %s" % RO, "REVOKE INSERT ON messages FROM %s" % RO,
                   "write privilege on: public.messages")
        self.drift("GRANT UPDATE (state) ON messages TO PUBLIC", "REVOKE UPDATE (state) ON messages FROM PUBLIC",
                   "write privilege on: public.messages")
        self.drift("GRANT SELECT (body_text) ON messages TO %s" % RO,
                   "REVOKE SELECT (body_text) ON messages FROM %s" % RO, "extra public.messages.body_text")
        self.drift("GRANT SELECT ON sessions TO PUBLIC", "REVOKE SELECT ON sessions FROM PUBLIC",
                   "extra public.sessions.token_digest")
        self.drift("REVOKE SELECT (fresh_until) ON memberships FROM %s" % RO,
                   "GRANT SELECT (fresh_until) ON memberships TO %s" % RO,
                   "not readable public.memberships.fresh_until")
        self.drift("GRANT USAGE ON SEQUENCE ingestion_ledger_attempts_attempt_order_seq TO %s" % RO,
                   "REVOKE USAGE ON SEQUENCE ingestion_ledger_attempts_attempt_order_seq FROM %s" % RO,
                   "sequence privilege")
        self.drift("CREATE FUNCTION public.later_definer() RETURNS int LANGUAGE sql SECURITY DEFINER AS 'SELECT 1'",
                   "DROP FUNCTION public.later_definer()", "later_definer", user=OWNER)
        self.drift("GRANT TEMPORARY ON DATABASE %s TO PUBLIC" % DB,
                   "REVOKE TEMPORARY ON DATABASE %s FROM PUBLIC" % DB, "%s:TEMPORARY" % DB)
        self.drift("GRANT CREATE ON SCHEMA public TO %s" % RO, "REVOKE CREATE ON SCHEMA public FROM %s" % RO,
                   "can create in schema: public")
        self.drift("GRANT EXECUTE ON FUNCTION pg_catalog.lo_create(oid) TO PUBLIC",
                   "REVOKE EXECUTE ON FUNCTION pg_catalog.lo_create(oid) FROM PUBLIC", "lo_create")
        self.drift("GRANT %s TO %s" % (APP, RO), "REVOKE %s FROM %s" % (APP, RO), "member of 1 role")
        self.drift("ALTER ROLE %s RESET statement_timeout" % RO,
                   "ALTER ROLE %s SET statement_timeout = '60s'" % RO, "role settings differ")

    def test_check_finds_a_new_database_open_to_public(self):
        must(self.cluster.sql("postgres", "CREATE DATABASE later_db", db="postgres"), "create")
        try:
            self.assert_check(False, "later_db:CONNECT", "later_db:TEMPORARY")
        finally:
            must(self.cluster.sql("postgres", "DROP DATABASE later_db", db="postgres"), "drop")

    def test_the_role_can_change_its_own_settings_and_check_finds_it(self):
        # PostgreSQL は、ロール自身の設定とパスワードの変更を止められない。検査で見つけ、apply で戻す。
        must(self.ro("SET default_transaction_read_only = off",
                     "ALTER ROLE %s SET statement_timeout = 0" % RO,
                     "ALTER ROLE %s PASSWORD 'synthetic-password'" % RO), "self alter")
        try:
            self.assert_check(False, "role settings differ", "a password is set")
        finally:
            must(apply(self.cluster), "apply restores")
        self.assert_check(True)

    def test_reset_all_by_the_role_keeps_only_the_temp_file_limit(self):
        must(self.ro("SET default_transaction_read_only = off", "ALTER ROLE %s RESET ALL" % RO), "reset all")
        try:
            left = must(self.cluster.sql(
                "postgres", "SELECT array_to_string(s.setconfig, ',') FROM pg_db_role_setting s "
                            "JOIN pg_roles r ON r.oid = s.setrole WHERE r.rolname = '%s'" % RO), "settings")
            self.assertEqual(left.stdout.strip(), "temp_file_limit=256MB")
            self.assert_check(False, "role settings differ")
        finally:
            must(apply(self.cluster), "apply restores")
        self.assert_check(True)

    def test_temp_file_limit_stops_a_query_that_fills_the_disk(self):
        result = self.ro(
            "SET statement_timeout = 0", "SET work_mem = '64kB'",
            "SELECT count(pad), max(pad) FROM (SELECT repeat('x', 300) || g::text AS pad "
            "FROM generate_series(1, 2000000) g ORDER BY md5(g::text)) s")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("ERROR:  53400:", result.stderr)

    def test_apply_fails_if_public_still_has_temp_on_the_application_database(self):
        must(self.cluster.sql("postgres", "GRANT TEMPORARY ON DATABASE %s TO PUBLIC" % DB), "grant")
        try:
            result = apply(self.cluster)
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("%s:TEMPORARY" % DB, result.stderr)
        finally:
            must(self.cluster.sql("postgres", "REVOKE TEMPORARY ON DATABASE %s FROM PUBLIC" % DB), "revoke")
        self.assert_check(True)

    # --- 診断と監査の SQL ---
    def run_diagnostic_db_section(self) -> str:
        sql = H.WSL_SNAPSHOT_SH
        section = sql[sql.index("# ---- DB ここから ----"):sql.index("# ---- DB ここまで ----")]
        with tempfile.TemporaryDirectory() as home:
            conf = Path(home) / ".config" / "slacklogger" / "readonly"
            conf.mkdir(parents=True)
            (conf / "pg_service.conf").write_text(
                "[slacklogger_readonly]\nhost=%s\nport=%d\ndbname=%s\nuser=%s\n" % (
                    self.cluster.dir, self.cluster.port, DB, RO), encoding="utf-8")
            env = {"HOME": home, "PATH": "%s:%s" % (PG_BIN, os.environ["PATH"]),
                   # 環境変数よりサービスの設定が優先する。
                   "PGUSER": "postgres", "PGDATABASE": "postgres"}
            result = subprocess.run(["bash", "-c", section], env=env, capture_output=True, text=True, timeout=120,
                                    check=False)
        self.assertEqual(result.returncode, 0, result.stderr)
        return result.stdout

    def test_every_diagnostic_query_runs_as_the_readonly_role(self):
        out = self.run_diagnostic_db_section()
        kv, rows = parse_kv_lines(out), parse_db_rows(out)
        self.assertEqual(rows["ro"], [["t", "f", "0", "on"]], out)
        for tag in ("ro", "adm", "lanes", "msync", "mact", "dir", "lag", "sched", "obsblk"):
            self.assertEqual(kv.get("db.%s.rc" % tag), "0", "%s\n%s" % (tag, out))
        self.assertEqual(rows["lanes"][0], ["1", "0", "0", "1", "1"])
        self.assertEqual(rows["obsblk"][0][:2], ["store_uncertain", "1"])
        self.assertEqual(H.readonly_level(kv["db.ro.rc"], rows["ro"][0])[0], "OK")

    def test_diagnostic_preflight_counts_write_privileges(self):
        must(self.cluster.sql("postgres", "GRANT DELETE ON messages TO %s" % RO), "grant")
        try:
            rows = parse_db_rows(self.run_diagnostic_db_section())
            self.assertEqual(rows["ro"], [["t", "f", "1", "on"]])
        finally:
            must(self.cluster.sql("postgres", "REVOKE DELETE ON messages FROM %s" % RO), "revoke")

    def test_collection_audit_runs_as_readonly_and_skips_only_the_body_count(self):
        text = (ROOT / "scripts" / "ops" / "collection_audit.sql").read_text(encoding="utf-8")
        as_ro = must(self.cluster.script(RO, text), "audit as readonly")
        self.assertIn("0|-|0", as_ro.stdout)
        as_owner = must(self.cluster.script(OWNER, text), "audit as owner")
        self.assertIn("0|0|0", as_owner.stdout)

    # --- 戻し ---
    def test_zz_remove_restores_public_and_can_be_applied_again(self):
        dry = must(apply(self.cluster, "remove", commit=False), "remove dry")
        self.assertIn("rolled back (check only)", dry.stdout)
        self.assert_check(True)
        # 本人が残した既定の権限の設定があっても消せる。
        must(self.ro("SET default_transaction_read_only = off",
                     "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO PUBLIC"), "default acl")
        self.assert_check(False, "default privilege entries")
        must(apply(self.cluster, "remove"), "remove")
        count = must(self.cluster.sql("postgres", "SELECT count(*) FROM pg_roles WHERE rolname = '%s'" % RO), "n")
        self.assertEqual(count.stdout.strip(), "0")
        self.assertEqual(self._public_state(self.cluster), "t|t|t|t")
        must(self.cluster.sql(APP, "SELECT 1", db="postgres"), "app can connect to postgres again")
        must(apply(self.cluster, "remove"), "remove twice")
        must(apply(self.cluster), "apply again")
        self.assert_check(True)


if __name__ == "__main__":
    unittest.main()
