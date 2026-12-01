"""PostgreSQL test for the backup step of scripts/auto_register_new_channels.py (synthetic data only).

The collector's database role has only column grants on public_collector_schedule and no grant on
private_channel_policies (migration 0019, scripts/ops/owner-grants/private_channel_policy_grants.sql), so
`SELECT *` through the collector's connection is refused. This test reproduces that on a real PostgreSQL with
a role that has exactly those grants, and checks that RealEnv.db_backup (psql run through an owner wrapper)
writes all six tables with all columns. The reader role is built from the grants documented in the migration;
it is not a copy of the production role.

Runs only on a disposable test cluster. Skipped unless these variables are set (same as test_e2e_postgres.py).
Values are never printed; the output carries counts and booleans only.

  SLACKLOGGER_PLAN_MIGRATION_PSQL        absolute path to psql 17
  SLACKLOGGER_PLAN_MIGRATION_ADMIN_DSN   superuser DSN (database postgres) for CREATE/DROP DATABASE and ROLE
  SLACKLOGGER_PLAN_MIGRATION_OWNER_DSN   DSN of the owner role (slacklogger_owner; a non-superuser is enough)
  SLACKLOGGER_PLAN_MIGRATION_TEST_ROOT   absolute scratch directory, owner 0700, outside the repository

The cluster needs the roles slacklogger_owner and slacklogger_app (the migrations refer to the latter), the
`vector` extension available, and trust (password-less) local access for the temporary reader role.

Run: python3 -B -m unittest discover -s tests/plan-migration -p 'test_auto_register_backup_postgres.py' -v
"""
import csv
import glob
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest
import urllib.parse
import uuid

ROOT = Path(__file__).resolve().parents[2]
PSQL = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_PSQL', '')
ADMIN_DSN = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_ADMIN_DSN', '')
OWNER_DSN = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_OWNER_DSN', '')
TEST_ROOT = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_TEST_ROOT', '')
SKIP_REASON = 'set SLACKLOGGER_PLAN_MIGRATION_PSQL, _ADMIN_DSN, _OWNER_DSN, _TEST_ROOT to run'

WORKSPACE = '11111111-1111-4111-8111-111111111111'
CHANNEL = '22222222-2222-4222-8222-222222222222'
TEAM = 'TSYNTHETIC01'
IDENTITY = 'a' * 64


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


AR = _load('auto_register_new_channels', ROOT / 'scripts' / 'auto_register_new_channels.py')


def with_database(dsn, database):
    parts = urllib.parse.urlsplit(dsn)
    return urllib.parse.urlunsplit(parts._replace(path='/' + database))


def with_user(dsn, user):
    """The same server and database, another user, no password (the reader role is trusted locally)."""
    parts = urllib.parse.urlsplit(dsn)
    host = parts.netloc.rpartition('@')[2]
    return urllib.parse.urlunsplit(parts._replace(netloc=(user + '@' + host)))


def psql(dsn, file=None, command=None, cwd=None, check=True):
    args = [PSQL, '-X', '-q', '-A', '-t', '-v', 'ON_ERROR_STOP=1', '-d', dsn]
    if file is not None:
        args += ['-f', str(file)]
    if command is not None:
        args += ['-c', command]
    result = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE, cwd=cwd, check=False)
    if check and result.returncode != 0:
        raise AssertionError('psql failed (exit %d)' % result.returncode)
    return result.returncode, result.stdout.decode('utf-8', 'replace')


@unittest.skipUnless(PSQL and ADMIN_DSN and OWNER_DSN and TEST_ROOT, SKIP_REASON)
class BackupOnRealPostgres(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.root = Path(tempfile.mkdtemp(prefix='auto-register-backup-', dir=TEST_ROOT))
        os.chmod(cls.root, 0o700)
        cls.database = 'ar_backup_' + uuid.uuid4().hex[:12]
        cls.reader_role = 'ar_backup_reader_' + uuid.uuid4().hex[:8]
        cls.dsn = with_database(OWNER_DSN, cls.database)
        cls.reader_dsn = with_user(cls.dsn, cls.reader_role)
        try:
            psql(ADMIN_DSN, command='CREATE DATABASE %s OWNER slacklogger_owner' % cls.database)
            psql(ADMIN_DSN, command='CREATE ROLE %s LOGIN' % cls.reader_role)
            psql(with_database(ADMIN_DSN, cls.database), command='CREATE EXTENSION IF NOT EXISTS vector')
            for path in sorted(glob.glob(str(ROOT / 'migrations' / '*.sql'))):
                if int(Path(path).name[:4]) <= 22:
                    psql(cls.dsn, file=path)
            cls.seed()
            cls.grant_like_the_collector()
        except BaseException:
            cls.tearDownClass()
            raise
        # The fake collector environment file and the owner wrapper (the real psql, owner connection).
        tools = cls.root / 'tools'
        tools.mkdir(mode=0o700)
        cls.env_file = tools / 'collector.env'
        cls.env_file.write_text('DATABASE_URL=%s\n' % cls.reader_dsn, encoding='utf-8')
        os.chmod(cls.env_file, 0o600)
        cls.owner_wrapper = cls.wrapper(tools / 'owner-psql.sh', cls.dsn)
        cls.reader_as_owner_wrapper = cls.wrapper(tools / 'reader-as-owner-psql.sh', cls.reader_dsn)

    @classmethod
    def tearDownClass(cls):
        try:
            psql(ADMIN_DSN, command='DROP DATABASE IF EXISTS %s WITH (FORCE)' % cls.database, check=False)
            psql(ADMIN_DSN, command='DROP ROLE IF EXISTS %s' % cls.reader_role, check=False)
        finally:
            shutil.rmtree(cls.root, ignore_errors=True)

    @classmethod
    def wrapper(cls, path, dsn):
        """Same calling convention as the production wrapper: psql arguments follow, psql runs in the cwd."""
        path.write_text('#!/bin/sh\nexec "%s" -X -d "%s" "$@"\n' % (PSQL, dsn), encoding='utf-8')
        os.chmod(path, 0o700)
        return path

    @classmethod
    def seed(cls):
        state = json.dumps({'version': 1, 'identity': IDENTITY, 'next_turn': 0, 'last_clock': 0, 'sequence': 0,
                            'targets': [{'slot': 0}]}, separators=(',', ':'))
        psql(cls.dsn, command=(
            "INSERT INTO workspaces (id, slack_team_id, display_name) VALUES ('%s', '%s', '')" % (WORKSPACE, TEAM)))
        psql(cls.dsn, command=(
            "INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind) "
            "VALUES ('%s', '%s', 'C900000001', 'synthetic-channel', 'public')" % (CHANNEL, WORKSPACE)))
        psql(cls.dsn, command=(
            "INSERT INTO collection_targets (workspace_id, channel_id, enabled) VALUES ('%s', '%s', true)"
            % (WORKSPACE, CHANNEL)))
        psql(cls.dsn, command=(
            "INSERT INTO private_channel_policies (workspace_id, enabled) VALUES ('%s', false)" % WORKSPACE))
        psql(cls.dsn, command=(
            "INSERT INTO public_collector_schedule (workspace_id, source_team_id, schedule_sha256, state_json) "
            "VALUES ('%s', '%s', '%s', '%s'::jsonb)" % (WORKSPACE, TEAM, IDENTITY, state)))

    @classmethod
    def grant_like_the_collector(cls):
        """Table SELECT on four tables, a 4-column SELECT on public_collector_schedule, nothing on the policy table."""
        role = cls.reader_role
        psql(cls.dsn, command=(
            'GRANT USAGE ON SCHEMA public TO %s; '
            'GRANT SELECT ON public_collection_target_admissions, collection_targets, channels, '
            'workspace_directory_targets TO %s; '
            'GRANT SELECT (workspace_id, source_team_id, schedule_sha256, state_json) '
            'ON public_collector_schedule TO %s' % (role, role, role)))

    # ---- helpers ------------------------------------------------------------------------------

    def real_env(self, owner_path=None):
        saved = AR.ADMISSION.READER_PSQL_BIN
        AR.ADMISSION.READER_PSQL_BIN = PSQL
        self.addCleanup(setattr, AR.ADMISSION, 'READER_PSQL_BIN', saved)
        return AR.RealEnv(self.root / 'base', str(self.env_file), 'https://example.invalid',
                          str(owner_path or self.owner_wrapper))

    def backup_dir(self):
        return Path(tempfile.mkdtemp(prefix='work-', dir=self.root)) / 'backup'

    def columns(self, table):
        _, out = psql(self.dsn, command=(
            "SELECT column_name FROM information_schema.columns WHERE table_schema = 'public' "
            "AND table_name = '%s' ORDER BY ordinal_position" % table))
        return out.split()

    # ---- tests --------------------------------------------------------------------------------

    def test_the_reader_role_has_the_collectors_limited_grants(self):
        reader = self.reader_dsn
        self.assertNotEqual(psql(reader, command='SELECT * FROM public_collector_schedule', check=False)[0], 0)
        self.assertNotEqual(psql(reader, command='SELECT * FROM private_channel_policies', check=False)[0], 0)
        code, out = psql(reader, command=(
            'SELECT count(*) FROM (SELECT workspace_id, source_team_id, schedule_sha256, state_json '
            'FROM public_collector_schedule) s'), check=False)
        self.assertEqual((code, out.strip()), (0, '1'))
        for table in ('channels', 'collection_targets'):
            self.assertEqual(psql(reader, command='SELECT * FROM %s' % table, check=False)[0], 0)

    def test_the_old_reader_backup_is_refused_by_the_database(self):
        """The reader's `\\copy ... SELECT *` was the production failure (permission denied, psql exit 3)."""
        env = self.real_env()
        dest = self.backup_dir()
        dest.mkdir(parents=True)
        old_sql = ("\\copy (SELECT * FROM public_collector_schedule) TO 'public_collector_schedule.csv' "
                   "WITH (FORMAT csv, HEADER true)\n")
        with self.assertRaises(AR.ADMISSION.Stop) as caught:
            env._database().copy_out(old_sql, str(dest), str(dest / 'err.txt'))
        self.assertEqual((caught.exception.code, caught.exception.fields), ('backup_failed', {'rc': 3}))
        # psql opens the output file before the query is refused, so an empty file stays behind.
        self.assertEqual((dest / 'public_collector_schedule.csv').stat().st_size, 0)

    def test_owner_backup_writes_all_six_tables_with_all_columns(self):
        env = self.real_env()
        dest = self.backup_dir()
        env.db_backup(dest)
        expected_rows = {'public_collection_target_admissions': 0, 'collection_targets': 1, 'channels': 1,
                         'workspace_directory_targets': 0, 'public_collector_schedule': 1,
                         'private_channel_policies': 1}
        self.assertEqual(set(expected_rows), set(AR.BACKUP_TABLES))
        for table in AR.BACKUP_TABLES:
            path = dest / (table + '.csv')
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            with open(path, newline='', encoding='utf-8') as handle:
                rows = list(csv.reader(handle))
            self.assertEqual(rows[0], self.columns(table), table)
            self.assertEqual(len(rows) - 1, expected_rows[table], table)
        # A column outside the collector's 4-column grant is present in the backup.
        with open(dest / 'public_collector_schedule.csv', newline='', encoding='utf-8') as handle:
            self.assertIn('updated_at', next(csv.reader(handle)))

    def test_the_backup_is_not_done_with_the_reader_connection(self):
        """Pointing the 'owner' wrapper at the reader role fails the way production did (backup_failed rc=3)."""
        env = self.real_env(owner_path=self.reader_as_owner_wrapper)
        with self.assertRaises(AR.Stop) as caught:
            env.db_backup(self.backup_dir())
        self.assertEqual(caught.exception.code, 'backup_failed')
        self.assertEqual(caught.exception.fields, {'rc': 3})


if __name__ == '__main__':
    unittest.main()
