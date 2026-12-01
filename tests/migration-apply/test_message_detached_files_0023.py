"""The owner SQL that applies and reverts migration 0023 (message_detached_files).

The generator check is offline.  The apply and revert check runs only when
SLACKLOGGER_REVERT_TEST_URL names an empty, disposable database
`slacklogger_test` on 127.0.0.1, owned by the connecting role, with the
`vector` extension and the role `slacklogger_app`. The role needs CREATEROLE.
`psql` and `pg_dump` must be in PATH. A skipped run checks nothing.
"""

import hashlib
import importlib.util
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parents[2]
URL = os.environ.get("SLACKLOGGER_REVERT_TEST_URL")
REVERT = ROOT / "scripts" / "ops" / "owner-grants" / "message_detached_files_0023_revert.sql"
SPEC = importlib.util.spec_from_file_location(
    "generate_migration_apply", ROOT / "scripts" / "generate_migration_apply.py")
GENERATE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(GENERATE)
MIGRATIONS = sorted((ROOT / "migrations").glob("[0-9][0-9][0-9][0-9]_*.sql"))
MIGRATION = ROOT / "migrations" / "0023_message_detached_files.sql"
# The production Web role. It reads message_files and must not read the new table.
WEB = "slacklogger_trial_web"


class Generate0023(unittest.TestCase):
    def test_records_the_sqlx_checksum_after_0022(self):
        text = GENERATE.render(MIGRATION)
        checksum = hashlib.sha384(MIGRATION.read_bytes()).hexdigest()
        self.assertIn(f"VALUES (23, 'message detached files', true, '\\x{checksum}'::bytea, 0);", text)
        self.assertIn("IS DISTINCT FROM 22", text)
        self.assertIn("a.amname IS DISTINCT FROM 'tde_heap'", text)
        self.assertIn(MIGRATION.read_text().rstrip(), text)


@unittest.skipUnless(URL, "SLACKLOGGER_REVERT_TEST_URL is not set")
class ApplyAndRevert0023(unittest.TestCase):
    def psql(self, *arguments, ok=True):
        result = subprocess.run(
            ["psql", URL, "-X", "-q", "-At", "-v", "ON_ERROR_STOP=1", *arguments],
            capture_output=True, text=True, timeout=120)
        if ok:
            self.assertEqual(result.returncode, 0, result.stderr)
        return result

    def sql(self, statement):
        return self.psql("-c", statement).stdout.strip()

    def schema(self):
        dump = subprocess.run(["pg_dump", "--schema-only", URL], capture_output=True,
                              text=True, timeout=120, check=True).stdout
        return [line for line in dump.splitlines()
                if line and not line.startswith(("--", "\\restrict", "\\unrestrict"))]

    def privileges(self, role):
        return self.sql(
            "SELECT string_agg(p, ',' ORDER BY p) FROM unnest(ARRAY['SELECT','INSERT','UPDATE',"
            "'DELETE','TRUNCATE','REFERENCES']) p WHERE has_table_privilege('%s', "
            "'public.message_detached_files', p)" % role)

    def test_apply_refuse_revert_and_apply_again(self):
        parts = urlsplit(URL)
        self.assertEqual((parts.hostname, parts.path), ("127.0.0.1", "/slacklogger_test"))
        self.assertEqual(self.sql("SELECT count(*) FROM pg_class "
                                  "WHERE relnamespace = 'public'::regnamespace AND relkind = 'r'"),
                         "0", "the database must be empty")
        self.assertEqual(MIGRATIONS[22], MIGRATION)
        # The state before 0023, recorded the way sqlx records it.
        self.sql("CREATE TABLE _sqlx_migrations (version bigint PRIMARY KEY, "
                 "description text NOT NULL, installed_on timestamptz NOT NULL DEFAULT now(), "
                 "success boolean NOT NULL, checksum bytea NOT NULL, "
                 "execution_time bigint NOT NULL)")
        for migration in MIGRATIONS[:22]:
            self.psql("-1", "-f", str(migration))
            self.sql("INSERT INTO _sqlx_migrations (version, description, success, checksum, "
                     "execution_time) VALUES (%d, 'synthetic', true, '\\x%s', 0)"
                     % (int(migration.name[:4]), hashlib.sha384(migration.read_bytes()).hexdigest()))
        self.sql("DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '%s') "
                 "THEN CREATE ROLE %s LOGIN; END IF; END $$" % (WEB, WEB))
        self.sql("GRANT SELECT ON message_files TO %s" % WEB)
        before = self.schema()

        with tempfile.TemporaryDirectory() as directory:
            apply = Path(directory) / "apply23.sql"
            apply.write_text(GENERATE.render(MIGRATION, "heap"))
            checked = self.psql("-f", str(apply))
            self.assertIn("migration 23 rolled back (check only)", checked.stdout)
            self.assertEqual(self.schema(), before)
            self.assertIn("migration 23 committed",
                          self.psql("-v", "apply=1", "-f", str(apply)).stdout)
            self.assertEqual(
                self.sql("SELECT count(*) FROM _sqlx_migrations WHERE version = 23 "
                         "AND success AND description = 'message detached files'"), "1")
            self.assertGreaterEqual(int(self.sql("SELECT max(version) FROM _sqlx_migrations")), 23)
            applied = self.schema()
            self.assertEqual(self.privileges("slacklogger_app"), "DELETE,INSERT,SELECT,UPDATE")
            self.assertEqual(self.privileges(WEB), "")
            self.assertEqual(
                self.sql("SELECT count(*) FROM pg_class c, aclexplode(c.relacl) a "
                         "WHERE c.oid = 'public.message_detached_files'::regclass AND a.grantee = 0"),
                "0")
            self.assertEqual(
                self.sql("SELECT tableowner = current_user FROM pg_tables "
                         "WHERE tablename = 'message_detached_files'"), "t")
            twice = self.psql("-v", "apply=1", "-f", str(apply), ok=False)
            self.assertIn("the latest applied migration is not 22", twice.stderr)

            checked = self.psql("-f", str(REVERT))
            self.assertIn("rolled back (check only)", checked.stdout)
            self.assertEqual(self.schema(), applied)

            workspace = "11111111-1111-4111-8111-111111111111"
            channel = "22222222-2222-4222-8222-222222222222"
            self.sql("INSERT INTO workspaces (id, slack_team_id, display_name) "
                     "VALUES ('%s', 'T_SYNTHETIC', 'synthetic')" % workspace)
            self.sql("INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind) "
                     "VALUES ('%s', '%s', 'C_SYNTHETIC', 'synthetic', 'public')" % (channel, workspace))
            self.sql(
                "WITH m AS (INSERT INTO messages (id, workspace_id, channel_id, source_team_id, "
                "source_channel_id, source_ts, source_ts_micros, author_slack_user_id, body_text, "
                "content_version, source_version_micros, content_hash, created_at) VALUES "
                "(gen_random_uuid(), '%s', '%s', 'T_SYNTHETIC', 'C_SYNTHETIC', '1700000000.000001', "
                "1700000000000001, 'U_SYNTHETIC', 'synthetic', '1700000000.000001', 1700000000000001, "
                "'\\x00'::bytea, now()) RETURNING id), f AS (INSERT INTO files (id, workspace_id, "
                "slack_file_id, name, state) VALUES (gen_random_uuid(), '%s', 'FSYNTH', 'synthetic', "
                "'pending') RETURNING id) INSERT INTO message_detached_files (message_id, file_id, "
                "detached_version_micros) SELECT m.id, f.id, 1700000100000000 FROM m, f"
                % (workspace, channel, workspace))
            refused = self.psql("-v", "apply=1", "-f", str(REVERT), ok=False)
            self.assertNotEqual(refused.returncode, 0)
            self.assertIn("detached links exist", refused.stderr)
            self.assertEqual(self.schema(), applied)
            self.assertEqual(self.sql("SELECT count(*) FROM message_detached_files"), "1")
            self.sql("DELETE FROM message_detached_files")

            reverted = self.psql("-v", "apply=1", "-f", str(REVERT))
            self.assertIn("migration 23 reverted", reverted.stdout)
            self.assertEqual(self.sql("SELECT max(version) FROM _sqlx_migrations"), "22")
            self.assertEqual(self.schema(), before)
            self.psql("-v", "apply=1", "-f", str(apply))
            self.assertEqual(self.schema(), applied)


if __name__ == "__main__":
    unittest.main()
