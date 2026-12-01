"""Synthetic-only tests for scripts/renew_public_admission.py.

No real Slack, database, channel, UUID or hash values. No psql or database is started and no
generated SQL is executed. Fixture directories live under SLACKLOGGER_OWNER_SQL_TEST_ROOT (or the
system temp directory) and are removed afterwards.
Run: python3 -B -m unittest discover -s tests/owner-sql -v
"""
import contextlib
import csv
import datetime
import hashlib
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
import uuid

ROOT = Path(__file__).resolve().parents[2]
GENERATOR = ROOT / 'scripts' / 'generate_owner_channel_sql.py'
RENEWER = ROOT / 'scripts' / 'renew_public_admission.py'


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gen = load('generate_owner_channel_sql', GENERATOR)
renew = load('renew_public_admission', RENEWER)

TEAM = 'TSYNTHETIC01'
WORKSPACE = str(uuid.UUID(int=0xB001))
DATABASE_IDENTITY = str(uuid.UUID(int=0xC001))
COUNT = 3
RENEWAL_FILES = {
    'stage_renewals.csv', 'renewal-body.sql', 'renewal-verify.sql', 'renewal-dry.sql',
    'renewal-apply.sql', 'renewal-receipt.safe.json',
}
LEADING_TOKEN = re.compile(r'\b[CTU](?=[A-Z0-9]*[0-9])[A-Z0-9]{8,31}\b')
UUID_TOKEN = re.compile(r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}')


def slack_channel(index):
    return f'C{index:08d}'


def channel_uuid(index):
    return str(uuid.UUID(int=0xA000 + index))


def root_directory():
    base = os.environ.get('SLACKLOGGER_OWNER_SQL_TEST_ROOT') or tempfile.gettempdir()
    return os.path.realpath(base)


def format_utc(moment):
    return gen.format_utc(moment)


class Fixture:
    """Synthetic pinned inputs. Each file is written owner-only with its SHA-256 recorded."""

    def __init__(self, root):
        self.dir = Path(tempfile.mkdtemp(prefix='renew-fixture-', dir=root))
        os.chmod(self.dir, 0o700)
        self.now = datetime.datetime.now(datetime.timezone.utc).replace(microsecond=0)
        self.checked = self.now - datetime.timedelta(minutes=10)
        self.files = {}
        ids = [slack_channel(i) for i in range(1, COUNT + 1)]
        self.plan_doc = {
            'version': 1,
            'database_identity': DATABASE_IDENTITY,
            'db_logical_hash': gen.database_logical_hash(DATABASE_IDENTITY),
            'workspace_id': WORKSPACE,
            'slack_team_id': TEAM,
            'targets': [
                {
                    'workspace_id': WORKSPACE,
                    'channel_id': channel_uuid(i),
                    'slack_team_id': TEAM,
                    'slack_channel_id': slack_channel(i),
                    'mapping_evidence_hash': gen.sha256_hex(f'synthetic-evidence-{i}'.encode()),
                }
                for i in range(1, COUNT + 1)
            ],
        }
        self.pin('plan', self.plan_doc)
        self.pin('targets', {'slack_channel_ids': ids})
        self.pin('facts', self.facts_doc(ids))

    def pin(self, key, document):
        data = document if isinstance(document, bytes) else gen.encode_document(document)
        path = self.dir / f'{key}.json'
        descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
        with os.fdopen(descriptor, 'wb') as stream:
            stream.write(data)
        self.files[key] = (str(path), gen.sha256_hex(data))
        return self.files[key]

    def facts_doc(self, ids, plan_sha=None, flags=None, extra=None):
        plan_sha = plan_sha or self.files['plan'][1]
        flags = flags or {}
        channels = {
            slack_id: {'ordinary_public': flags.get(slack_id, {}).get('ordinary_public', True),
                       'collector_member': flags.get(slack_id, {}).get('collector_member', True)}
            for slack_id in ids
        }
        doc = {'version': 1, 'collection_plan_sha256': plan_sha, 'channels': channels}
        doc.update(extra or {})
        return doc

    def option(self, flag, key):
        path, digest = self.files[key]
        return [flag, path, flag + '-sha256', digest]

    def argv(self, out, extra=()):
        return (self.option('--plan', 'plan') + self.option('--targets', 'targets')
                + self.option('--facts', 'facts') + ['--out-dir', str(out)] + list(extra))


def run_main(argv):
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = renew.main(argv)
    return code, out.getvalue(), err.getvalue()


class RenewalTestCase(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.root = Path(tempfile.mkdtemp(prefix='renew-synthetic-', dir=root_directory()))
        os.chmod(cls.root, 0o700)

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.root, ignore_errors=True)

    def setUp(self):
        self.fx = Fixture(self.root)
        self.out = Path(tempfile.mkdtemp(prefix='out-', dir=self.root))
        os.chmod(self.out, 0o700)

    def assert_rejected(self, argv, code):
        result, _, err = run_main(argv)
        self.assertEqual(result, 2)
        self.assertIn(code, err)
        for identifier in (slack_channel(1), WORKSPACE):
            self.assertNotIn(identifier, err)
        return err

    def read_csv(self, out):
        with open(out / 'stage_renewals.csv', encoding='utf-8', newline='') as handle:
            return list(csv.DictReader(handle))


class RenewalSuccessTests(RenewalTestCase):
    def test_default_run_writes_only_the_renewal_files_with_mode_0600(self):
        result, _, _ = run_main(self.fx.argv(self.out))
        self.assertEqual(result, 0)
        self.assertEqual({p.name for p in self.out.iterdir()}, RENEWAL_FILES)
        for path in self.out.iterdir():
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600, path.name)
        receipt = json.loads((self.out / 'renewal-receipt.safe.json').read_text(encoding='utf-8'))
        self.assertFalse(receipt['execution']['sql_executed_by_tool'])
        self.assertEqual(receipt['counts'], {'targets': COUNT, 'renewal_rows': COUNT})
        self.assertEqual(receipt['changed_columns'], ['checked_at', 'fresh_until'])

    def test_default_times_are_now_and_now_plus_seven_days(self):
        run_main(self.fx.argv(self.out))
        rows = self.read_csv(self.out)
        self.assertEqual(len(rows), COUNT)
        checked = gen.parse_utc(rows[0]['checked_at'], 'x')
        fresh = gen.parse_utc(rows[0]['fresh_until'], 'x')
        now = datetime.datetime.now(datetime.timezone.utc)
        self.assertLessEqual(checked, now)
        self.assertLessEqual(now - checked, datetime.timedelta(seconds=5))
        self.assertEqual(fresh - checked, datetime.timedelta(days=7))
        self.assertTrue(all(row['ordinary_public'] == 'true' and row['collector_member'] == 'true' for row in rows))

    def test_explicit_times_are_written_to_every_row(self):
        checked = format_utc(self.fx.now - datetime.timedelta(minutes=5))
        fresh = format_utc(self.fx.now + datetime.timedelta(days=6))
        argv = self.fx.argv(self.out, ['--checked-at', checked, '--fresh-until', fresh])
        self.assertEqual(run_main(argv)[0], 0)
        rows = self.read_csv(self.out)
        self.assertTrue(all(row['checked_at'] == checked and row['fresh_until'] == fresh for row in rows))

    def test_stdout_contains_no_identifiers(self):
        _, out, err = run_main(self.fx.argv(self.out))
        self.assertEqual(err, '')
        self.assertIsNone(LEADING_TOKEN.search(out))
        self.assertIsNone(UUID_TOKEN.search(out))
        self.assertNotIn(WORKSPACE, out)

    def test_generated_sql_passes_the_renewal_static_check(self):
        run_main(self.fx.argv(self.out))
        for name in ('renewal-body.sql', 'renewal-verify.sql', 'renewal-dry.sql', 'renewal-apply.sql'):
            text = (self.out / name).read_text(encoding='utf-8')
            self.assertEqual(renew.renewal_static_violations(name, text), [], name)

    def test_only_one_update_sets_checked_at_and_fresh_until(self):
        run_main(self.fx.argv(self.out))
        body = (self.out / 'renewal-body.sql').read_text(encoding='utf-8')
        self.assertEqual(len(re.findall(r'\bUPDATE\b', body)), 1)
        self.assertEqual(re.findall(r'\bSET\s+(?!LOCAL\b)(\w+)\s*=', body), ['checked_at'])
        verify = (self.out / 'renewal-verify.sql').read_text(encoding='utf-8')
        self.assertIsNone(re.search(r'\bUPDATE\b|\bDELETE\b|\bINSERT\b', verify))

    def test_no_binding_or_flag_column_is_written_by_any_statement(self):
        run_main(self.fx.argv(self.out))
        sql = ''.join((self.out / name).read_text(encoding='utf-8') for name in
                      ('renewal-body.sql', 'renewal-verify.sql'))
        for column in ('slack_channel_id', 'slack_team_id', 'mapping_evidence_hash', 'collection_plan_sha256',
                       'workspace_id', 'ordinary_public', 'collector_member'):
            self.assertIsNone(re.search(rf'\b{column}\s*=(?!\s*[sp]\.)', sql), column)

    def test_dry_rolls_back_and_apply_commits(self):
        run_main(self.fx.argv(self.out))
        dry = (self.out / 'renewal-dry.sql').read_text(encoding='utf-8')
        apply = (self.out / 'renewal-apply.sql').read_text(encoding='utf-8')
        self.assertIn('ROLLBACK;', dry)
        self.assertNotIn('COMMIT;', dry)
        self.assertIn('COMMIT;', apply)
        self.assertNotIn('ROLLBACK;', apply)
        self.assertIn('\\i renewal-body.sql', dry)
        self.assertIn('\\i renewal-verify.sql', apply)

    def test_copy_reads_only_the_fixed_relative_csv(self):
        run_main(self.fx.argv(self.out))
        body = (self.out / 'renewal-body.sql').read_text(encoding='utf-8')
        copies = [line for line in body.splitlines() if line.startswith('\\copy')]
        self.assertEqual(copies, ["\\copy stage_renewals FROM 'stage_renewals.csv' CSV HEADER"])

    def test_sql_has_no_literal_identifiers_or_secret_text(self):
        run_main(self.fx.argv(self.out))
        for name in ('renewal-body.sql', 'renewal-verify.sql', 'renewal-dry.sql', 'renewal-apply.sql'):
            text = (self.out / name).read_text(encoding='utf-8')
            self.assertIsNone(UUID_TOKEN.search(text), name)
            self.assertIsNone(LEADING_TOKEN.search(text), name)
            self.assertIsNone(gen._CONNECTION_OR_SECRET.search(text), name)
            self.assertEqual(set(re.findall(r":'([a-z_][a-z0-9_]*)'", text)) - {
                'adm_admissions', 'adm_channels', 'adm_collection_targets', 'adm_memberships',
                'adm_membership_sync_state', 'adm_channel_grants', 'adm_workspace_directory_targets',
                'adm_sessions', 'adm_binding_digest', 'adm_others_digest'}, set(), name)


class RenewalStaticCheckTests(unittest.TestCase):
    def test_static_check_rejects_delete_truncate_and_grants(self):
        for statement in ('DELETE FROM public_collection_target_admissions;',
                          'TRUNCATE public_collection_target_admissions;',
                          'GRANT UPDATE ON public_collection_target_admissions TO x;',
                          'INSERT INTO public_collection_target_admissions SELECT * FROM stage_renewals;'):
            self.assertIn('forbidden_statement',
                          renew.renewal_static_violations('renewal-body.sql', statement + '\n'), statement)

    def test_static_check_rejects_a_binding_column_in_set(self):
        text = ('UPDATE public_collection_target_admissions AS p\n'
                'SET checked_at = s.checked_at, fresh_until = s.fresh_until,\n'
                '    slack_channel_id = s.slack_channel_id\n'
                'FROM stage_renewals AS s\n'
                'WHERE p.workspace_id = s.workspace_id AND p.channel_id = s.channel_id;\n')
        self.assertIn('update_shape', renew.renewal_static_violations('renewal-body.sql', text))

    def test_static_check_rejects_an_unexpected_copy_and_literal_ids(self):
        text = "\\copy stage_renewals FROM '/etc/passwd' CSV HEADER\n-- " + slack_channel(1) + '\n'
        problems = renew.renewal_static_violations('renewal-body.sql', text)
        self.assertIn('unexpected_copy_line', problems)
        self.assertIn('literal_identifier', problems)

    def test_static_check_requires_dry_to_end_with_rollback(self):
        self.assertIn('dry_transaction_shape',
                      renew.renewal_static_violations('renewal-dry.sql', 'BEGIN;\nCOMMIT;\n'))
        self.assertIn('apply_transaction_shape',
                      renew.renewal_static_violations('renewal-apply.sql', 'BEGIN;\nROLLBACK;\n'))

    def test_static_check_rejects_unknown_psql_variables(self):
        text = "SELECT :'pre_admissions';\n"
        self.assertIn('unknown_psql_variable', renew.renewal_static_violations('renewal-body.sql', text))


class RenewalRejectionTests(RenewalTestCase):
    def test_pinned_input_sha_mismatch_is_rejected(self):
        argv = self.fx.argv(self.out)
        for flag in ('--plan-sha256', '--targets-sha256', '--facts-sha256'):
            tampered = list(argv)
            tampered[tampered.index(flag) + 1] = '0' * 64
            self.assert_rejected(tampered, 'input_sha256_mismatch')
        self.assertEqual(list(self.out.iterdir()), [])

    def test_relative_input_path_is_rejected(self):
        argv = self.fx.argv(self.out)
        argv[argv.index('--plan') + 1] = 'plan.json'
        self.assert_rejected(argv, 'input_path_invalid')

    def test_targets_outside_the_plan_are_rejected(self):
        outside = self.fx.dir / 'outside.json'
        outside.write_bytes(gen.encode_document({'slack_channel_ids': [slack_channel(9)]}))
        argv = self.fx.argv(self.out)
        argv[argv.index('--targets') + 1] = str(outside)
        argv[argv.index('--targets-sha256') + 1] = gen.sha256_hex(outside.read_bytes())
        self.assert_rejected(argv, 'renewal_target_outside_plan')

    def test_facts_must_name_the_plan_sha_and_channel_set(self):
        ids = [slack_channel(i) for i in range(1, COUNT + 1)]
        wrong_plan = self.fx.pin('facts_wrong_plan', self.fx.facts_doc(ids, plan_sha='1' * 64))
        argv = self.fx.argv(self.out)
        argv[argv.index('--facts') + 1], argv[argv.index('--facts-sha256') + 1] = wrong_plan
        self.assert_rejected(argv, 'renewal_plan_sha_mismatch')

        short = self.fx.pin('facts_short', self.fx.facts_doc(ids[:2]))
        argv[argv.index('--facts') + 1], argv[argv.index('--facts-sha256') + 1] = short
        self.assert_rejected(argv, 'renewal_facts_channel_set_mismatch')

    def test_facts_extra_or_missing_keys_are_rejected(self):
        ids = [slack_channel(i) for i in range(1, COUNT + 1)]
        extra = self.fx.pin('facts_extra', self.fx.facts_doc(ids, extra={'fresh_until': 'x'}))
        argv = self.fx.argv(self.out)
        argv[argv.index('--facts') + 1], argv[argv.index('--facts-sha256') + 1] = extra
        self.assert_rejected(argv, 'renewal_facts_fields')

    def test_facts_flags_must_both_be_true(self):
        ids = [slack_channel(i) for i in range(1, COUNT + 1)]
        argv = self.fx.argv(self.out)
        for key, code in (('ordinary_public', 'renewal_not_ordinary_public'),
                          ('collector_member', 'renewal_not_collector_member')):
            flagged = self.fx.pin(f'facts_{key}', self.fx.facts_doc(
                ids, flags={ids[0]: {key: False}}))
            argv[argv.index('--facts') + 1], argv[argv.index('--facts-sha256') + 1] = flagged
            self.assert_rejected(argv, code)

    def test_checked_at_must_not_be_future_or_older_than_six_hours(self):
        future = format_utc(self.fx.now + datetime.timedelta(minutes=5))
        self.assert_rejected(self.fx.argv(self.out, ['--checked-at', future]), 'renewal_checked_at_in_future')
        old = format_utc(self.fx.now - datetime.timedelta(hours=7))
        self.assert_rejected(self.fx.argv(self.out, ['--checked-at', old]), 'renewal_checked_at_too_old')

    def test_fresh_until_window_is_between_one_hour_and_seven_days(self):
        past = format_utc(self.fx.now - datetime.timedelta(minutes=1))
        self.assert_rejected(self.fx.argv(self.out, ['--fresh-until', past]), 'renewal_fresh_until_invalid')
        soon = format_utc(self.fx.now + datetime.timedelta(minutes=30))
        self.assert_rejected(self.fx.argv(self.out, ['--fresh-until', soon]), 'renewal_fresh_until_too_soon')
        far = format_utc(self.fx.now + datetime.timedelta(days=8))
        self.assert_rejected(self.fx.argv(self.out, ['--fresh-until', far]), 'renewal_fresh_until_too_long')
        self.assertEqual(list(self.out.iterdir()), [])

    def test_seven_day_window_is_accepted(self):
        exactly = format_utc(self.fx.now + datetime.timedelta(days=7) - datetime.timedelta(seconds=30))
        self.assertEqual(run_main(self.fx.argv(self.out, ['--fresh-until', exactly]))[0], 0)

    def test_output_directory_must_be_owner_0700_and_outside_repo(self):
        loose = Path(tempfile.mkdtemp(prefix='loose-', dir=self.root))
        os.chmod(loose, 0o755)
        self.assert_rejected(self.fx.argv(loose), 'output_dir_permissions')
        self.assert_rejected(self.fx.argv(ROOT / 'tests'), 'output_inside_repository')

    def test_existing_output_is_never_overwritten(self):
        self.assertEqual(run_main(self.fx.argv(self.out))[0], 0)
        self.assert_rejected(self.fx.argv(self.out), 'output_exists')


class AdmissionWindowConstantTests(unittest.TestCase):
    """The generator's admission rule must match the renewal window: no more than seven days."""

    def test_generator_constant_is_seven_days(self):
        self.assertEqual(gen.ADMISSION_MAX_VALIDITY, datetime.timedelta(days=7))
        self.assertEqual(renew.gen.ADMISSION_MAX_VALIDITY, datetime.timedelta(days=7))

    def test_generated_sql_checks_checked_at_and_the_seven_day_limit(self):
        text = gen.ADMISSIONS_BODY_SQL
        self.assertIn('checked_at > clock_timestamp()', text)
        self.assertIn("fresh_until - clock_timestamp() > interval '7 days'", text)


if __name__ == '__main__':
    unittest.main()
