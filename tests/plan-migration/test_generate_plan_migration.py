"""Synthetic-only tests for scripts/generate_plan_migration.py.

No real Slack, database, channel, UUID or hash values. No psql or database is started.
Fixture directories live under SLACKLOGGER_PLAN_MIGRATION_TEST_ROOT (or the system temp
directory), outside this repository, and are removed afterwards.
Run: python3 -B -m unittest discover -s tests/plan-migration -v
"""
import contextlib
import copy
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import stat
import tempfile
import unittest
import uuid

ROOT = Path(__file__).resolve().parents[2]
GENERATOR = ROOT / 'scripts' / 'generate_plan_migration.py'


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gen = load('generate_plan_migration', GENERATOR)
planlib = gen.planlib
owner = gen.owner

OLD_COUNT = 140
NEW_PRIVATE = 10
WORKSPACE = str(uuid.UUID(int=0xB001))
DATABASE_IDENTITY = str(uuid.UUID(int=0xC001))
TEAM = 'TSYNTHETIC01'
EPOCH = '1789887600.000000'
BOOTSTRAP = '1710918000.000000'
NOW_TEXT = '2026-10-23T03:00:00Z'
CHECKED_TEXT = '2026-10-23T02:55:00Z'
FRESH_TEXT = '2026-10-29T02:55:00Z'
NOW_TS = '1792727400.000000'
EXPORT_MD5 = 'e' * 32
LANE_DEFAULT = dict(gen.LANE_DEFAULT)

# Golden identity: the same fixture as apps/slacklogger/src/public_collector_runtime_tests.rs
# (fixture_count(3), index 1 private, index 2 with a backfill window). Both sides must agree.
GOLDEN_IDENTITY = '7f70fc8347ac170784fe04d510454ef0202d03c524d5da05fa5b54a866bd55bd'


def sha(data):
    return hashlib.sha256(data).hexdigest()


def slack_public(index):
    return f'C{index:08d}'


def slack_private(index):
    return f'C9{index:07d}'


def channel_uuid(index):
    return str(uuid.UUID(int=0x10000 + index))


def private_uuid(index):
    return str(uuid.UUID(int=0x20000 + index))


def mapping_hash(label):
    return sha(label.encode('utf-8'))


def old_plan_doc():
    targets = []
    for index in range(1, OLD_COUNT + 1):
        targets.append({
            'workspace_id': WORKSPACE,
            'channel_id': channel_uuid(index),
            'slack_team_id': TEAM,
            'slack_channel_id': slack_public(index),
            'mapping_evidence_hash': mapping_hash(f'old-{index}'),
        })
    targets.sort(key=lambda t: t['slack_channel_id'])
    return {
        'version': 1,
        'database_identity': DATABASE_IDENTITY,
        'db_logical_hash': planlib.database_logical_hash(DATABASE_IDENTITY),
        'workspace_id': WORKSPACE,
        'slack_team_id': TEAM,
        'targets': targets,
    }


def old_windows_doc(plan_sha):
    targets = []
    for index in range(1, OLD_COUNT + 1):
        backfill = None
        if index == 5:
            backfill = {'oldest': BOOTSTRAP, 'latest': '1791253341.000000'}
        elif index != 3:
            backfill = {'oldest': BOOTSTRAP, 'latest': EPOCH}
        targets.append({
            'channel_id': channel_uuid(index),
            'enabled': True,
            'bootstrap_start': BOOTSTRAP,
            'observation_start': EPOCH if index != 5 else '1791253341.000000',
            'backfill': backfill,
        })
    return {
        'version': 2,
        'plan_sha256': plan_sha,
        'workspace_slug': 'synthetic',
        'interval_seconds': 14400,
        'schedule_epoch': EPOCH,
        'minimum_turn_gap_seconds': 60,
        'continuation_gap_seconds': 900,
        'overlap_seconds': 300,
        'round_interval_seconds': 60,
        'max_turns_per_round': 1,
        'page_requests_per_turn': 1,
        'turn_timeout_seconds': 60,
        'method_minimum_intervals_ms': [3000, 60000, 3000, 3000, 60000, 60000, 3000, 3000],
        'targets': targets,
    }


def fresh_state(plan, windows, identity):
    """A non-trivial old schedule: blocked, complete, pending, failed and idle lanes."""
    ids = [t['channel_id'] for t in gen.sorted_plan_targets(plan)]
    targets = []
    for position, channel_id in enumerate(ids):
        observation = dict(LANE_DEFAULT, next_due=1_790_000_000_000_000 + position)
        backfill = dict(LANE_DEFAULT, next_due=1_790_000_000_000_000 + position)
        if position == 2:
            observation = dict(observation, blocked=True, last_sequence=7)
        if position == 4:
            backfill = dict(backfill, complete=True, last_sequence=9)
        if position == 6:
            observation = dict(observation, continuation=True, cutoff=1_789_887_600_000_000,
                               next_due=1_790_100_000_000_000, last_sequence=40)
        if position == 8:
            observation = dict(observation, failures=2, next_due=1_790_200_000_000_000, last_sequence=3)
        targets.append({'channel_id': channel_id, 'observation': observation, 'backfill': backfill})
    return {
        'version': 1,
        'identity': identity,
        'next_turn': 1_792_000_000_000_000,
        'last_clock': 1_792_700_000_000_000,
        'sequence': 50,
        'targets': targets,
    }


class Fixture:
    def __init__(self, root):
        self.root = Path(root)
        os.chmod(self.root, 0o700)
        self.inputs = {}

    def put(self, name, data):
        path = self.root / name
        path.write_bytes(data)
        os.chmod(path, 0o600)
        self.inputs[name] = (str(path), sha(data))
        return self.inputs[name]

    def out(self, name):
        path = self.root / name
        path.mkdir(mode=0o700)
        return str(path)


def build_fixture(root):
    fx = Fixture(root)
    plan = old_plan_doc()
    plan_bytes = planlib.encode_document(plan)
    plan_sha = sha(plan_bytes)
    windows = old_windows_doc(plan_sha)
    windows_bytes = planlib.encode_document(windows)
    fx.put('old-plan.json', plan_bytes)
    fx.put('old-windows.json', windows_bytes)
    planlib.validate_plan_document(plan)
    gen.window_index(windows)
    planlib.validate_windows_document(windows, plan, plan_sha, gen.parse_ts_micros(NOW_TS))
    identity = gen.schedule_identity(plan, windows)
    state = fresh_state(plan, windows, identity)
    export = {'schedule_sha256': identity, 'source_team_id': TEAM, 'state_json': state, 'state_md5': EXPORT_MD5}
    fx.put('export.json', owner.encode_document(export))
    old_meta = {'version': 1, 'scope_sha256': 'f' * 64, 'team_id': TEAM, 'channels': [
        {'id': slack_public(i), 'name': f'pub-{i}', 'kind': 'public', 'archived': False,
         'bot_member': True, 'shared': False} for i in range(1, OLD_COUNT + 1)]}
    fx.put('old-metadata.json', owner.encode_document(old_meta))
    private_map = {slack_private(i): {'channel_id': private_uuid(i),
                                      'mapping_evidence_hash': mapping_hash(f'private-{i}'),
                                      'channel_kind': 'private'} for i in range(1, NEW_PRIVATE + 1)}
    fx.put('private-map.json', owner.encode_document(private_map))
    private_meta = {'version': 1, 'scope_sha256': 'f' * 64, 'team_id': TEAM, 'channels': [
        {'id': slack_private(i), 'name': f'prv-{i}', 'kind': 'private', 'archived': False,
         'bot_member': True, 'shared': False} for i in range(1, NEW_PRIVATE + 1)]}
    fx.put('private-metadata.json', owner.encode_document(private_meta))
    facts = {'version': 1, 'collection_plan_sha256': None, 'checked_at': CHECKED_TEXT,
             'fresh_until': FRESH_TEXT,
             'channels': {slack_private(i): {'ordinary_public': True, 'collector_member': True}
                          for i in range(1, NEW_PRIVATE + 1)}}
    fx.facts_template = facts
    fx.plan = plan
    fx.plan_sha = plan_sha
    fx.windows = windows
    fx.identity = identity
    fx.state = state
    return fx


class PlanMigrationTests(unittest.TestCase):
    def setUp(self):
        base = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_TEST_ROOT') or None
        self.tmp = tempfile.mkdtemp(prefix='plan-migration-test-', dir=base)
        os.chmod(self.tmp, 0o700)
        self.assertFalse(str(Path(self.tmp).resolve()).startswith(str(ROOT)))

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def fixture(self):
        return build_fixture(self.tmp)

    def new_plan_for(self, fx):
        private = {slack_private(i): {'channel_id': private_uuid(i),
                                      'mapping_evidence_hash': mapping_hash(f'private-{i}')}
                   for i in range(1, NEW_PRIVATE + 1)}
        return gen.build_plan_v2(fx.plan, private), private

    def write_facts(self, fx, plan_sha, name='facts.json'):
        facts = dict(fx.facts_template, collection_plan_sha256=plan_sha)
        return fx.put(name, owner.encode_document(facts))

    def run_forward(self, fx, policy='enable', out_name='out-forward', reuse=False):
        plan_v2, _ = self.new_plan_for(fx)
        plan_v2_sha = sha(planlib.encode_document(plan_v2))
        facts = self.write_facts(fx, plan_v2_sha)
        out_dir = str(fx.root / out_name) if reuse else fx.out(out_name)
        argv = [
            'forward', '--out-dir', out_dir,
            '--old-plan', fx.inputs['old-plan.json'][0], '--old-plan-sha256', fx.inputs['old-plan.json'][1],
            '--old-windows', fx.inputs['old-windows.json'][0], '--old-windows-sha256', fx.inputs['old-windows.json'][1],
            '--old-schedule-export', fx.inputs['export.json'][0],
            '--old-schedule-export-sha256', fx.inputs['export.json'][1],
            '--old-metadata', fx.inputs['old-metadata.json'][0],
            '--old-metadata-sha256', fx.inputs['old-metadata.json'][1],
            '--private-map', fx.inputs['private-map.json'][0],
            '--private-map-sha256', fx.inputs['private-map.json'][1],
            '--private-metadata', fx.inputs['private-metadata.json'][0],
            '--private-metadata-sha256', fx.inputs['private-metadata.json'][1],
            '--private-admission-facts', facts[0], '--private-admission-facts-sha256', facts[1],
            '--private-bootstrap-start', BOOTSTRAP, '--private-observation-start', EPOCH,
            '--private-backfill-oldest', BOOTSTRAP, '--private-backfill-latest', EPOCH,
            '--private-policy', policy, '--checked-at', CHECKED_TEXT, '--now', NOW_TEXT,
            '--now-ts', NOW_TS,
        ]
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(io.StringIO()):
            code = gen.main(argv)
        return code, out.getvalue(), Path(out_dir)

    # --- identity and canonical form ---------------------------------------------------------

    def test_compact_matches_serde_shape(self):
        value = [gen.Pairs([('a', 'x'), ('b', None), ('c', True)]), 3, 'q"z']
        self.assertEqual(gen.compact(value), '[{"a":"x","b":null,"c":true},3,"q\\"z"]')

    def test_golden_identity_matches_the_rust_fixture(self):
        plan, windows = golden_fixture()
        self.assertEqual(gen.schedule_identity(plan, windows), GOLDEN_IDENTITY)

    def test_identity_ignores_enabled_flags_and_input_order(self):
        plan, windows = golden_fixture()
        base = gen.schedule_identity(plan, windows)
        reordered = copy.deepcopy(plan)
        reordered['targets'].reverse()
        windows2 = copy.deepcopy(windows)
        windows2['targets'].reverse()
        for target in windows2['targets']:
            target['enabled'] = not target['enabled']
        self.assertEqual(gen.schedule_identity(reordered, windows2), base)

    def test_identity_changes_with_a_window_or_binding(self):
        plan, windows = golden_fixture()
        base = gen.schedule_identity(plan, windows)
        changed = copy.deepcopy(windows)
        changed['targets'][0]['bootstrap_start'] = '1710918001.000000'
        self.assertNotEqual(gen.schedule_identity(plan, changed), base)
        mapped = copy.deepcopy(plan)
        mapped['targets'][0]['mapping_evidence_hash'] = 'c' * 64
        self.assertNotEqual(gen.schedule_identity(mapped, windows), base)

    def test_private_kind_is_part_of_the_identity(self):
        plan, windows = golden_fixture()
        base = gen.schedule_identity(plan, windows)
        public = copy.deepcopy(plan)
        for target in public['targets']:
            target.pop('channel_kind', None)
        self.assertNotEqual(gen.schedule_identity(public, windows), base)

    # --- carry --------------------------------------------------------------------------------

    def test_carry_keeps_every_lane_record_and_orders_by_schedule_key(self):
        fx = self.fixture()
        plan_v2, windows, _ = self.preserved_pair(fx)
        new_identity = gen.schedule_identity(plan_v2, windows)
        state = gen.carry_state(fx.state, fx.plan, plan_v2, new_identity, fx.identity)
        self.assertEqual(state['identity'], new_identity)
        self.assertEqual(state['sequence'], fx.state['sequence'])
        old_by_id = {r['channel_id']: r for r in fx.state['targets']}
        new_ids = [t['channel_id'] for t in gen.sorted_plan_targets(plan_v2)]
        self.assertEqual([r['channel_id'] for r in state['targets']], new_ids)
        for record in state['targets']:
            if record['channel_id'] in old_by_id:
                self.assertEqual(record, old_by_id[record['channel_id']])
            else:
                self.assertEqual(record['observation'], LANE_DEFAULT)
        blocked = [r for r in state['targets'] if r['observation']['blocked']]
        self.assertEqual(len(blocked), 1, 'the blocked observation lane must stay blocked')
        complete = [r for r in state['targets'] if r['backfill']['complete']]
        self.assertEqual(len(complete), 1, 'a completed backfill must stay complete')

    def test_carry_rejects_a_state_whose_identity_does_not_match(self):
        fx = self.fixture()
        plan_v2, _, _ = self.preserved_pair(fx)
        bad = copy.deepcopy(fx.state)
        bad['identity'] = 'd' * 64
        with self.assertRaises(gen.Rejected):
            gen.carry_state(bad, fx.plan, plan_v2, 'a' * 64, fx.identity)

    def test_validate_state_rejects_cursor_recovery_without_block(self):
        fx = self.fixture()
        state = copy.deepcopy(fx.state)
        state['targets'][0]['observation'] = dict(LANE_DEFAULT, cursor_recovery_held=True, continuation=True,
                                                  cutoff=1, blocked=False)
        ids = [r['channel_id'] for r in state['targets']]
        with self.assertRaises(gen.Rejected):
            gen.validate_state(state, ids, fx.identity)

    def test_backward_carry_drops_only_the_surplus_targets(self):
        fx = self.fixture()
        plan_v2, windows, _ = self.preserved_pair(fx)
        new_identity = gen.schedule_identity(plan_v2, windows)
        forward = gen.carry_state(fx.state, fx.plan, plan_v2, new_identity, fx.identity)
        back = gen.carry_state(forward, plan_v2, fx.plan, fx.identity, new_identity)
        self.assertEqual(back['targets'], fx.state['targets'])

    # --- preservation -------------------------------------------------------------------------

    def preserved_pair(self, fx):
        plan_v2, private = self.new_plan_for(fx)
        plan_sha = sha(planlib.encode_document(plan_v2))
        windows = gen.build_windows_v8(fx.windows, plan_v2, plan_sha, private,
                                       {'bootstrap_start': BOOTSTRAP, 'observation_start': EPOCH,
                                        'backfill': {'oldest': BOOTSTRAP, 'latest': EPOCH}},
                                       gen.parse_ts_micros(NOW_TS))
        ids = {private[s]['channel_id'] for s in private}
        return plan_v2, windows, ids

    def test_preservation_passes_for_the_generated_pair(self):
        fx = self.fixture()
        plan_v2, windows, ids = self.preserved_pair(fx)
        private_window = {'bootstrap_start': BOOTSTRAP, 'observation_start': EPOCH,
                          'backfill': {'oldest': BOOTSTRAP, 'latest': EPOCH}}
        result = gen.check_preservation(fx.plan, fx.windows, plan_v2, windows, ids, private_window)
        self.assertEqual(result, {'existing': OLD_COUNT, 'added': NEW_PRIVATE})

    def test_preservation_rejects_a_changed_existing_window(self):
        fx = self.fixture()
        plan_v2, windows, ids = self.preserved_pair(fx)
        windows['targets'][7]['observation_start'] = '1791253342.000000'
        private_window = {'bootstrap_start': BOOTSTRAP, 'observation_start': EPOCH,
                          'backfill': {'oldest': BOOTSTRAP, 'latest': EPOCH}}
        with self.assertRaises(gen.Rejected):
            gen.check_preservation(fx.plan, fx.windows, plan_v2, windows, ids, private_window)

    def test_preservation_rejects_a_changed_existing_enabled_flag(self):
        fx = self.fixture()
        plan_v2, windows, ids = self.preserved_pair(fx)
        windows['targets'][0]['enabled'] = False
        private_window = {'bootstrap_start': BOOTSTRAP, 'observation_start': EPOCH,
                          'backfill': {'oldest': BOOTSTRAP, 'latest': EPOCH}}
        with self.assertRaises(gen.Rejected):
            gen.check_preservation(fx.plan, fx.windows, plan_v2, windows, ids, private_window)

    def test_preservation_rejects_a_common_setting_change(self):
        fx = self.fixture()
        plan_v2, windows, ids = self.preserved_pair(fx)
        windows['minimum_turn_gap_seconds'] = 61
        private_window = {'bootstrap_start': BOOTSTRAP, 'observation_start': EPOCH,
                          'backfill': {'oldest': BOOTSTRAP, 'latest': EPOCH}}
        with self.assertRaises(gen.Rejected):
            gen.check_preservation(fx.plan, fx.windows, plan_v2, windows, ids, private_window)

    def test_preservation_rejects_a_private_target_that_is_not_staged(self):
        fx = self.fixture()
        plan_v2, windows, ids = self.preserved_pair(fx)
        for window in windows['targets']:
            if window['channel_id'] in ids:
                window['enabled'] = True
        private_window = {'bootstrap_start': BOOTSTRAP, 'observation_start': EPOCH,
                          'backfill': {'oldest': BOOTSTRAP, 'latest': EPOCH}}
        with self.assertRaises(gen.Rejected):
            gen.check_preservation(fx.plan, fx.windows, plan_v2, windows, ids, private_window)

    def test_preservation_rejects_a_rebound_existing_channel(self):
        fx = self.fixture()
        plan_v2, windows, ids = self.preserved_pair(fx)
        plan_v2['targets'][0]['mapping_evidence_hash'] = 'c' * 64
        private_window = {'bootstrap_start': BOOTSTRAP, 'observation_start': EPOCH,
                          'backfill': {'oldest': BOOTSTRAP, 'latest': EPOCH}}
        with self.assertRaises(gen.Rejected):
            gen.check_preservation(fx.plan, fx.windows, plan_v2, windows, ids, private_window)

    # --- admission facts ----------------------------------------------------------------------

    def test_admission_facts_must_name_the_new_plan_and_be_fresh_and_ordinary(self):
        fx = self.fixture()
        checked = gen.owner.parse_utc(CHECKED_TEXT, 'x')
        now = gen.owner.parse_utc(NOW_TEXT, 'x')
        ids = [slack_private(i) for i in range(1, NEW_PRIVATE + 1)]
        good = owner.encode_document(dict(fx.facts_template, collection_plan_sha256='a' * 64))
        self.assertIsNotNone(gen.parse_private_admission_facts(good, 'a' * 64, checked, now, ids))
        with self.assertRaises(gen.Rejected):
            gen.parse_private_admission_facts(good, 'b' * 64, checked, now, ids)
        long = dict(fx.facts_template, collection_plan_sha256='a' * 64, fresh_until='2026-11-30T00:00:00Z')
        with self.assertRaises(gen.Rejected):
            gen.parse_private_admission_facts(owner.encode_document(long), 'a' * 64, checked, now, ids)
        flag = copy.deepcopy(fx.facts_template)
        flag['collection_plan_sha256'] = 'a' * 64
        flag['channels'][ids[0]]['collector_member'] = False
        with self.assertRaises(gen.Rejected):
            gen.parse_private_admission_facts(owner.encode_document(flag), 'a' * 64, checked, now, ids)

    # --- end to end (synthetic, no database) --------------------------------------------------

    def test_forward_writes_the_fixed_file_set_with_mode_0600(self):
        fx = self.fixture()
        code, stdout, out = self.run_forward(fx)
        self.assertEqual(code, 0, stdout)
        for name in ('cutover-dry.sql', 'cutover-apply.sql', 'pm-params.csv', 'pm-rebind.csv',
                     'pm-schedule-state.csv', 'pm-admissions.csv', 'stage_channels.csv', 'body.sql',
                     'verify.sql', 'public-collection-plan-v2.json', 'public-collector-windows-v8.json',
                     'plan-migration-receipt.safe.json'):
            path = out / name
            self.assertTrue(path.exists(), name)
            self.assertEqual(stat.S_IMODE(os.stat(path).st_mode), 0o600, name)

    def test_forward_stdout_has_counts_only(self):
        fx = self.fixture()
        code, stdout, _ = self.run_forward(fx)
        self.assertEqual(code, 0)
        self.assertNotIn(WORKSPACE, stdout)
        self.assertNotIn(slack_public(1), stdout)
        self.assertNotIn(slack_private(1), stdout)
        self.assertNotIn('channel', stdout.lower())
        self.assertNotIn(TEAM, stdout)
        counts = json.loads(stdout)
        self.assertEqual(counts['counts']['existing_targets'], OLD_COUNT)
        self.assertEqual(counts['counts']['staged_private_targets'], NEW_PRIVATE)

    def test_forward_receipt_and_params_carry_no_identifiers(self):
        fx = self.fixture()
        code, _, out = self.run_forward(fx)
        self.assertEqual(code, 0)
        receipt = (out / 'plan-migration-receipt.safe.json').read_text()
        for needle in (WORKSPACE, TEAM, slack_public(1), slack_private(1), channel_uuid(1), private_uuid(1)):
            self.assertNotIn(needle, receipt)
        doc = json.loads(receipt)
        self.assertTrue(doc['facts']['old_identity_replica_matches_export'])
        self.assertFalse(doc['facts']['staged_private_windows_enabled'])

    def test_forward_cutover_order_is_one_transaction_with_the_trigger_inside(self):
        fx = self.fixture()
        code, _, out = self.run_forward(fx)
        self.assertEqual(code, 0)
        dry = (out / 'cutover-dry.sql').read_text()
        apply = (out / 'cutover-apply.sql').read_text()
        self.assertEqual(dry.count('BEGIN;'), 1)
        self.assertIn('ROLLBACK;', dry)
        self.assertIn('COMMIT;', apply)
        names = ['\\i pm-prelude.sql', '\\i pm-precheck.sql', '\\i pm-policy.sql', '\\i body.sql',
                 '\\i verify.sql', '\\i pm-rebind.sql', '\\i pm-admissions.sql', '\\i pm-schedule.sql',
                 '\\i pm-final.sql']
        positions = [apply.index(name) for name in names]
        self.assertEqual(positions, sorted(positions))
        rebind = (out / 'pm-rebind.sql').read_text()
        self.assertLess(rebind.index('DISABLE TRIGGER'), rebind.index('UPDATE public.public_collection_target_admissions'))
        self.assertLess(rebind.index('UPDATE public.public_collection_target_admissions'),
                        rebind.index('ENABLE TRIGGER'))
        self.assertIn("RAISE EXCEPTION 'pm_rebind_trigger_not_restored'", rebind)

    def test_forward_refuses_an_export_that_does_not_match_the_old_inputs(self):
        fx = self.fixture()
        bad = {'schedule_sha256': 'f' * 64, 'source_team_id': TEAM, 'state_json': fx.state, 'state_md5': EXPORT_MD5}
        fx.put('bad-export.json', owner.encode_document(bad))
        plan_v2, _ = self.new_plan_for(fx)
        facts = self.write_facts(fx, sha(planlib.encode_document(plan_v2)))
        out_dir = fx.out('out-bad')
        argv = ['forward', '--out-dir', out_dir,
                '--old-plan', fx.inputs['old-plan.json'][0], '--old-plan-sha256', fx.inputs['old-plan.json'][1],
                '--old-windows', fx.inputs['old-windows.json'][0],
                '--old-windows-sha256', fx.inputs['old-windows.json'][1],
                '--old-schedule-export', fx.inputs['bad-export.json'][0],
                '--old-schedule-export-sha256', fx.inputs['bad-export.json'][1],
                '--old-metadata', fx.inputs['old-metadata.json'][0],
                '--old-metadata-sha256', fx.inputs['old-metadata.json'][1],
                '--private-map', fx.inputs['private-map.json'][0],
                '--private-map-sha256', fx.inputs['private-map.json'][1],
                '--private-metadata', fx.inputs['private-metadata.json'][0],
                '--private-metadata-sha256', fx.inputs['private-metadata.json'][1],
                '--private-admission-facts', facts[0], '--private-admission-facts-sha256', facts[1],
                '--private-bootstrap-start', BOOTSTRAP, '--private-observation-start', EPOCH,
                '--private-backfill-oldest', BOOTSTRAP, '--private-backfill-latest', EPOCH,
                '--private-policy', 'enable', '--checked-at', CHECKED_TEXT, '--now', NOW_TEXT,
                '--now-ts', NOW_TS]
        with contextlib.redirect_stderr(io.StringIO()) as err:
            self.assertEqual(gen.main(argv), 2)
        self.assertIn('replica_identity_mismatch_with_export', err.getvalue())

    def test_forward_refuses_to_overwrite_an_existing_output(self):
        fx = self.fixture()
        code, _, out = self.run_forward(fx)
        self.assertEqual(code, 0)
        code2, stdout2, _ = self.run_forward(fx, out_name='out-forward', reuse=True)
        self.assertEqual(code2, 2)
        self.assertNotIn(WORKSPACE, stdout2)

    def test_backward_writes_rollback_files_from_the_forward_result(self):
        fx = self.fixture()
        code, _, out = self.run_forward(fx)
        self.assertEqual(code, 0)
        plan_v2 = out / 'public-collection-plan-v2.json'
        windows_v8 = out / 'public-collector-windows-v8.json'
        plan_v2_bytes = plan_v2.read_bytes()
        windows_v8_bytes = windows_v8.read_bytes()
        plan_v2_sha = sha(plan_v2_bytes)
        windows_v8_sha = sha(windows_v8_bytes)
        identity_v2 = gen.schedule_identity(json.loads(plan_v2_bytes), json.loads(windows_v8_bytes))
        import csv as csvlib
        with open(out / 'pm-schedule-state.csv', newline='') as handle:
            new_state = json.loads(list(csvlib.DictReader(handle))[0]['state_json'])
        export_v2 = {'schedule_sha256': identity_v2, 'source_team_id': TEAM, 'state_json': new_state,
                     'state_md5': EXPORT_MD5}
        export_v2_path = fx.put('export-v2.json', owner.encode_document(export_v2))
        plan_v2_path = fx.put('plan-v2-copy.json', plan_v2_bytes)
        windows_v8_path = fx.put('windows-v8-copy.json', windows_v8_bytes)
        target_windows_path = fx.inputs['old-windows.json']
        target_plan_path = fx.inputs['old-plan.json']
        back_out = fx.out('out-backward')
        argv = ['backward', '--out-dir', back_out,
                '--current-plan', plan_v2_path[0], '--current-plan-sha256', plan_v2_sha,
                '--current-windows', windows_v8_path[0], '--current-windows-sha256', windows_v8_sha,
                '--current-schedule-export', export_v2_path[0],
                '--current-schedule-export-sha256', export_v2_path[1],
                '--target-plan', target_plan_path[0], '--target-plan-sha256', target_plan_path[1],
                '--target-windows', target_windows_path[0], '--target-windows-sha256', target_windows_path[1],
                '--retire-private-policy', 'disable', '--now-ts', NOW_TS]
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(gen.main(argv), 0)
        dry = (Path(back_out) / 'rollback-dry.sql').read_text()
        self.assertIn('ROLLBACK;', dry)
        self.assertIn('\\i pm-schedule.sql', dry)
        self.assertNotIn('pm-admissions.sql', dry)
        params = (Path(back_out) / 'pm-params.csv').read_text()
        self.assertIn('expected_private_after,0', params)
        self.assertIn('policy_mode,disable', params)

    def test_identity_command_prints_only_the_hash(self):
        fx = self.fixture()
        argv = ['identity', '--plan', fx.inputs['old-plan.json'][0],
                '--plan-sha256', fx.inputs['old-plan.json'][1],
                '--windows', fx.inputs['old-windows.json'][0],
                '--windows-sha256', fx.inputs['old-windows.json'][1], '--now-ts', NOW_TS]
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            self.assertEqual(gen.main(argv), 0)
        doc = json.loads(out.getvalue())
        self.assertEqual(doc['schedule_identity_sha256'], fx.identity)
        self.assertTrue(doc['validated'])
        self.assertNotIn(slack_public(1), out.getvalue())


class StaticCheckTests(unittest.TestCase):
    def test_every_generated_template_passes_its_allowlist(self):
        for name, text in gen.SQL_FILES.items():
            self.assertEqual(gen.static_check(text, gen.ALLOWED_STATEMENTS[name]), [], name)

    def test_a_delete_of_admissions_is_rejected_in_any_file(self):
        text = gen.REBIND_SQL + '\nDELETE FROM public.public_collection_target_admissions WHERE true;\n'
        self.assertIn('statement_not_allowed', gen.static_check(text, gen.ALLOWED_STATEMENTS['pm-rebind.sql']))

    def test_disabling_another_trigger_is_rejected(self):
        text = ('ALTER TABLE public.public_collection_target_admissions DISABLE TRIGGER '
                'public_collection_target_admission_guard;\n'
                'ALTER TABLE public.public_collection_target_admissions DISABLE TRIGGER other_trigger;\n')
        self.assertIn('alter_not_allowed', gen.static_check(text, gen.ALLOWED_STATEMENTS['pm-rebind.sql']))

    def test_alter_of_a_different_table_is_rejected(self):
        text = 'ALTER TABLE public.channels DISABLE TRIGGER private_channel_kind_guard;\n'
        self.assertIn('alter_not_allowed', gen.static_check(text, gen.ALLOWED_STATEMENTS['pm-rebind.sql']))

    def test_literal_identifiers_and_grants_are_rejected(self):
        allowed = gen.ALLOWED_STATEMENTS['pm-final.sql']
        self.assertIn('literal_identifier', gen.static_check(
            "SELECT 1 WHERE 'C0000000123' = 'x';", allowed))
        self.assertIn('literal_identifier', gen.static_check(
            "SELECT 1 WHERE x = '" + channel_uuid(1) + "';", allowed))
        self.assertIn('deny_keyword', gen.static_check('GRANT SELECT ON channels TO slacklogger_app;', allowed))

    def test_insert_into_schedule_is_only_allowed_in_the_schedule_file(self):
        text = gen.SCHEDULE_SQL
        self.assertEqual(gen.static_check(text, gen.ALLOWED_STATEMENTS['pm-schedule.sql']), [])
        self.assertIn('statement_not_allowed', gen.static_check(text, gen.ALLOWED_STATEMENTS['pm-admissions.sql']))

    def test_on_conflict_do_update_is_not_an_update_statement(self):
        text = ("INSERT INTO private_channel_policies (workspace_id, enabled) VALUES (x, true) "
                "ON CONFLICT (workspace_id) DO UPDATE SET enabled = true;")
        self.assertEqual(gen.static_check(text, gen.ALLOWED_STATEMENTS['pm-policy.sql']), [])


class PreservationDeclarationTests(unittest.TestCase):
    def test_common_window_keys_are_the_documented_set(self):
        self.assertEqual(set(gen.WINDOW_COMMON_KEYS), {
            'version', 'workspace_slug', 'interval_seconds', 'schedule_epoch', 'minimum_turn_gap_seconds',
            'continuation_gap_seconds', 'overlap_seconds', 'round_interval_seconds', 'max_turns_per_round',
            'page_requests_per_turn', 'turn_timeout_seconds', 'method_minimum_intervals_ms'})


def golden_fixture():
    """The fixture of public_collector_runtime_tests.rs (fixture_count(3) with one private target and one
    backfill window). Built directly, so the identity test does not depend on the other fixture helpers."""
    workspace = str(uuid.UUID(int=1))
    database = str(uuid.UUID(int=2))
    plan = {
        'version': 1,
        'database_identity': database,
        'db_logical_hash': planlib.database_logical_hash(database),
        'workspace_id': workspace,
        'slack_team_id': 'T00000001',
        'targets': [],
    }
    for index in range(3):
        target = {
            'workspace_id': workspace,
            'channel_id': str(uuid.UUID(int=3 + index)),
            'slack_team_id': 'T00000001',
            'slack_channel_id': f'C{index + 1:08d}',
            'mapping_evidence_hash': 'b' * 64,
        }
        if index == 1:
            target['channel_kind'] = 'private'
        plan['targets'].append(target)
    start = '1699986200.000000'
    now = '1700000600.000000'
    windows = {
        'version': 2,
        'plan_sha256': 'e' * 64,
        'workspace_slug': 'synthetic',
        'interval_seconds': 14400,
        'schedule_epoch': start,
        'minimum_turn_gap_seconds': 60,
        'continuation_gap_seconds': 120,
        'overlap_seconds': 600,
        'round_interval_seconds': 60,
        'max_turns_per_round': 1,
        'page_requests_per_turn': 1,
        'turn_timeout_seconds': 30,
        'method_minimum_intervals_ms': [1000] * 8,
        'targets': [],
    }
    for index in range(3):
        backfill = {'oldest': start, 'latest': now} if index == 2 else None
        windows['targets'].append({
            'channel_id': str(uuid.UUID(int=3 + index)),
            'enabled': True,
            'bootstrap_start': start,
            'observation_start': start,
            'backfill': backfill,
        })
    return plan, windows


if __name__ == '__main__':
    unittest.main()
