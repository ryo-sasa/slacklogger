"""Synthetic-only tests for scripts/migrate_membership_freshness.py.

No real Slack, database, channel, UUID or hash values. No psql or database is started and no
generated SQL is executed (the SQL was exercised separately on a scratch PostgreSQL; see
docs/verification-log.md). Fixture directories live under SLACKLOGGER_OWNER_SQL_TEST_ROOT (or the
system temp directory) and are removed afterwards.
Run: python3 -B -m unittest discover -s tests/owner-sql -v
"""
import contextlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import shutil
import stat
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
TOOL = ROOT / 'scripts' / 'migrate_membership_freshness.py'
CORE_MEMBERSHIP = ROOT / 'crates' / 'archive-core' / 'src' / 'membership.rs'
MIGRATION = ROOT / 'migrations' / '0020_membership_freshness_limits.sql'


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


tool = load('migrate_membership_freshness', TOOL)
gen = tool.gen

FILES = {
    'membership-freshness-body.sql', 'membership-freshness-verify.sql',
    'membership-freshness-dry.sql', 'membership-freshness-apply.sql',
    'membership-freshness-check.sql', 'membership-freshness-receipt.safe.json',
}
UUID_TOKEN = re.compile(r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}')
SLACK_TOKEN = re.compile(r'\b[CTU](?=[A-Z0-9]*[0-9])[A-Z0-9]{8,31}\b')


def rust_constant(name):
    match = re.search(r'pub const %s: u32 = ([0-9_]+);' % name, CORE_MEMBERSHIP.read_text())
    assert match, name
    return int(match.group(1).replace('_', ''))


class GeneratorTestCase(unittest.TestCase):
    def setUp(self):
        base = os.environ.get('SLACKLOGGER_OWNER_SQL_TEST_ROOT') or tempfile.gettempdir()
        self.root = tempfile.mkdtemp(prefix='mfr-test-', dir=os.path.realpath(base))
        os.chmod(self.root, 0o700)
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        self.out = os.path.join(os.path.realpath(self.root), 'out')
        os.mkdir(self.out, 0o700)

    def run_tool(self, *extra, out=None):
        argv = ['--out-dir', out or self.out, *extra]
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            code = tool.main(argv)
        return code, stdout.getvalue(), stderr.getvalue()

    def read(self, name):
        return Path(self.out, name).read_text()

    def generate(self, *extra):
        code, stdout, _ = self.run_tool(*extra)
        self.assertEqual(code, 0)
        return stdout


class DefaultsMatchRustConstants(unittest.TestCase):
    def test_defaults_equal_the_shared_rust_constants(self):
        self.assertEqual(tool.DEFAULT_FRESHNESS, rust_constant('MEMBERSHIP_FRESHNESS_SECONDS'))
        self.assertEqual(tool.DEFAULT_INTERVAL, rust_constant('MEMBERSHIP_INTERVAL_SECONDS'))
        self.assertEqual(tool.MAX_SECONDS, rust_constant('MAX_FRESHNESS_SECONDS'))
        self.assertEqual((tool.DEFAULT_FRESHNESS, tool.DEFAULT_INTERVAL), (72 * 3600, 48 * 3600))

    def test_migration_0020_relaxes_exactly_the_two_tables_to_seven_days(self):
        text = MIGRATION.read_text()
        code = '\n'.join(line for line in text.splitlines() if not line.startswith('--'))
        self.assertEqual(code.count('ALTER TABLE'), 2)
        self.assertEqual(code.count('BETWEEN 60 AND 604800'), 2)
        self.assertEqual(code.count('BETWEEN 1 AND 604800'), 2)
        self.assertNotIn('3600', code)
        self.assertEqual(sorted(set(re.findall(r'ALTER TABLE (\w+)', code))),
                         ['membership_sync_state', 'workspace_directory_state'])
        # DDL only: no data statement, no table-level check dropped other than the two column limits.
        self.assertIsNone(re.search(r'\b(INSERT|UPDATE|DELETE|TRUNCATE|CREATE|GRANT|REVOKE)\b', code))
        self.assertEqual(len(re.findall(r'DROP CONSTRAINT', code)), 4)
        self.assertEqual(len(re.findall(r'ADD CONSTRAINT', code)), 4)


class MigrationSuccessTests(GeneratorTestCase):
    def test_writes_only_the_expected_files_with_mode_0600(self):
        self.generate()
        self.assertEqual(set(os.listdir(self.out)), FILES)
        for name in FILES:
            info = os.lstat(os.path.join(self.out, name))
            self.assertEqual(stat.S_IMODE(info.st_mode), 0o600)

    def test_default_values_are_bound_only_in_the_dry_and_apply_files(self):
        self.generate()
        for name in ('membership-freshness-dry.sql', 'membership-freshness-apply.sql'):
            text = self.read(name)
            self.assertIn('\\set mfr_freshness 259200\n', text)
            self.assertIn('\\set mfr_interval 172800\n', text)
        for name in ('membership-freshness-body.sql', 'membership-freshness-verify.sql',
                     'membership-freshness-check.sql'):
            self.assertIsNone(re.search(r'\b(259200|172800)\b', self.read(name)))
            self.assertNotIn('\\set mfr_', self.read(name))

    def test_custom_values_flow_to_the_entry_files_and_receipt(self):
        self.generate('--membership-freshness', '345600', '--membership-interval', '86400')
        self.assertIn('\\set mfr_freshness 345600\n', self.read('membership-freshness-apply.sql'))
        self.assertIn('\\set mfr_interval 86400\n', self.read('membership-freshness-dry.sql'))
        receipt = json.loads(self.read('membership-freshness-receipt.safe.json'))
        self.assertEqual(receipt['settings'], {'freshness_seconds': 345600, 'interval_seconds': 86400})
        self.assertEqual(receipt['validation']['sql_execution'], 'not_run')
        self.assertFalse(receipt['execution']['sql_executed_by_tool'])

    def test_dry_rolls_back_and_apply_commits(self):
        self.generate()
        dry = self.read('membership-freshness-dry.sql')
        apply = self.read('membership-freshness-apply.sql')
        self.assertTrue(dry.rstrip().endswith('ROLLBACK;'))
        self.assertNotRegex(dry, r'\bCOMMIT\b')
        self.assertTrue(apply.rstrip().endswith('COMMIT;'))
        self.assertNotRegex(apply, r'\bROLLBACK\b')
        for text in (dry, apply):
            self.assertIn('\\i membership-freshness-body.sql\n\\i membership-freshness-verify.sql\n', text)
            self.assertIn('\\set ON_ERROR_STOP on', text)

    def test_no_copy_no_csv_no_identifiers_no_secret_text(self):
        self.generate()
        for name in FILES:
            text = self.read(name)
            self.assertNotRegex(text, r'(?i)\\copy|\bCOPY\b|\.csv')
            self.assertIsNone(UUID_TOKEN.search(text), name)
            self.assertIsNone(SLACK_TOKEN.search(text), name)
            self.assertNotRegex(text, r'(?i)postgres(ql)?://|password|sslmode')

    def test_generated_sql_passes_the_static_check(self):
        self.generate()
        for name in FILES:
            if name.endswith('.sql'):
                self.assertEqual(tool.static_violations(name, self.read(name)), [], name)

    def test_exactly_one_update_writes_only_the_allowed_columns_on_existing_rows(self):
        self.generate()
        body = self.read('membership-freshness-body.sql')
        self.assertEqual(len(re.findall(r'\bUPDATE\b', body)), 1)
        self.assertIn('UPDATE membership_sync_state AS s', body)
        match = re.search(r'UPDATE membership_sync_state AS s\s+SET (.*?)\s+FROM mfr_params', body, re.DOTALL)
        assigned = set(tool._ASSIGN.findall(match.group(1)))
        self.assertEqual(assigned, tool.ALLOWED_SET_COLUMNS)
        self.assertEqual(sorted(assigned), tool.CHANGED_COLUMNS)
        for column in ('scope_json', 'scope_digest', 'revision', 'enabled', 'blocked', 'failure_count',
                       'last_failure_code', 'last_completed_at', 'configured_at'):
            self.assertNotIn(column, assigned)
        for forbidden in ('INSERT', 'DELETE', 'TRUNCATE', 'DROP', 'ALTER', 'GRANT'):
            self.assertNotRegex(body, r'\b%s\b' % forbidden)

    def test_claim_is_cleared_with_the_fence_advanced_and_rows_already_current_are_skipped(self):
        self.generate()
        body = self.read('membership-freshness-body.sql')
        self.assertIn('fence = s.fence + 1', body)
        for column in ('run_id', 'observed_at', 'fresh_until', 'lease_expires_at'):
            self.assertRegex(body, r'%s = NULL' % column)
        self.assertIn('AND b.changes', body)  # only rows that differ from the target values
        self.assertIn('IS DISTINCT FROM (p.freshness_seconds, p.interval_seconds)', body)
        self.assertIn('s.enabled AND NOT s.blocked', body)  # first wave only for runnable rows

    def test_body_prechecks_cover_services_directory_margin_and_migration(self):
        self.generate()
        body = self.read('membership-freshness-body.sql')
        for code in ('precheck_params_range', 'precheck_migration_0020_missing', 'precheck_no_rows',
                     'precheck_live_claim', 'precheck_directory_margin'):
            self.assertIn("'%s'" % code, body)
        self.assertIn('d.freshness_seconds < p.freshness_seconds + d.interval_seconds + 43200', body)
        self.assertIn('version = 20 AND success', body)
        # Every value use is a quoted psql binding cast to integer.
        self.assertEqual(len(re.findall(r":'mfr_(freshness|interval)'::integer", body)), 2)

    def test_verify_covers_other_rows_memberships_directory_and_boundaries(self):
        self.generate()
        verify = self.read('membership-freshness-verify.sql')
        for code in ('verify_values', 'verify_updated_rows', 'verify_other_rows_changed',
                     'verify_memberships_changed', 'verify_directory_state_changed',
                     'verify_directory_accounts_changed', 'verify_boundary_channels',
                     'verify_boundary_collection_targets', 'verify_boundary_channel_grants',
                     'verify_boundary_directory_targets', 'verify_boundary_sessions'):
            self.assertIn("'%s'" % code, verify)
        self.assertNotRegex(verify, r'\bUPDATE\b')

    def test_check_file_is_read_only_and_fails_on_mismatch(self):
        self.generate()
        check = self.read('membership-freshness-check.sql')
        self.assertIn('BEGIN READ ONLY;', check)
        self.assertTrue(check.rstrip().endswith('ROLLBACK;'))
        self.assertIn("'check_values'", check)
        self.assertNotRegex(check, r'\b(UPDATE|INSERT|DELETE)\b')

    def test_stdout_contains_only_settings_and_validation(self):
        stdout = self.generate()
        document = json.loads(stdout)
        self.assertEqual(set(document), {'settings', 'validation'})
        self.assertEqual(document['validation']['sql_execution'], 'not_run')


class StaticCheckTests(unittest.TestCase):
    BODY = 'membership-freshness-body.sql'

    def good_body(self):
        return tool.BODY_SQL

    def test_rejects_data_deleting_and_privilege_statements(self):
        for statement in ('DELETE FROM membership_sync_state;', 'TRUNCATE memberships;', 'DROP TABLE x;',
                          'GRANT ALL ON memberships TO x;', 'INSERT INTO memberships VALUES (1);'):
            self.assertIn('forbidden_statement',
                          tool.static_violations(self.BODY, self.good_body() + statement + '\n'))

    def test_rejects_copy_and_shell_meta_commands(self):
        for line in ('\\copy x FROM \'x.csv\' CSV HEADER', '\\! id', '\\o out.txt'):
            problems = tool.static_violations(self.BODY, self.good_body() + line + '\n')
            self.assertTrue(problems, line)

    def test_rejects_extra_assigned_columns_and_second_update(self):
        text = self.good_body().replace('fence = s.fence + 1,', 'fence = s.fence + 1, failure_count = 0,')
        self.assertIn('update_columns', tool.static_violations(self.BODY, text))
        text = self.good_body() + 'UPDATE memberships SET state = state;\n'
        self.assertIn('update_shape', tool.static_violations(self.BODY, text))

    def test_rejects_literal_setting_values_in_the_body(self):
        text = self.good_body().replace(":'mfr_freshness'::integer", '259200')
        self.assertIn('literal_setting_value', tool.static_violations(self.BODY, text))

    def test_rejects_unknown_psql_variables_and_literal_ids(self):
        self.assertIn('unknown_psql_variable',
                      tool.static_violations(self.BODY, self.good_body() + "SELECT :'other_value';\n"))
        self.assertIn('literal_identifier',
                      tool.static_violations(self.BODY, self.good_body() + "-- C12345678\n"))
        self.assertIn('literal_identifier', tool.static_violations(
            self.BODY, self.good_body() + '-- 00000000-0000-0000-0000-000000000001\n'))

    def test_rejects_transaction_control_in_included_files(self):
        self.assertIn('transaction_control_outside_runner',
                      tool.static_violations(self.BODY, self.good_body() + 'COMMIT;\n'))

    def test_entry_files_require_the_matching_terminator(self):
        dry = tool.entry_sql(259200, 172800, 'ROLLBACK')
        apply = tool.entry_sql(259200, 172800, 'COMMIT')
        self.assertEqual(tool.static_violations('membership-freshness-dry.sql', dry), [])
        self.assertEqual(tool.static_violations('membership-freshness-apply.sql', apply), [])
        self.assertIn('dry_transaction_shape', tool.static_violations('membership-freshness-dry.sql', apply))
        self.assertIn('apply_transaction_shape', tool.static_violations('membership-freshness-apply.sql', dry))

    def test_set_lines_are_only_allowed_in_entry_files_with_integer_values(self):
        bad = tool.entry_sql(259200, 172800, 'ROLLBACK').replace('\\set mfr_interval 172800',
                                                                  '\\set mfr_interval 1; DROP')
        self.assertIn('unexpected_set_line', tool.static_violations('membership-freshness-dry.sql', bad))
        self.assertIn('unexpected_set_line',
                      tool.static_violations(self.BODY, self.good_body() + '\\set mfr_freshness 1\n'))


class SettingsRejectionTests(GeneratorTestCase):
    def rejected(self, *extra, code=None):
        status, stdout, stderr = self.run_tool(*extra)
        self.assertEqual(status, 2)
        self.assertEqual(stdout, '')
        self.assertEqual(os.listdir(self.out), [])
        if code:
            self.assertIn(code, stderr)

    def test_range_is_60_to_604800_and_interval_below_freshness(self):
        self.rejected('--membership-freshness', '604801', code='freshness_out_of_range')
        self.rejected('--membership-freshness', '59', '--membership-interval', '1', code='freshness_out_of_range')
        self.rejected('--membership-interval', '0', code='interval_out_of_range')
        self.rejected('--membership-interval', '259200', code='interval_not_below_freshness')
        self.rejected('--membership-freshness', '600', '--membership-interval', '600',
                      code='interval_not_below_freshness')
        self.rejected('--membership-freshness', '604800', '--membership-interval', '604800',
                      code='interval_not_below_freshness')

    def test_boundaries_are_accepted(self):
        for freshness, interval in ((604800, 604799), (60, 1), (600, 120)):
            out = os.path.join(os.path.realpath(self.root), f'out-{freshness}')
            os.mkdir(out, 0o700)
            status, _, _ = self.run_tool('--membership-freshness', str(freshness),
                                         '--membership-interval', str(interval), out=out)
            self.assertEqual(status, 0, (freshness, interval))

    def test_output_directory_must_be_owner_0700_absolute_and_outside_the_repository(self):
        loose = os.path.join(os.path.realpath(self.root), 'loose')
        os.mkdir(loose, 0o755)
        os.chmod(loose, 0o755)
        self.assertEqual(self.run_tool(out=loose)[0], 2)
        self.assertEqual(self.run_tool(out='relative-dir')[0], 2)
        self.assertEqual(self.run_tool(out=str(ROOT))[0], 2)

    def test_existing_output_is_never_overwritten(self):
        self.generate()
        before = self.read('membership-freshness-body.sql')
        self.assertEqual(self.run_tool()[0], 2)
        self.assertEqual(self.read('membership-freshness-body.sql'), before)


if __name__ == '__main__':
    unittest.main()
