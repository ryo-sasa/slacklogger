"""The owner SQL that reverts migration 0024, on a real PostgreSQL.

It runs only when SLACKLOGGER_REVERT_TEST_URL names an empty, disposable
database `slacklogger_test` on 127.0.0.1, owned by the connecting role, with
the `vector` extension and the role `slacklogger_app`. The role needs
CREATEROLE. `psql` and `pg_dump` must be in PATH. A skipped run checks nothing.
"""

import hashlib
import importlib.util
import os
from pathlib import Path
import re
import subprocess
import tempfile
import unittest
from urllib.parse import urlsplit

ROOT = Path(__file__).resolve().parents[2]
URL = os.environ.get("SLACKLOGGER_REVERT_TEST_URL")
OWNER_SQL = ROOT / "scripts" / "ops" / "owner-grants"
REVERT = OWNER_SQL / "attachments_0024_revert.sql"
SPEC = importlib.util.spec_from_file_location(
    "generate_migration_apply", ROOT / "scripts" / "generate_migration_apply.py")
GENERATE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(GENERATE)
# Up to 0024: the revert runs before any later migration.
MIGRATIONS = sorted(path for path in (ROOT / "migrations").glob("[0-9][0-9][0-9][0-9]_*.sql")
                    if int(path.name[:4]) <= 24)
IMPORTER, WEB = "slacklogger_attachment_importer", "slacklogger_trial_web"


@unittest.skipUnless(URL, "SLACKLOGGER_REVERT_TEST_URL is not set")
class Revert0024(unittest.TestCase):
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

    def test_apply_refuse_revert_and_apply_again(self):
        parts = urlsplit(URL)
        self.assertEqual((parts.hostname, parts.path), ("127.0.0.1", "/slacklogger_test"))
        self.assertEqual(self.sql("SELECT count(*) FROM pg_class "
                                  "WHERE relnamespace = 'public'::regnamespace AND relkind = 'r'"),
                         "0", "the database must be empty")
        self.assertEqual(MIGRATIONS[-1].name, "0024_attachment_storage.sql")
        # 23 is the collector's message_detached_files.
        self.assertEqual([int(migration.name[:4]) for migration in MIGRATIONS[:-1]],
                         list(range(1, 24)))
        # The state before 0024, recorded the way sqlx records it.
        self.sql("CREATE TABLE _sqlx_migrations (version bigint PRIMARY KEY, "
                 "description text NOT NULL, installed_on timestamptz NOT NULL DEFAULT now(), "
                 "success boolean NOT NULL, checksum bytea NOT NULL, "
                 "execution_time bigint NOT NULL)")
        record = ("INSERT INTO _sqlx_migrations (version, description, success, checksum, "
                  "execution_time) VALUES (%d, 'synthetic', true, '\\x%s', 0)")
        for migration in MIGRATIONS[:-1]:
            self.psql("-1", "-f", str(migration))
            self.sql(record % (int(migration.name[:4]),
                               hashlib.sha384(migration.read_bytes()).hexdigest()))
        for role in (IMPORTER, WEB):
            self.sql("DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = '%s') "
                     "THEN CREATE ROLE %s LOGIN; END IF; END $$" % (role, role))
        # What the production Web can already read.
        self.sql("GRANT SELECT (id, workspace_id, name, mime_type, size_bytes, state) "
                 "ON files TO %s" % WEB)
        before = self.schema()

        with tempfile.TemporaryDirectory() as directory:
            apply = Path(directory) / "apply24.sql"
            apply.write_text(GENERATE.render(MIGRATIONS[-1], "heap"))
            self.psql("-v", "apply=1", "-f", str(apply))
            self.psql("-v", "apply=1", "-f", str(OWNER_SQL / "attachments_grants.sql"))
            applied = self.schema()
            self.assertNotEqual(applied, before)

            checked = self.psql("-f", str(REVERT))
            self.assertIn("rolled back (check only)", checked.stdout)
            self.assertEqual(self.schema(), applied)

            def refused(reason):
                result = self.psql("-v", "apply=1", "-f", str(REVERT), ok=False)
                self.assertNotEqual(result.returncode, 0)
                self.assertIn(reason, result.stderr)
                self.assertEqual(self.schema(), applied)
                self.assertEqual(self.sql("SELECT max(version) FROM _sqlx_migrations"), "24")

            workspace = "11111111-1111-4111-8111-111111111111"
            self.sql("INSERT INTO workspaces (id, slack_team_id, display_name) "
                     "VALUES ('%s', 'T_SYNTHETIC', 'synthetic')" % workspace)
            self.sql("INSERT INTO files (id, workspace_id, slack_file_id, name, size_bytes, "
                     "state, unavailable_reason) VALUES (gen_random_uuid(), '%s', 'FSYNTH', "
                     "'synthetic', 1, 'failed', 'too_large')" % workspace)
            refused("files have unavailable reasons")
            self.sql("UPDATE files SET unavailable_reason = NULL")

            self.sql("INSERT INTO file_access_log (workspace_id, principal_id, outcome) "
                     "VALUES ('%s', gen_random_uuid(), 'denied')" % workspace)
            refused("the delivery log has rows")
            # Only for this test: the table refuses to lose a young row.
            self.sql("ALTER TABLE file_access_log DISABLE TRIGGER USER; "
                     "DELETE FROM file_access_log; "
                     "ALTER TABLE file_access_log ENABLE TRIGGER USER")

            self.sql("INSERT INTO file_objects (workspace_id, object_ref, slack_file_id, origin, "
                     "hold_reason, content_bytes, content_sha256, content_kind, object_bytes, "
                     "object_sha256, crypto_format, key_version) VALUES ('%s', "
                     "gen_random_uuid()::text, 'FSYNTH', 'fetched', 'not_ready', 1, "
                     "decode(repeat('11', 32), 'hex'), 'other', 201, "
                     "decode(repeat('22', 32), 'hex'), 'age-v1', 'synthetic')" % workspace)
            refused("the ledger has rows")
            self.sql("ALTER TABLE file_objects DISABLE TRIGGER USER; DELETE FROM file_objects; "
                     "ALTER TABLE file_objects ENABLE TRIGGER USER")
            self.assertEqual(self.schema(), applied)

            reverted = self.psql("-v", "apply=1", "-f", str(REVERT))
            self.assertIn("migration 24 reverted", reverted.stdout)
            self.assertEqual(self.sql("SELECT max(version) FROM _sqlx_migrations"), "23")
            after = self.schema()
            # Only the Web's read of delivery columns stays.
            self.assertEqual(sorted(set(before) - set(after)), [])
            added = sorted(set(after) - set(before))
            columns = sorted(re.fullmatch(
                r"GRANT SELECT\((\w+)\) ON TABLE public\.files TO %s;" % WEB, line).group(1)
                for line in added)
            self.assertEqual(columns, ["checksum", "crypto_format", "key_version", "object_ref",
                                       "slack_file_id"])
            self.assertEqual(len(after), len(before) + len(added))

            # It can be applied again. The kept grants change the order in the dump.
            self.psql("-v", "apply=1", "-f", str(apply))
            self.psql("-v", "apply=1", "-f", str(OWNER_SQL / "attachments_grants.sql"))
            self.assertEqual(sorted(self.schema()), sorted(applied))


if __name__ == "__main__":
    unittest.main()
