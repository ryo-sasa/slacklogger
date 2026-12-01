"""Synthetic-only tests for scripts/generate_owner_channel_sql.py.

No real Slack, database, channel, UUID or hash values. No psql or database is started and
no generated SQL is executed. Fixture directories live under
SLACKLOGGER_OWNER_SQL_TEST_ROOT (or the system temp directory) and are removed afterwards.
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


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gen = load('generate_owner_channel_sql', GENERATOR)

COUNT = 140
TEAM = 'TSYNTHETIC01'
WORKSPACE = str(uuid.UUID(int=0xB001))
DATABASE_IDENTITY = str(uuid.UUID(int=0xC001))
PILOT_COUNT = 3
LEADING_TOKEN = re.compile(r'\b[CTU](?=[A-Z0-9]*[0-9])[A-Z0-9]{8,31}\b')
UUID_TOKEN = re.compile(r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}')
EXPECTED_FILES = {
    'stage_workspace.csv', 'stage_channels.csv', 'stage_existing.csv', 'stage_targets.csv',
    'body.sql', 'verify.sql', 'dry.sql', 'apply.sql', 'generation-receipt.safe.json',
}
ADMISSION_FILES = {
    'stage_admissions.csv', 'admissions-body.sql', 'admissions-verify.sql',
    'admissions-dry.sql', 'admissions-apply.sql',
}


def sha(data):
    return hashlib.sha256(data).hexdigest()


def slack_channel(index):
    return f'C{index:08d}'


def channel_uuid(index):
    return str(uuid.UUID(int=0xA000 + index))


def evidence(index):
    return sha(f'synthetic-evidence-{index}'.encode())


def format_utc(moment):
    return moment.strftime('%Y-%m-%dT%H:%M:%S') + f'.{moment.microsecond:06d}Z'


def root_directory():
    base = os.environ.get('SLACKLOGGER_OWNER_SQL_TEST_ROOT') or tempfile.gettempdir()
    return os.path.realpath(base)


class Fixture:
    """Synthetic pinned inputs for one test. Each file is written beside the others with its SHA-256."""

    def __init__(self, root, now):
        self.dir = Path(tempfile.mkdtemp(prefix='owner-sql-fixture-', dir=root))
        os.chmod(self.dir, 0o700)
        self.now = now
        self.checked = format_utc(now - datetime.timedelta(hours=1))
        self.fresh = format_utc(now + datetime.timedelta(days=1))
        self.files = {}
        self.scope_ids = [slack_channel(i) for i in range(1, COUNT + 1)]
        self.pin('scope', {'slack_channel_ids': list(self.scope_ids)})
        self.pin_plan(self.plan_targets())
        self.pin_metadata(self.metadata_channels())

    def pin(self, key, document):
        data = document if isinstance(document, bytes) else json.dumps(document, sort_keys=True).encode('utf-8')
        path = self.dir / f'{key}.json'
        path.write_bytes(data)
        self.files[key] = (str(path), sha(data))
        return self.files[key]

    def plan_targets(self):
        return [
            {
                'workspace_id': WORKSPACE,
                'channel_id': channel_uuid(i),
                'slack_team_id': TEAM,
                'slack_channel_id': slack_channel(i),
                'mapping_evidence_hash': evidence(i),
            }
            for i in range(1, COUNT + 1)
        ]

    def pin_plan(self, targets, workspace=WORKSPACE, team=TEAM):
        doc = {
            'version': 1,
            'database_identity': DATABASE_IDENTITY,
            'db_logical_hash': gen.database_logical_hash(DATABASE_IDENTITY),
            'workspace_id': workspace,
            'slack_team_id': team,
            'targets': targets,
        }
        return self.pin('plan', gen.encode_document(doc))

    def metadata_channels(self, names=None):
        names = names or {}
        return [
            {
                'id': slack_channel(i),
                'name': names.get(i, f'synthetic-channel-{i:03d}'),
                'kind': 'public',
                'archived': False,
                'bot_member': True,
                'shared': False,
            }
            for i in range(1, COUNT + 1)
        ]

    def pin_metadata(self, channels, scope_sha=None, team=TEAM):
        scope_sha = scope_sha or self.files['scope'][1]
        doc = {'version': 1, 'scope_sha256': scope_sha, 'team_id': team, 'channels': channels}
        return self.pin('metadata', doc)

    def pin_admission(self, channels=None, checked=None, fresh=None, plan_sha=None):
        plan_sha = plan_sha or self.files['plan'][1]
        if channels is None:
            channels = {
                slack_channel(i): {'ordinary_public': True, 'collector_member': True}
                for i in range(1, COUNT + 1)
            }
        doc = {
            'version': 1,
            'collection_plan_sha256': plan_sha,
            'checked_at': checked or self.checked,
            'fresh_until': fresh or self.fresh,
            'channels': channels,
        }
        return self.pin('admission', doc)

    def argv(self, out, extra=()):
        base = []
        for flag, key in (('--scope', 'scope'), ('--channel-metadata', 'metadata'), ('--plan', 'plan')):
            path, digest = self.files[key]
            base += [flag, path, flag + '-sha256', digest]
        return base + ['--checked-at', self.checked, '--out-dir', str(out)] + list(extra)

    def option(self, flag, key):
        path, digest = self.files[key]
        return [flag, path, flag + '-sha256', digest]


def replace_value(argv, flag, value):
    updated = list(argv)
    updated[updated.index(flag) + 1] = value
    return updated


def run_main(argv):
    out, err = io.StringIO(), io.StringIO()
    with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
        code = gen.main(argv)
    return code, out.getvalue(), err.getvalue()


class GenerationTestCase(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.root = Path(tempfile.mkdtemp(prefix='owner-sql-synthetic-', dir=root_directory()))
        os.chmod(cls.root, 0o700)

    @classmethod
    def tearDownClass(cls):
        shutil.rmtree(cls.root, ignore_errors=True)

    def setUp(self):
        self.now = datetime.datetime.now(datetime.timezone.utc)
        self.fx = Fixture(self.root, self.now)
        self.out = Path(tempfile.mkdtemp(prefix='out-', dir=self.root))
        os.chmod(self.out, 0o700)

    def new_out(self):
        out = Path(tempfile.mkdtemp(prefix='out-', dir=self.root))
        os.chmod(out, 0o700)
        return out

    def assert_rejected(self, argv, code):
        result, _, err = run_main(argv)
        self.assertEqual(result, 2)
        self.assertIn(code, err)
        self.assertNotIn(slack_channel(1), err)
        return err

    def read_csv(self, out, name):
        with open(out / name, encoding='utf-8', newline='') as handle:
            return list(csv.DictReader(handle))


class GenerationSuccessTests(GenerationTestCase):
    def test_default_run_writes_only_the_staging_files_with_mode_0600(self):
        code, stdout, _ = run_main(self.fx.argv(self.out))
        self.assertEqual(code, 0)
        self.assertEqual({p.name for p in self.out.iterdir()}, EXPECTED_FILES)
        for path in self.out.iterdir():
            self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600, path.name)
        self.assertFalse(ADMISSION_FILES & {p.name for p in self.out.iterdir()})
        summary = json.loads(stdout)
        self.assertEqual(summary['counts']['selected_channels'], COUNT)
        self.assertEqual(summary['counts']['new_channels'], COUNT)
        self.assertEqual(summary['validation']['sql_execution'], 'not_run')

    def test_existing_row_is_verified_not_inserted_and_counted_separately(self):
        self.fx.pin('existing', {'slack_channel_ids': [slack_channel(1)]})
        code, _, _ = run_main(self.fx.argv(self.out, self.fx.option('--existing-ids', 'existing')))
        self.assertEqual(code, 0)
        channels = self.read_csv(self.out, 'stage_channels.csv')
        existing = self.read_csv(self.out, 'stage_existing.csv')
        targets = self.read_csv(self.out, 'stage_targets.csv')
        self.assertEqual(len(channels), COUNT - 1)
        self.assertNotIn(slack_channel(1), {row['slack_channel_id'] for row in channels})
        self.assertEqual([(row['slack_channel_id'], row['id']) for row in existing],
                         [(slack_channel(1), channel_uuid(1))])
        self.assertEqual(len(targets), COUNT)
        receipt = json.loads((self.out / 'generation-receipt.safe.json').read_text(encoding='utf-8'))
        self.assertEqual(receipt['counts']['new_channels'], COUNT - 1)
        self.assertEqual(receipt['counts']['existing_selected'], 1)

    def test_staged_values_follow_policy_and_checked_at(self):
        run_main(self.fx.argv(self.out))
        channels = self.read_csv(self.out, 'stage_channels.csv')
        targets = self.read_csv(self.out, 'stage_targets.csv')
        self.assertTrue(all(row['kind'] == 'public' and row['archived'] == 'false'
                            and row['collected'] == 'true' for row in channels))
        self.assertTrue(all(row['approved_scope'] == 'messages' and row['enabled'] == 'false'
                            and row['checked_at'] == self.fx.checked for row in targets))
        self.assertEqual({row['workspace_id'] for row in targets}, {WORKSPACE})
        workspace = self.read_csv(self.out, 'stage_workspace.csv')
        self.assertEqual(workspace, [{'workspace_id': WORKSPACE, 'slack_team_id': TEAM}])

    def test_pilot_stages_only_listed_ids_and_records_warnings(self):
        self.fx.pin('pilot', {'slack_channel_ids': [slack_channel(i) for i in range(1, PILOT_COUNT + 1)]})
        self.fx.pin('existing', {'slack_channel_ids': [slack_channel(1)]})
        argv = self.fx.argv(self.out, self.fx.option('--pilot-ids', 'pilot') + self.fx.option('--existing-ids', 'existing'))
        self.assertEqual(run_main(argv)[0], 0)
        channels = self.read_csv(self.out, 'stage_channels.csv')
        targets = self.read_csv(self.out, 'stage_targets.csv')
        self.assertEqual({row['slack_channel_id'] for row in channels}, {slack_channel(2), slack_channel(3)})
        self.assertEqual(len(targets), PILOT_COUNT)
        receipt = json.loads((self.out / 'generation-receipt.safe.json').read_text(encoding='utf-8'))
        self.assertIn('small_pilot_sample', receipt['warnings'])
        self.assertIn('partial_selection_remaining_scope_not_staged', receipt['warnings'])
        self.assertTrue(receipt['pilot_used'])

    def test_existing_list_may_be_empty(self):
        self.fx.pin('existing', {'slack_channel_ids': []})
        self.assertEqual(run_main(self.fx.argv(self.out, self.fx.option('--existing-ids', 'existing')))[0], 0)
        self.assertEqual(self.read_csv(self.out, 'stage_existing.csv'), [])

    def test_names_with_comma_and_quote_survive_csv_readback(self):
        self.fx.pin_metadata(self.fx.metadata_channels({2: 'synthetic,"quoted"-ch'}))
        self.assertEqual(run_main(self.fx.argv(self.out))[0], 0)
        names = {row['slack_channel_id']: row['name'] for row in self.read_csv(self.out, 'stage_channels.csv')}
        self.assertEqual(names[slack_channel(2)], 'synthetic,"quoted"-ch')

    def test_channel_names_stay_in_stage_channels_only(self):
        run_main(self.fx.argv(self.out))
        for path in self.out.iterdir():
            if path.name == 'stage_channels.csv':
                continue
            self.assertNotIn('synthetic-channel-', path.read_text(encoding='utf-8'), path.name)
        receipt = (self.out / 'generation-receipt.safe.json').read_text(encoding='utf-8')
        self.assertNotIn(slack_channel(1), receipt)
        self.assertIsNone(LEADING_TOKEN.search(receipt))
        self.assertIsNone(UUID_TOKEN.search(receipt))

    def test_stdout_contains_no_identifiers_or_names(self):
        self.fx.pin('existing', {'slack_channel_ids': [slack_channel(1)]})
        _, stdout, stderr = run_main(self.fx.argv(self.out, self.fx.option('--existing-ids', 'existing')))
        for text in (stdout, stderr):
            self.assertIsNone(LEADING_TOKEN.search(text))
            self.assertIsNone(UUID_TOKEN.search(text))
            self.assertNotIn(TEAM, text)
            self.assertNotIn('synthetic-channel-', text)


class AdmissionTests(GenerationTestCase):
    def test_admissions_are_not_written_by_default(self):
        run_main(self.fx.argv(self.out))
        self.assertEqual(ADMISSION_FILES & {p.name for p in self.out.iterdir()}, set())
        for name in ('body.sql', 'verify.sql', 'dry.sql', 'apply.sql'):
            self.assertNotIn('INSERT INTO public_collection_target_admissions',
                             (self.out / name).read_text(encoding='utf-8'), name)

    def test_include_admissions_writes_reviewed_files_with_warning_header(self):
        self.fx.pin_admission()
        argv = self.fx.argv(self.out, ['--include-admissions'] + self.fx.option('--admission-facts', 'admission'))
        self.assertEqual(run_main(argv)[0], 0)
        self.assertTrue(ADMISSION_FILES <= {p.name for p in self.out.iterdir()})
        for name in ('admissions-body.sql', 'admissions-apply.sql', 'admissions-dry.sql', 'admissions-verify.sql'):
            self.assertIn('投入前レビュー必須', (self.out / name).read_text(encoding='utf-8'), name)
        rows = self.read_csv(self.out, 'stage_admissions.csv')
        self.assertEqual(len(rows), COUNT)
        self.assertTrue(all(row['ordinary_public'] == 'true' and row['collector_member'] == 'true'
                            and row['collection_plan_sha256'] == self.fx.files['plan'][1] for row in rows))
        receipt = json.loads((self.out / 'generation-receipt.safe.json').read_text(encoding='utf-8'))
        self.assertEqual(receipt['counts']['admissions'], COUNT)
        self.assertTrue(receipt['include_admissions'])

    def test_fresh_until_beyond_seven_days_is_rejected(self):
        self.fx.pin_admission(fresh=format_utc(self.now + datetime.timedelta(days=8)))
        self.assert_rejected(self.fx.argv(self.out, ['--include-admissions']
                                          + self.fx.option('--admission-facts', 'admission')),
                             'admission_fresh_until_too_long')

    def test_admission_flags_must_match_the_option(self):
        self.fx.pin_admission()
        self.assert_rejected(self.fx.argv(self.out, ['--include-admissions']), 'admission_flags_invalid')
        self.assert_rejected(self.fx.argv(self.out, self.fx.option('--admission-facts', 'admission')),
                             'admission_flags_invalid')

    def test_expired_fresh_until_is_rejected(self):
        past_checked = format_utc(self.now - datetime.timedelta(hours=2))
        past_fresh = format_utc(self.now - datetime.timedelta(hours=1))
        self.fx.checked = past_checked
        self.fx.pin_admission(checked=past_checked, fresh=past_fresh)
        argv = self.fx.argv(self.out, ['--include-admissions'] + self.fx.option('--admission-facts', 'admission'))
        self.assert_rejected(argv, 'admission_fresh_until_expired')

    def test_plan_sha_mismatch_in_facts_is_rejected(self):
        self.fx.pin_admission(plan_sha='1' * 64)
        argv = self.fx.argv(self.out, ['--include-admissions'] + self.fx.option('--admission-facts', 'admission'))
        self.assert_rejected(argv, 'admission_plan_sha_mismatch')

    def test_not_ordinary_or_not_collector_member_is_rejected(self):
        channels = {slack_channel(i): {'ordinary_public': True, 'collector_member': True}
                    for i in range(1, COUNT + 1)}
        channels[slack_channel(2)]['ordinary_public'] = False
        self.fx.pin_admission(channels=channels)
        argv = self.fx.argv(self.out, ['--include-admissions'] + self.fx.option('--admission-facts', 'admission'))
        self.assert_rejected(argv, 'admission_not_ordinary_public')
        channels[slack_channel(2)]['ordinary_public'] = True
        channels[slack_channel(3)]['collector_member'] = False
        self.fx.pin_admission(channels=channels)
        argv = self.fx.argv(self.out, ['--include-admissions'] + self.fx.option('--admission-facts', 'admission'))
        self.assert_rejected(argv, 'admission_not_collector_member')

    def test_admission_channel_set_must_equal_selection(self):
        channels = {slack_channel(i): {'ordinary_public': True, 'collector_member': True}
                    for i in range(1, COUNT)}
        self.fx.pin_admission(channels=channels)
        argv = self.fx.argv(self.out, ['--include-admissions'] + self.fx.option('--admission-facts', 'admission'))
        self.assert_rejected(argv, 'admission_channel_set_mismatch')

    def test_metadata_must_agree_with_admission_flags(self):
        channels = self.fx.metadata_channels()
        channels[4]['bot_member'] = False
        self.fx.pin_metadata(channels)
        self.fx.pin_admission()
        argv = self.fx.argv(self.out, ['--include-admissions'] + self.fx.option('--admission-facts', 'admission'))
        self.assert_rejected(argv, 'admission_metadata_mismatch')

    def test_binding_helper_rejects_a_workspace_that_differs_from_the_plan(self):
        target = self.fx.plan_targets()[0]
        other = str(uuid.UUID(int=0xB002))
        checked = format_utc(self.now - datetime.timedelta(hours=1))
        fresh = format_utc(self.now + datetime.timedelta(days=1))
        with self.assertRaises(gen.Rejected) as caught:
            gen.admission_row_from_plan(target, other, TEAM, self.fx.files['plan'][1], checked, fresh)
        self.assertEqual(caught.exception.args[0], 'admission_binding_mismatch')


class RejectionTests(GenerationTestCase):
    def test_sha_mismatch_is_rejected_for_every_pinned_input(self):
        base = self.fx.argv(self.out)
        for flag in ('--scope-sha256', '--channel-metadata-sha256', '--plan-sha256'):
            with self.subTest(flag=flag):
                self.assert_rejected(replace_value(base, flag, '0' * 64), 'input_sha256_mismatch')
        self.fx.pin('pilot', {'slack_channel_ids': [slack_channel(1)]})
        pilot = self.fx.option('--pilot-ids', 'pilot')
        self.assert_rejected(self.fx.argv(self.out, pilot[:2] + ['--pilot-ids-sha256', '0' * 64]),
                             'input_sha256_mismatch')

    def test_scope_channel_list_must_be_unique_and_well_formed(self):
        self.fx.pin('scope', {'slack_channel_ids': [slack_channel(1), slack_channel(1)]})
        self.assert_rejected(self.fx.argv(self.out), 'scope_duplicate')

    def test_metadata_team_must_match_plan(self):
        self.fx.pin_metadata(self.fx.metadata_channels(), team='TOTHERTEAM1')
        self.assert_rejected(self.fx.argv(self.out), 'metadata_team_mismatch')

    def test_metadata_scope_sha_must_match(self):
        self.fx.pin_metadata(self.fx.metadata_channels(), scope_sha='2' * 64)
        self.assert_rejected(self.fx.argv(self.out), 'metadata_scope_sha_mismatch')

    def test_metadata_must_describe_exactly_the_scope(self):
        missing = self.fx.metadata_channels()[:-1]
        self.fx.pin_metadata(missing)
        self.assert_rejected(self.fx.argv(self.out), 'metadata_scope_mismatch')
        extra = self.fx.metadata_channels() + [{
            'id': 'C00009999', 'name': 'synthetic-extra', 'kind': 'public',
            'archived': False, 'bot_member': True, 'shared': False}]
        self.fx.pin_metadata(extra)
        self.assert_rejected(self.fx.argv(self.out), 'metadata_scope_mismatch')

    def test_archived_or_private_channel_is_rejected(self):
        channels = self.fx.metadata_channels()
        channels[0]['archived'] = True
        self.fx.pin_metadata(channels)
        self.assert_rejected(self.fx.argv(self.out), 'channel_archived')
        channels = self.fx.metadata_channels()
        channels[0]['kind'] = 'private'
        self.fx.pin_metadata(channels)
        self.assert_rejected(self.fx.argv(self.out), 'channel_kind_not_public')

    def test_pilot_outside_scope_and_empty_pilot_are_rejected(self):
        self.fx.pin('pilot', {'slack_channel_ids': ['C00009999']})
        self.assert_rejected(self.fx.argv(self.out, self.fx.option('--pilot-ids', 'pilot')), 'pilot_outside_scope')
        self.fx.pin('pilot', {'slack_channel_ids': []})
        self.assert_rejected(self.fx.argv(self.out, self.fx.option('--pilot-ids', 'pilot')), 'pilot_count')

    def test_existing_outside_scope_is_rejected(self):
        self.fx.pin('existing', {'slack_channel_ids': ['C00009999']})
        self.assert_rejected(self.fx.argv(self.out, self.fx.option('--existing-ids', 'existing')),
                             'existing_outside_scope')

    def test_plan_must_cover_exactly_the_scope(self):
        self.fx.pin_plan(self.fx.plan_targets()[:-1])
        self.assert_rejected(self.fx.argv(self.out), 'plan_scope_mismatch')

    def test_plan_uuid_must_be_canonical(self):
        targets = self.fx.plan_targets()
        targets[0]['channel_id'] = targets[0]['channel_id'].upper()
        self.fx.pin_plan(targets)
        self.assert_rejected(self.fx.argv(self.out), 'uuid_invalid')

    def test_checked_at_must_be_past_and_well_formed(self):
        future = format_utc(self.now + datetime.timedelta(hours=1))
        self.assert_rejected(replace_value(self.fx.argv(self.out), '--checked-at', future), 'checked_at_in_future')
        self.assert_rejected(replace_value(self.fx.argv(self.out), '--checked-at', '2026-10-10 00:00:00'),
                             'checked_at_invalid')

    def test_output_directory_must_be_owner_0700_absolute_and_outside_repo(self):
        os.chmod(self.out, 0o755)
        self.assert_rejected(self.fx.argv(self.out), 'output_dir_permissions')
        os.chmod(self.out, 0o700)
        with self.assertRaises(gen.Rejected) as caught:
            gen.check_output_directory('relative/out')
        self.assertEqual(caught.exception.args[0], 'output_dir_invalid')
        with self.assertRaises(gen.Rejected) as caught:
            gen.check_output_directory(str(ROOT / 'tests' / 'owner-sql' / 'nonexistent'))
        self.assertEqual(caught.exception.args[0], 'output_inside_repository')

    def test_input_inside_repository_is_rejected_before_reading(self):
        inside = str(ROOT / 'tests' / 'owner-sql' / 'nonexistent.json')
        with self.assertRaises(gen.Rejected) as caught:
            gen.read_pinned_input(inside, '0' * 64)
        self.assertEqual(caught.exception.args[0], 'input_inside_repository')

    def test_existing_output_is_never_overwritten(self):
        self.assertEqual(run_main(self.fx.argv(self.out))[0], 0)
        self.assert_rejected(self.fx.argv(self.out), 'output_exists')

    def test_missing_required_argument_exits_with_usage_error(self):
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit) as caught:
                gen.main(['--scope', self.fx.files['scope'][0]])
        self.assertEqual(caught.exception.code, 2)


class NameAndTimeRuleTests(unittest.TestCase):
    def test_control_newline_backslash_and_length_are_rejected(self):
        rejected = [
            'bad\nname', 'bad\tname', 'bad\x00name', 'bad\x1bname', 'bad\rname',
            'bad name', 'bad\\name', ' leading', 'trailing ', '',
            'x' * (gen.MAX_CHANNEL_NAME_CHARS + 1), 'zero​width', 'private line',
        ]
        for value in rejected:
            with self.subTest(value=repr(value)[:30]):
                with self.assertRaises(gen.Rejected) as caught:
                    gen.validate_channel_name(value)
                self.assertEqual(caught.exception.args[0], 'channel_name_invalid')

    def test_ordinary_names_are_accepted(self):
        for value in ['synthetic-channel-001', 'x' * gen.MAX_CHANNEL_NAME_CHARS, 'テスト,"引用"']:
            with self.subTest(value=value[:20]):
                gen.validate_channel_name(value)

    def test_rfc3339_parsing(self):
        self.assertEqual(gen.format_utc(gen.parse_utc('2026-10-10T01:02:03Z', 'x')),
                         '2026-10-10T01:02:03.000000Z')
        self.assertEqual(gen.format_utc(gen.parse_utc('2026-10-10T01:02:03.5Z', 'x')),
                         '2026-10-10T01:02:03.500000Z')
        for value in ['2026-10-10T01:02:03+09:00', '2026-10-10 01:02:03Z', '2026-02-30T00:00:00Z', 7]:
            with self.subTest(value=value):
                with self.assertRaises(gen.Rejected):
                    gen.parse_utc(value, 'x')


class GeneratedSqlTests(GenerationTestCase):
    def setUp(self):
        super().setUp()
        self.fx.pin_admission()
        argv = self.fx.argv(self.out, ['--include-admissions'] + self.fx.option('--admission-facts', 'admission'))
        self.assertEqual(run_main(argv)[0], 0)

    def sql(self, name):
        return (self.out / name).read_text(encoding='utf-8')

    def test_every_generated_sql_file_passes_the_static_check(self):
        for path in self.out.iterdir():
            if path.suffix == '.sql':
                with self.subTest(file=path.name):
                    self.assertEqual(gen.static_sql_violations(path.name, path.read_text(encoding='utf-8')), [])

    def test_no_literal_identifiers_or_inline_values_in_sql(self):
        for path in self.out.iterdir():
            if path.suffix != '.sql':
                continue
            text = path.read_text(encoding='utf-8')
            with self.subTest(file=path.name):
                self.assertNotRegex(text, r'\bVALUES\b')
                self.assertIsNone(UUID_TOKEN.search(text))
                self.assertIsNone(LEADING_TOKEN.search(text))
                self.assertNotIn('synthetic-channel-', text)

    def test_copy_reads_only_fixed_relative_csv_names_and_never_writes_out(self):
        for name in ('body.sql', 'admissions-body.sql'):
            copies = [line for line in self.sql(name).splitlines() if line.startswith('\\copy')]
            self.assertTrue(copies)
            for line in copies:
                self.assertRegex(line, r"^\\copy (stage_[a-z]+) FROM '\1\.csv' CSV HEADER$")
                self.assertNotRegex(line, r'\bTO\b')
                self.assertNotIn(':\'', line)
                self.assertNotIn('/', line)

    def test_body_and_admissions_copy_the_expected_tables(self):
        body = [line for line in self.sql('body.sql').splitlines() if line.startswith('\\copy')]
        self.assertEqual(body, [
            "\\copy stage_workspace FROM 'stage_workspace.csv' CSV HEADER",
            "\\copy stage_channels FROM 'stage_channels.csv' CSV HEADER",
            "\\copy stage_existing FROM 'stage_existing.csv' CSV HEADER",
            "\\copy stage_targets FROM 'stage_targets.csv' CSV HEADER",
        ])
        admissions = [line for line in self.sql('admissions-body.sql').splitlines() if line.startswith('\\copy')]
        self.assertEqual(admissions, ["\\copy stage_admissions FROM 'stage_admissions.csv' CSV HEADER"])

    def test_no_psql_csv_path_variables_remain(self):
        for name in ('body.sql', 'admissions-body.sql'):
            text = self.sql(name)
            for retired in ('workspace_csv', 'existing_csv', 'channels_csv', 'targets_csv', 'admissions_csv'):
                with self.subTest(file=name, variable=retired):
                    self.assertNotIn(retired, text)

    def test_precheck_and_identity_guards_are_present_in_body(self):
        body = self.sql('body.sql')
        self.assertIn('RAISE EXCEPTION', body)
        self.assertIn('precheck_channel_id_mismatch', body)
        self.assertIn('precheck_channel_uuid_conflict', body)
        self.assertIn('precheck_existing_channel_mismatch', body)
        self.assertIn('ON CONFLICT (workspace_id, slack_channel_id) DO NOTHING', body)
        self.assertIn('ON CONFLICT (workspace_id, channel_id) DO NOTHING', body)
        self.assertNotIn('DO UPDATE', body)

    def test_verify_checks_boundary_tables_unchanged(self):
        verify = self.sql('verify.sql')
        for guard in ('verify_boundary_memberships', 'verify_boundary_membership_sync_state',
                      'verify_boundary_channel_grants', 'verify_boundary_directory_targets',
                      'verify_boundary_sessions', 'verify_boundary_admissions'):
            self.assertIn(guard, verify)

    def test_dry_run_rolls_back_and_apply_commits(self):
        dry = self.sql('dry.sql')
        apply = self.sql('apply.sql')
        self.assertIn('\\set ON_ERROR_STOP on', dry)
        self.assertNotRegex(dry.upper(), r'\bCOMMIT\b')
        self.assertEqual([line for line in dry.splitlines() if line.strip() and not line.startswith('--')][-1],
                         'ROLLBACK;')
        self.assertIn('\\set ON_ERROR_STOP on', apply)
        self.assertEqual([line for line in apply.splitlines() if line.strip() and not line.startswith('--')][-1],
                         'COMMIT;')
        self.assertNotRegex(apply.upper(), r'\bROLLBACK\b')
        self.assertIn('ユーザー承認後・バックアップ後のみ実行', apply)

    def test_admission_apply_commits_and_dry_rolls_back(self):
        self.assertEqual([line for line in self.sql('admissions-dry.sql').splitlines()
                          if line.strip() and not line.startswith('--')][-1], 'ROLLBACK;')
        self.assertEqual([line for line in self.sql('admissions-apply.sql').splitlines()
                          if line.strip() and not line.startswith('--')][-1], 'COMMIT;')

    def test_sql_contains_no_connection_or_secret_text(self):
        for path in self.out.iterdir():
            if path.suffix == '.sql':
                text = path.read_text(encoding='utf-8').lower()
                with self.subTest(file=path.name):
                    for marker in ('postgres://', 'postgresql://', 'password', 'host=', 'dbname='):
                        self.assertNotIn(marker, text)

    def test_admission_insert_is_only_in_admission_files(self):
        self.assertNotIn('INSERT INTO public_collection_target_admissions', self.sql('body.sql'))
        self.assertIn('INSERT INTO public_collection_target_admissions', self.sql('admissions-body.sql'))


class ExistingRowPolicyTests(GenerationTestCase):
    """Existing (--existing-ids) rows are verified by before/after comparison, not by enabled=false."""

    def generate(self, out, existing=(), pilot=None):
        self.fx.pin('existing', {'slack_channel_ids': [slack_channel(i) for i in existing]})
        extra = self.fx.option('--existing-ids', 'existing')
        if pilot is not None:
            self.fx.pin('pilot', {'slack_channel_ids': [slack_channel(i) for i in pilot]})
            extra += self.fx.option('--pilot-ids', 'pilot')
        return run_main(self.fx.argv(out, extra))

    def sql(self, out, name):
        return (out / name).read_text(encoding='utf-8')

    def test_verify_requires_disabled_only_for_new_targets(self):
        self.assertEqual(self.generate(self.out, existing=[1])[0], 0)
        verify = self.sql(self.out, 'verify.sql')
        self.assertIn('WHERE t.channel_id NOT IN (SELECT id FROM stage_existing)', verify)
        self.assertEqual(verify.count('NOT c.enabled'), 1)
        self.assertIn("RAISE EXCEPTION 'verify_target_policy'", verify)
        self.assertIn("RAISE EXCEPTION 'verify_existing_rows_changed'", verify)
        policy_start = verify.index("RAISE EXCEPTION 'verify_target_policy'")
        self.assertLess(verify.index('NOT c.enabled'), policy_start)

    def test_existing_rows_are_snapshotted_before_the_insert(self):
        self.assertEqual(self.generate(self.out, existing=[1])[0], 0)
        body = self.sql(self.out, 'body.sql')
        snapshot = body.index('CREATE TEMP TABLE pre_existing_state')
        self.assertLess(body.index('\\gset pre_', body.index('existing_digest')), snapshot)
        self.assertLess(snapshot, body.index('INSERT INTO channels'))
        self.assertLess(snapshot, body.index('INSERT INTO collection_targets'))
        self.assertIn(':\'pre_existing_digest\'::text', body)
        self.assertIn(':\'pre_existing_count\'::bigint', body)

    def test_listed_existing_row_must_exist_with_an_approved_target(self):
        self.assertEqual(self.generate(self.out, existing=[1])[0], 0)
        body = self.sql(self.out, 'body.sql')
        self.assertIn('precheck_existing_channel_mismatch', body)
        self.assertIn('precheck_existing_target_policy', body)
        self.assertIn("c.approved_scope = 'messages'", body.split('precheck_existing_target_policy')[0])

    def test_no_update_statement_in_any_generated_sql(self):
        self.assertEqual(self.generate(self.out, existing=[1])[0], 0)
        for path in self.out.iterdir():
            if path.suffix == '.sql':
                text = path.read_text(encoding='utf-8')
                with self.subTest(file=path.name):
                    self.assertIsNone(re.search(r'\bUPDATE\b', text, re.IGNORECASE))
                    self.assertNotIn('DO UPDATE', text.upper())
        apply = self.sql(self.out, 'apply.sql')
        self.assertNotIn('UPDATE', apply.upper())
        self.assertIn('\\i body.sql', apply)
        self.assertIn('\\i verify.sql', apply)

    def test_existing_row_outside_pilot_is_still_listed_for_verification(self):
        # Pilot = slack 2..4, existing = slack 1 (not piloted): still verified, gets no target row.
        self.assertEqual(self.generate(self.out, existing=[1], pilot=[2, 3, 4])[0], 0)
        existing = self.read_csv(self.out, 'stage_existing.csv')
        self.assertEqual([row['slack_channel_id'] for row in existing], [slack_channel(1)])
        targets = {row['channel_id'] for row in self.read_csv(self.out, 'stage_targets.csv')}
        self.assertNotIn(channel_uuid(1), targets)
        self.assertEqual(len(targets), 3)
        channels = {row['slack_channel_id'] for row in self.read_csv(self.out, 'stage_channels.csv')}
        self.assertEqual(channels, {slack_channel(i) for i in (2, 3, 4)})
        receipt = json.loads((self.out / 'generation-receipt.safe.json').read_text(encoding='utf-8'))
        self.assertEqual(receipt['counts']['existing_selected'], 0)
        self.assertIn('existing_outside_selection_verified_only', receipt['warnings'])

    def test_piloted_existing_row_gets_a_target_row_and_new_rows_stay_disabled(self):
        self.assertEqual(self.generate(self.out, existing=[1], pilot=[1, 2, 3])[0], 0)
        targets = self.read_csv(self.out, 'stage_targets.csv')
        self.assertIn(channel_uuid(1), {row['channel_id'] for row in targets})
        self.assertEqual(len(targets), 3)
        for row in targets:
            self.assertEqual(row['approved_scope'], 'messages')
            self.assertEqual(row['enabled'], 'false')
        receipt = json.loads((self.out / 'generation-receipt.safe.json').read_text(encoding='utf-8'))
        self.assertEqual(receipt['counts']['existing_selected'], 1)
        self.assertNotIn('existing_outside_selection_verified_only', receipt['warnings'])


class StaticCheckerTests(unittest.TestCase):
    def test_checker_rejects_forbidden_statements_and_shapes(self):
        bad_cases = {
            'body.sql': ['DELETE FROM channels;', 'TRUNCATE collection_targets;', 'DROP TABLE memberships;',
                         'ALTER TABLE channels ADD COLUMN x int;', 'GRANT SELECT ON channels TO x;',
                         'UPDATE channels SET name = name;',
                         'INSERT INTO channels VALUES (1);',
                         'INSERT INTO collection_targets SELECT 1 ON CONFLICT (a) DO UPDATE SET enabled = true;',
                         'BEGIN;', 'COMMIT;', "\\copy stage_x FROM :'unknown_path_var' CSV HEADER",
                         "SELECT :'not_declared';", '\\copy stage_x TO :\'out_csv\' CSV',
                         "\\copy stage_workspace FROM :'workspace_csv' CSV HEADER",
                         "\\copy stage_workspace FROM 'stage_channels.csv' CSV HEADER",
                         "\\copy stage_x FROM 'stage_x.csv' CSV HEADER",
                         "\\copy stage_workspace FROM '/tmp/stage_workspace.csv' CSV HEADER",
                         "\\copy stage_workspace FROM '../stage_workspace.csv' CSV HEADER"],
            'dry.sql': ['BEGIN;\nCOMMIT;\nROLLBACK;', 'BEGIN;\nSELECT 1;'],
            'apply.sql': ['BEGIN;\nROLLBACK;\nCOMMIT;', 'BEGIN;\nSELECT 1;'],
        }
        for name, texts in bad_cases.items():
            for text in texts:
                with self.subTest(file=name, text=text[:40]):
                    self.assertTrue(gen.static_sql_violations(name, text))

    def test_checker_accepts_do_block_begin_inside_plpgsql(self):
        text = 'DO $$\nBEGIN\n    RAISE EXCEPTION \'x\';\nEND\n$$;\n'
        self.assertEqual(gen.static_sql_violations('body.sql', text), [])

    def test_checker_rejects_connection_text_and_literal_identifiers(self):
        self.assertTrue(gen.static_sql_violations('body.sql', 'SELECT 1; -- postgres://example'))
        self.assertTrue(gen.static_sql_violations('body.sql', "SELECT 'C00000001';"))
        self.assertTrue(gen.static_sql_violations(
            'body.sql', "SELECT '" + channel_uuid(5) + "';"))


def receipt_document(ids, excluded_nonmember=(), excluded_archived=()):
    """Synthetic frozen-scope receipt with the same key set as the real receipt."""
    doc = {
        'automatic_join': False,
        'automatic_scope_expansion': False,
        'excluded_archived_channel_ids': list(excluded_archived),
        'excluded_nonmember_channel_ids': list(excluded_nonmember),
        'historical_mapping_sha256': '0' * 64,
        'historical_mapping_summary': {'matched_channels': len(ids), 'observations': 1},
        'history_metadata_is_current_permission': False,
        'message_bodies_read': False,
        'recorded_at': '2026-10-10T00:00:00Z',
        'rule': 'synthetic-rule',
        'selected_channel_ids': list(ids),
        'slack_team_id': TEAM,
        'source_observed_at': '2026-10-10T00:00:00Z',
        'source_receipt_sha256': '1' * 64,
        'version': 1,
        'workspace_id': WORKSPACE,
    }
    assert set(doc) == gen.SCOPE_RECEIPT_KEYS
    return doc


class ScopeReceiptTests(GenerationTestCase):
    """--scope accepts the plain ID list or the frozen receipt; the form is chosen by exact key names."""

    def use_receipt(self, doc, metadata_scope=None):
        self.fx.pin('scope', doc)
        self.fx.pin_metadata(self.fx.metadata_channels(), scope_sha=metadata_scope)

    def test_receipt_selected_ids_are_read_and_bound_to_metadata(self):
        self.use_receipt(receipt_document(self.fx.scope_ids))
        code, _, _ = run_main(self.fx.argv(self.out))
        self.assertEqual(code, 0)
        self.assertEqual(len(self.read_csv(self.out, 'stage_targets.csv')), COUNT)

    def test_excluded_keys_never_join_the_id_set(self):
        outside = [slack_channel(COUNT + 1), slack_channel(COUNT + 2)]
        self.use_receipt(receipt_document(self.fx.scope_ids,
                                          excluded_nonmember=outside, excluded_archived=outside[:1]))
        code, _, err = run_main(self.fx.argv(self.out))
        self.assertEqual(code, 0, err)
        self.assertEqual(len(self.read_csv(self.out, 'stage_targets.csv')), COUNT)
        for slack_id in outside:
            self.assertNotIn(slack_id, (self.out / 'stage_targets.csv').read_text(encoding='utf-8'))

    def test_both_id_keys_in_one_document_are_rejected(self):
        doc = receipt_document(self.fx.scope_ids)
        doc['slack_channel_ids'] = list(self.fx.scope_ids)
        self.use_receipt(doc)
        self.assert_rejected(self.fx.argv(self.out), 'scope_format_ambiguous')

    def test_unknown_or_partial_scope_shapes_are_rejected(self):
        ids = self.fx.scope_ids
        cases = {
            'plain_list_with_extra_key': {'slack_channel_ids': ids, 'extra': 1},
            'receipt_missing_a_key': {k: v for k, v in receipt_document(ids).items() if k != 'rule'},
            'receipt_with_unknown_key': dict(receipt_document(ids), unexpected=True),
            'bare_selected_ids': {'selected_channel_ids': ids},
        }
        for name, doc in cases.items():
            with self.subTest(case=name):
                self.use_receipt(doc)
                self.assert_rejected(self.fx.argv(self.out), 'scope_fields')
        self.fx.pin('scope', ids)
        self.assert_rejected(self.fx.argv(self.out), 'scope_fields')

    def test_receipt_ids_are_validated_like_the_plain_list(self):
        self.use_receipt(receipt_document([slack_channel(1), slack_channel(1)]))
        self.assert_rejected(self.fx.argv(self.out), 'scope_duplicate')
        self.use_receipt(receipt_document(['X000000001']))
        self.assert_rejected(self.fx.argv(self.out), 'scope_channel_id_invalid')

    def test_receipt_scope_sha_must_match_metadata_binding(self):
        ids = self.fx.scope_ids
        self.use_receipt(receipt_document(ids), metadata_scope='2' * 64)
        self.assert_rejected(self.fx.argv(self.out), 'metadata_scope_sha_mismatch')
        plain_sha = sha(json.dumps({'slack_channel_ids': ids}, sort_keys=True).encode('utf-8'))
        self.use_receipt(receipt_document(ids), metadata_scope=plain_sha)
        self.assert_rejected(self.fx.argv(self.out), 'metadata_scope_sha_mismatch')

    def test_pilot_and_existing_lists_still_accept_only_the_plain_form(self):
        ids = self.fx.scope_ids
        self.use_receipt(receipt_document(ids))
        self.fx.pin('pilot', receipt_document(ids[:1]))
        self.assert_rejected(self.fx.argv(self.out, self.fx.option('--pilot-ids', 'pilot')), 'pilot_fields')
        self.fx.pin('existing', receipt_document(ids[:1]))
        self.assert_rejected(self.fx.argv(self.out, self.fx.option('--existing-ids', 'existing')),
                             'existing_fields')

    def test_metadata_generated_at_and_summary_are_accepted_and_ignored(self):
        doc = {'version': 1, 'scope_sha256': self.fx.files['scope'][1], 'team_id': TEAM,
               'channels': self.fx.metadata_channels(),
               'generated_at': '2026-10-10T00:00:00Z', 'summary': {'requested': COUNT, 'found': COUNT}}
        self.fx.pin('metadata', doc)
        code, _, err = run_main(self.fx.argv(self.out))
        self.assertEqual(code, 0, err)

    def test_metadata_unknown_or_missing_keys_are_rejected(self):
        base = {'version': 1, 'scope_sha256': self.fx.files['scope'][1], 'team_id': TEAM,
                'channels': self.fx.metadata_channels()}
        self.fx.pin('metadata', dict(base, unexpected='x'))
        self.assert_rejected(self.fx.argv(self.out), 'metadata_fields')
        self.fx.pin('metadata', {k: v for k, v in base.items() if k != 'team_id'})
        self.assert_rejected(self.fx.argv(self.out), 'metadata_fields')

    def test_metadata_optional_keys_must_have_their_types(self):
        base = {'version': 1, 'scope_sha256': self.fx.files['scope'][1], 'team_id': TEAM,
                'channels': self.fx.metadata_channels()}
        self.fx.pin('metadata', dict(base, generated_at=5))
        self.assert_rejected(self.fx.argv(self.out), 'metadata_generated_at_invalid')
        self.fx.pin('metadata', dict(base, summary=[]))
        self.assert_rejected(self.fx.argv(self.out), 'metadata_summary_invalid')


class PrivateChannelTests(GenerationTestCase):
    """A private channel uses the same plan, metadata, admission and SQL path as a public one.

    The offline generator cannot read the database switch; the SQL prechecks and the
    database triggers enforce it. These tests cover the offline rules only.
    """
    PRIVATE = (1, 2, 3)

    def mark_private(self, indexes=PRIVATE, bot_member=True, shared=False):
        targets = self.fx.plan_targets()
        for index in indexes:
            targets[index - 1]['channel_kind'] = 'private'
        self.fx.pin_plan(targets)
        channels = self.fx.metadata_channels()
        for index in indexes:
            channels[index - 1]['kind'] = 'private'
            channels[index - 1]['bot_member'] = bot_member
            channels[index - 1]['shared'] = shared
        self.fx.pin_metadata(channels)
        self.fx.pin_admission()

    def admission_argv(self, out):
        return self.fx.argv(out, ['--include-admissions']
                            + self.fx.option('--admission-facts', 'admission'))

    def test_private_targets_stage_with_private_kind_and_admission_kind(self):
        self.mark_private()
        self.assertEqual(run_main(self.admission_argv(self.out))[0], 0)
        channel_rows = self.read_csv(self.out, 'stage_channels.csv')
        self.assertEqual(sum(1 for row in channel_rows if row['kind'] == 'private'), len(self.PRIVATE))
        self.assertEqual(sum(1 for row in channel_rows if row['kind'] == 'public'), COUNT - len(self.PRIVATE))
        self.assertTrue(all(row['archived'] == 'false' and row['collected'] == 'true' for row in channel_rows))
        admissions = self.read_csv(self.out, 'stage_admissions.csv')
        self.assertEqual(len(admissions), COUNT)
        self.assertEqual(sum(1 for row in admissions if row['channel_kind'] == 'private'), len(self.PRIVATE))
        self.assertEqual(sum(1 for row in admissions if row['channel_kind'] == 'public'), COUNT - len(self.PRIVATE))
        self.assertTrue(all(row['ordinary_public'] == 'true' and row['collector_member'] == 'true'
                            for row in admissions))

    def test_public_only_admission_rows_are_all_public_kind(self):
        self.fx.pin_admission()
        self.assertEqual(run_main(self.admission_argv(self.out))[0], 0)
        rows = self.read_csv(self.out, 'stage_admissions.csv')
        self.assertTrue(all(row['channel_kind'] == 'public' for row in rows))
        self.assertEqual(list(rows[0]), [
            'workspace_id', 'channel_id', 'slack_team_id', 'slack_channel_id', 'mapping_evidence_hash',
            'collection_plan_sha256', 'channel_kind', 'ordinary_public', 'collector_member',
            'checked_at', 'fresh_until'])

    def test_private_plan_target_with_public_metadata_is_rejected(self):
        self.mark_private()
        channels = self.fx.metadata_channels()
        for index in self.PRIVATE:
            channels[index - 1]['kind'] = 'public'
        self.fx.pin_metadata(channels)
        self.assert_rejected(self.fx.argv(self.out), 'channel_kind_not_private')

    def test_public_plan_with_private_metadata_stays_rejected(self):
        channels = self.fx.metadata_channels()
        channels[0]['kind'] = 'private'
        self.fx.pin_metadata(channels)
        self.assert_rejected(self.fx.argv(self.out), 'channel_kind_not_public')

    def test_private_channel_must_be_a_bot_member_and_not_shared(self):
        self.mark_private(bot_member=False)
        self.assert_rejected(self.fx.argv(self.out), 'private_channel_not_bot_member')
        self.mark_private(shared=True)
        self.assert_rejected(self.fx.argv(self.out), 'private_channel_not_bot_member')

    def test_explicit_public_kind_in_a_plan_is_not_canonical(self):
        targets = self.fx.plan_targets()
        targets[0]['channel_kind'] = 'public'
        self.fx.pin_plan(targets)
        self.assert_rejected(self.fx.argv(self.out), 'plan_target_kind_invalid')

    def test_sql_checks_policy_kind_and_admission_kind(self):
        self.mark_private()
        self.assertEqual(run_main(self.admission_argv(self.out))[0], 0)
        body = (self.out / 'body.sql').read_text(encoding='utf-8')
        verify = (self.out / 'verify.sql').read_text(encoding='utf-8')
        admissions = (self.out / 'admissions-body.sql').read_text(encoding='utf-8')
        self.assertIn("kind NOT IN ('public', 'private')", body)
        self.assertIn('precheck_private_policy', body)
        self.assertIn('private_channel_policies', body)
        self.assertIn('public.channel_kind_admitted(c.workspace_id, c.kind)', verify)
        self.assertIn('c.kind = a.channel_kind', admissions)
        self.assertIn('channel_kind', admissions)
        self.assertNotIn("c.kind = 'public'", verify)

if __name__ == '__main__':
    unittest.main()
