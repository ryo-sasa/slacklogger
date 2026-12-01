"""Unit tests for scripts/generate_target_addition_migration.py (synthetic data, no database).

Run: python3 -B -m unittest discover -s tests/plan-migration -v
"""
import hashlib
import importlib.util
import json
from pathlib import Path
import unittest
import uuid

ROOT = Path(__file__).resolve().parents[2]


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


TG = _load('generate_target_addition_migration', ROOT / 'scripts' / 'generate_target_addition_migration.py')
gpm = TG.gpm
planlib = TG.planlib
owner = TG.owner
UNIT = _load('test_generate_plan_migration', Path(__file__).with_name('test_generate_plan_migration.py'))

WORKSPACE = str(uuid.UUID(int=0xB002))
DATABASE_IDENTITY = str(uuid.UUID(int=0xC002))
TEAM = 'TSYNTHETIC02'
EPOCH = '1789887600.000000'
BOOTSTRAP = '1710918000.000000'
NOW_TS = '1792727400.000000'
METHODS = [3000, 60000, 3000, 3000, 60000, 60000, 3000, 3000]


def sha(data):
    return hashlib.sha256(data).hexdigest()


def cuid(number):
    return str(uuid.UUID(int=0x30000 + number))


def mapping(label):
    return sha(label.encode('utf-8'))


def make_plan(entries):
    """entries: [(slack_id, channel_uuid, kind)] -> validated plan document."""
    targets = []
    for slack_id, channel_id, kind in entries:
        target = {'workspace_id': WORKSPACE, 'channel_id': channel_id, 'slack_team_id': TEAM,
                  'slack_channel_id': slack_id, 'mapping_evidence_hash': mapping(slack_id)}
        if kind == 'private':
            target['channel_kind'] = 'private'
        targets.append(target)
    targets.sort(key=lambda t: t['slack_channel_id'])
    plan = {'version': 1, 'database_identity': DATABASE_IDENTITY,
            'db_logical_hash': planlib.database_logical_hash(DATABASE_IDENTITY), 'workspace_id': WORKSPACE,
            'slack_team_id': TEAM, 'targets': targets}
    planlib.validate_plan_document(plan)
    return plan


def make_windows(plan, plan_sha, enabled=True):
    targets = [{'channel_id': t['channel_id'], 'enabled': enabled, 'bootstrap_start': BOOTSTRAP,
                'observation_start': EPOCH, 'backfill': {'oldest': BOOTSTRAP, 'latest': EPOCH}}
               for t in plan['targets']]
    windows = {'version': 2, 'plan_sha256': plan_sha, 'workspace_slug': 'synthetic-add',
               'interval_seconds': 14400, 'schedule_epoch': EPOCH, 'minimum_turn_gap_seconds': 60,
               'continuation_gap_seconds': 900, 'overlap_seconds': 300, 'round_interval_seconds': 60,
               'max_turns_per_round': 1, 'page_requests_per_turn': 1, 'turn_timeout_seconds': 60,
               'method_minimum_intervals_ms': list(METHODS), 'targets': targets}
    planlib.validate_windows_document(windows, plan, plan_sha, gpm.parse_ts_micros(NOW_TS))
    return windows


OLD_ENTRIES = [
    ('C100000001', cuid(1), 'public'), ('C100000002', cuid(2), 'public'),
    ('C100000003', cuid(3), 'public'), ('C100000004', cuid(4), 'public'),
    ('C900000001', cuid(11), 'private'), ('C900000002', cuid(12), 'private'),
]
ADD_MAP = {
    'C200000001': {'channel_id': cuid(21), 'mapping_evidence_hash': mapping('add-1'), 'channel_kind': 'public'},
    'C200000002': {'channel_id': cuid(22), 'mapping_evidence_hash': mapping('add-2'), 'channel_kind': 'public'},
    'C800000001': {'channel_id': cuid(31), 'mapping_evidence_hash': mapping('add-3'), 'channel_kind': 'private'},
}
WINDOW = {'bootstrap_start': BOOTSTRAP, 'observation_start': EPOCH,
          'backfill': {'oldest': BOOTSTRAP, 'latest': EPOCH}}


def add_metadata_doc(additions):
    return {'version': 1, 'channels': [
        {'id': sid, 'name': f'add-{n}', 'kind': entry['channel_kind'], 'archived': False,
         'bot_member': True, 'shared': False}
        for n, (sid, entry) in enumerate(sorted(additions.items()), 1)]}


def old_metadata_doc(plan):
    return {'version': 1, 'channels': [
        {'id': t['slack_channel_id'], 'name': f'old-{n}', 'kind': TG.target_kind(t), 'archived': False,
         'bot_member': True, 'shared': False}
        for n, t in enumerate(plan['targets'], 1)]}


class PureTests(unittest.TestCase):
    def setUp(self):
        self.old_plan = make_plan(OLD_ENTRIES)
        self.old_sha = sha(planlib.encode_document(self.old_plan))
        self.old_windows = make_windows(self.old_plan, self.old_sha)
        self.additions = TG.parse_additions(ADD_MAP)
        self.new_plan = TG.build_plan(self.old_plan, self.additions)
        self.new_plan_sha = sha(planlib.encode_document(self.new_plan))
        self.now_micros = gpm.parse_ts_micros(NOW_TS)

    def new_windows(self, enabled=False):
        return TG.build_windows(self.old_windows, self.new_plan, self.new_plan_sha, self.additions, WINDOW,
                                enabled, self.now_micros)

    def test_counts_for_public_and_private_additions(self):
        windows = self.new_windows()
        counts = TG.check_additions(self.old_plan, self.old_windows, self.new_plan, windows,
                                    self.additions, WINDOW, False)
        self.assertEqual(counts, {'existing': 6, 'added': 3, 'added_public': 2, 'added_private': 1})

    def test_added_windows_follow_the_enabled_flag(self):
        staged = self.new_windows(enabled=False)
        enabled = self.new_windows(enabled=True)
        staged_flags = [w['enabled'] for w in staged['targets'][-3:]]
        enabled_flags = [w['enabled'] for w in enabled['targets'][-3:]]
        self.assertEqual(staged_flags, [False, False, False])
        self.assertEqual(enabled_flags, [True, True, True])
        self.assertTrue(all(w['enabled'] for w in enabled['targets'][:6]))

    def test_added_kind_mismatch_in_plan_is_rejected(self):
        bad = json.loads(json.dumps(self.new_plan))
        for target in bad['targets']:
            if target['channel_id'] == cuid(31):
                target.pop('channel_kind')
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.check_additions(self.old_plan, self.old_windows, bad, self.new_windows(), self.additions, WINDOW,
                               False)
        self.assertEqual(str(ctx.exception), 'plan_added_kind_mismatch')

    def test_changed_existing_binding_is_rejected(self):
        bad = json.loads(json.dumps(self.new_plan))
        for target in bad['targets']:
            if target['channel_id'] == cuid(1):
                target['mapping_evidence_hash'] = mapping('changed')
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.check_additions(self.old_plan, self.old_windows, bad, self.new_windows(), self.additions, WINDOW,
                               False)
        self.assertEqual(str(ctx.exception), 'plan_existing_binding_changed')

    def test_changed_existing_window_is_rejected(self):
        windows = self.new_windows()
        for window in windows['targets']:
            if window['channel_id'] == cuid(2):
                window['observation_start'] = BOOTSTRAP
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.check_additions(self.old_plan, self.old_windows, self.new_plan, windows, self.additions, WINDOW,
                               False)
        self.assertEqual(str(ctx.exception), 'windows_existing_changed')

    def test_changed_common_key_is_rejected(self):
        windows = self.new_windows()
        windows['minimum_turn_gap_seconds'] = 30
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.check_additions(self.old_plan, self.old_windows, self.new_plan, windows, self.additions, WINDOW,
                               False)
        self.assertEqual(str(ctx.exception), 'windows_common_changed')

    def test_added_window_values_must_match_the_arguments(self):
        windows = self.new_windows()
        windows['targets'][-1]['bootstrap_start'] = EPOCH
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.check_additions(self.old_plan, self.old_windows, self.new_plan, windows, self.additions, WINDOW,
                               False)
        self.assertEqual(str(ctx.exception), 'windows_added_mismatch')

    def test_metadata_kind_must_match_the_map(self):
        old_meta = owner.encode_document(old_metadata_doc(self.old_plan))
        add_doc = add_metadata_doc(self.additions)
        add_doc['channels'][-1]['kind'] = 'public'
        scope_sha = sha(b'scope')
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.build_metadata(self.old_plan, old_meta, self.additions, owner.encode_document(add_doc), TEAM,
                              scope_sha)
        self.assertEqual(str(ctx.exception), 'metadata_additions_kind')

    def test_metadata_for_existing_must_cover_the_plan(self):
        doc = old_metadata_doc(self.old_plan)
        doc['channels'][0]['kind'] = 'private'
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.build_metadata(self.old_plan, owner.encode_document(doc), self.additions,
                              owner.encode_document(add_metadata_doc(self.additions)), TEAM, sha(b's'))
        self.assertEqual(str(ctx.exception), 'metadata_existing_kind')

    def test_metadata_is_complete_and_sorted(self):
        data = TG.build_metadata(self.old_plan, owner.encode_document(old_metadata_doc(self.old_plan)),
                                 self.additions, owner.encode_document(add_metadata_doc(self.additions)),
                                 TEAM, sha(b's'))
        doc = owner.parse_json(data)
        ids = [e['id'] for e in doc['channels']]
        self.assertEqual(len(ids), 9)
        self.assertEqual(ids, sorted(ids))

    def test_directory_settings_are_extended(self):
        raw = json.dumps({'version': 2, 'scope': {'workspace_id': WORKSPACE, 'team_id': TEAM},
                          'targets': [{'workspace_id': WORKSPACE, 'team_id': TEAM, 'channel_id': t['channel_id'],
                                       'channel_slack_id': t['slack_channel_id']}
                                      for t in self.old_plan['targets']],
                          'interval_seconds': 21600, 'freshness_seconds': 345600}).encode('utf-8')
        old_ids = {t['channel_id'] for t in self.old_plan['targets']}
        out = owner.parse_json(TG.extend_settings(raw, 'targets', self.new_plan, self.additions, old_ids,
                                                  'directory'))
        self.assertEqual(len(out['targets']), 9)
        self.assertEqual(out['scope'], {'workspace_id': WORKSPACE, 'team_id': TEAM})

    def test_directory_scope_mismatch_is_rejected(self):
        raw = json.dumps({'version': 2, 'scope': {'workspace_id': str(uuid.UUID(int=1)), 'team_id': TEAM},
                          'targets': []}).encode('utf-8')
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.extend_settings(raw, 'targets', self.new_plan, self.additions, set(), 'directory')
        self.assertEqual(str(ctx.exception), 'directory_scope_mismatch')

    def test_membership_targets_must_equal_the_plan(self):
        raw = json.dumps({'version': 2, 'directory_scopes': [
            {'workspace_id': WORKSPACE, 'team_id': TEAM, 'channel_id': cuid(1), 'channel_slack_id': 'C100000001'}]
        }).encode('utf-8')
        old_ids = {t['channel_id'] for t in self.old_plan['targets']}
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.extend_settings(raw, 'directory_scopes', self.new_plan, self.additions, old_ids, 'membership')
        self.assertEqual(str(ctx.exception), 'membership_targets_not_plan')

    def test_overlapping_additions_are_rejected_by_the_plan_builder(self):
        overlap = dict(self.additions)
        overlap['C100000001'] = {'channel_id': cuid(99), 'mapping_evidence_hash': mapping('x'),
                                 'channel_kind': 'public'}
        with self.assertRaises(Exception):
            plan = TG.build_plan(self.old_plan, overlap)
            planlib.validate_plan_document(plan)

    def test_additions_map_shape_is_checked(self):
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.parse_additions({'C200000009': {'channel_id': cuid(9), 'mapping_evidence_hash': mapping('a'),
                                               'channel_kind': 'archived'}})
        self.assertEqual(str(ctx.exception), 'additions_kind_invalid')
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.parse_additions({'C200000009': {'channel_id': cuid(9), 'mapping_evidence_hash': 'ABC',
                                               'channel_kind': 'public'}})
        self.assertEqual(str(ctx.exception), 'additions_hash_invalid')

    def test_admission_rows_carry_the_kind_per_row(self):
        rows = TG.admission_rows(self.additions, WORKSPACE, TEAM, self.new_plan_sha, '2026-11-04T00:00:00Z',
                                 '2026-11-10T00:00:00Z')
        kinds = [row[6] for row in rows]
        self.assertEqual(kinds, ['public', 'public', 'private'])
        self.assertTrue(all(row[7] == 'true' and row[8] == 'true' for row in rows))

    def test_static_checks_pass_for_every_template(self):
        for name in TG.FORWARD_ORDER:
            if name in TG.SQL_FILES:
                self.assertEqual(gpm.static_check(TG.SQL_FILES[name], TG.ALLOWED_STATEMENTS[name]), [], name)
        for name in TG.BACKWARD_ORDER:
            if name in TG.SQL_FILES:
                self.assertEqual(gpm.static_check(TG.SQL_FILES[name], TG.ALLOWED_STATEMENTS[name]), [], name)

    def test_static_check_rejects_unlisted_statements(self):
        codes = gpm.static_check('UPDATE public.channels SET kind = 1;', TG.ALLOWED_STATEMENTS['pm-enable.sql'])
        self.assertIn('statement_not_allowed', codes)
        codes = gpm.static_check('DROP TABLE public.channels;', TG.ALLOWED_STATEMENTS['pm-final.sql'])
        self.assertIn('deny_keyword', codes)

    def test_enable_and_disable_touch_only_collection_targets(self):
        self.assertEqual(gpm.static_check(TG.ENABLE_SQL, TG.ALLOWED_STATEMENTS['pm-enable.sql']), [])
        self.assertEqual(gpm.static_check(TG.DISABLE_SQL, TG.ALLOWED_STATEMENTS['pm-disable.sql']), [])
        self.assertIn('statement_not_allowed',
                      gpm.static_check(TG.DISABLE_SQL, TG.ALLOWED_STATEMENTS['pm-admissions.sql']))

    def test_prelude_reads_the_added_admission_count(self):
        self.assertIn("'expected_added_admissions'", TG.PRELUDE_SQL)
        self.assertIn('AS policy_mode;', TG.PRELUDE_SQL)

    def test_label_is_restricted(self):
        self.assertEqual(TG._label('v3-public'), 'v3-public')
        with self.assertRaises(gpm.Rejected):
            TG._label('Bad_Label')


class AllocateTests(unittest.TestCase):
    def setUp(self):
        self.plan = make_plan(OLD_ENTRIES)

    def entries(self, rows):
        return {'channels': rows}

    def test_allocates_fresh_uuids_that_the_map_parser_accepts(self):
        rows = [{'slack_channel_id': 'C200000001', 'channel_kind': 'public', 'mapping_evidence_hash': mapping('a1')},
                {'slack_channel_id': 'C800000001', 'channel_kind': 'private', 'mapping_evidence_hash': mapping('a2')}]
        result = TG.allocate_entries(self.entries(rows), self.plan)
        self.assertEqual(set(result), {'C200000001', 'C800000001'})
        self.assertEqual(len({v['channel_id'] for v in result.values()}), 2)
        existing = {t['channel_id'] for t in self.plan['targets']}
        self.assertTrue(all(v['channel_id'] not in existing for v in result.values()))
        parsed = TG.parse_additions(result)
        self.assertEqual(parsed['C800000001']['channel_kind'], 'private')

    def test_overlap_with_the_plan_is_rejected(self):
        rows = [{'slack_channel_id': 'C100000001', 'channel_kind': 'public', 'mapping_evidence_hash': mapping('x')}]
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.allocate_entries(self.entries(rows), self.plan)
        self.assertEqual(str(ctx.exception), 'allocate_duplicate_or_existing')

    def test_duplicate_hash_is_rejected(self):
        rows = [{'slack_channel_id': 'C200000001', 'channel_kind': 'public', 'mapping_evidence_hash': mapping('d')},
                {'slack_channel_id': 'C200000002', 'channel_kind': 'public', 'mapping_evidence_hash': mapping('d')}]
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.allocate_entries(self.entries(rows), self.plan)
        self.assertEqual(str(ctx.exception), 'allocate_hash_invalid')

    def test_bad_slack_id_and_kind_are_rejected(self):
        rows = [{'slack_channel_id': 'G200000001', 'channel_kind': 'public', 'mapping_evidence_hash': mapping('g')}]
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.allocate_entries(self.entries(rows), self.plan)
        self.assertEqual(str(ctx.exception), 'allocate_slack_id')
        rows = [{'slack_channel_id': 'C200000003', 'channel_kind': 'group', 'mapping_evidence_hash': mapping('k')}]
        with self.assertRaises(gpm.Rejected) as ctx:
            TG.allocate_entries(self.entries(rows), self.plan)
        self.assertEqual(str(ctx.exception), 'allocate_kind_invalid')


class ReuseTests(unittest.TestCase):
    """The identity and the state carry come from the reviewed generator, unchanged."""

    def test_new_identity_differs_and_state_is_carried(self):
        old_plan = make_plan(OLD_ENTRIES)
        old_sha = sha(planlib.encode_document(old_plan))
        old_windows = make_windows(old_plan, old_sha)
        old_identity = gpm.schedule_identity(old_plan, old_windows)
        state = UNIT.fresh_state(old_plan, old_windows, old_identity)
        additions = TG.parse_additions(ADD_MAP)
        new_plan = TG.build_plan(old_plan, additions)
        new_sha = sha(planlib.encode_document(new_plan))
        new_windows = TG.build_windows(old_windows, new_plan, new_sha, additions, WINDOW, False,
                                       gpm.parse_ts_micros(NOW_TS))
        new_identity = gpm.schedule_identity(new_plan, new_windows)
        self.assertNotEqual(new_identity, old_identity)
        carried = gpm.carry_state(state, old_plan, new_plan, new_identity, old_identity)
        by_id = {t['channel_id']: t for t in carried['targets']}
        old_by_id = {t['channel_id']: t for t in state['targets']}
        for channel_id in old_by_id:
            self.assertEqual(by_id[channel_id], old_by_id[channel_id])
        for channel_id in (cuid(21), cuid(22), cuid(31)):
            self.assertEqual(by_id[channel_id]['observation']['next_due'], 0)


if __name__ == '__main__':
    unittest.main()
