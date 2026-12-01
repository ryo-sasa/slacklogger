"""Unit tests for scripts/auto_register_new_channels.py (synthetic data; no Slack, database or services).

The external calls (Slack, the owner and reader psql, systemctl, the generator subprocess) are replaced
by a fake that keeps its own small state. The generator's pure functions (build_plan, parse_additions,
the argument parser) are the real ones. Files are written under a temporary directory outside the repository.

Run: python3 -B -m unittest discover -s tests/plan-migration -v
"""
import hashlib
import importlib.util
import json
from pathlib import Path
import shutil
import sys
import tempfile
import unittest
import uuid

ROOT = Path(__file__).resolve().parents[2]


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


AR = _load('auto_register_new_channels', ROOT / 'scripts' / 'auto_register_new_channels.py')
TG = AR.TG
planlib = AR.planlib
owner = AR.owner
gpm = AR.gpm
U = _load('test_generate_target_addition', Path(__file__).with_name('test_generate_target_addition.py'))

OLD_PUBLIC = 4
OLD_PRIVATE = 2
OLD_TOTAL = OLD_PUBLIC + OLD_PRIVATE
# 収集の停止・起動は、固定の補助（sudo -n で呼ぶ）だけを通す。
STOP_KEY = 'sudo -n ' + AR.PRIV_HELPER + ' collector-stop'
START_KEY = 'sudo -n ' + AR.PRIV_HELPER + ' collector-start'
NEW_IDENTITY = 'e' * 64
OLD_IDENTITY = 'o' * 64
COLLECTOR_TEMPLATE = ('[Service]\nExecStart=\nExecStart=/opt/fake/collector --plan {PLAN_PATH} '
                      '--plan-sha256 {PLAN_SHA256} --windows {WINDOWS_PATH} --windows-sha256 {WINDOWS_SHA256}\n')
SETTINGS_TEMPLATE = ('[Service]\nExecStart=\nExecStart=/opt/fake/settings --settings {SETTINGS_PATH} '
                     '--settings-sha256 {SETTINGS_SHA256}\n')


def use_fixture_collector_dir(testcase, tmp):
    """本番の固定の drop-in 置き場の代わりに、テストの置き場を使う（テストの後で元に戻す）。"""
    old = AR.COLLECTOR_DROPIN_DIR
    AR.COLLECTOR_DROPIN_DIR = str(Path(tmp) / 'dropins' / 'collector')
    testcase.addCleanup(setattr, AR, 'COLLECTOR_DROPIN_DIR', old)


def sha(data):
    return AR.sha_bytes(data)


def candidate_row(slack_id, kind, name='new-channel'):
    return {'id': slack_id, 'name': name, 'is_channel': True, 'is_group': False,
            'is_private': kind == 'private', 'is_archived': False, 'is_member': True,
            'is_shared': False, 'is_ext_shared': False, 'is_org_shared': False,
            'is_general': False, 'is_im': False, 'is_mpim': False}


def build_fixture(root):
    """Writes the synthetic baseline (generation 0), the templates and the manifest. Returns the base dir."""
    root = Path(root)
    live = root / 'live'
    (live / 'public').mkdir(parents=True)
    (live / 'settings').mkdir()
    dropins = {k: root / 'dropins' / k for k in ('collector', 'directory', 'membership')}
    for path in dropins.values():
        path.mkdir(parents=True)
    plan = U.make_plan(U.OLD_ENTRIES)
    plan_bytes = planlib.encode_document(plan)
    plan_sha = sha(plan_bytes)
    windows_bytes = planlib.encode_document(U.make_windows(plan, plan_sha))
    metadata_bytes = owner.encode_document(U.old_metadata_doc(plan))
    targets = [{'workspace_id': U.WORKSPACE, 'team_id': U.TEAM, 'channel_id': t['channel_id'],
                'channel_slack_id': t['slack_channel_id']} for t in plan['targets']]
    directory_bytes = owner.encode_document({
        'version': 2, 'scope': {'workspace_id': U.WORKSPACE, 'team_id': U.TEAM}, 'targets': targets,
        'interval_seconds': 21600, 'freshness_seconds': 345600})
    membership_bytes = owner.encode_document({
        'version': 2, 'acquisition_timeout_seconds': 240, 'directory_scopes': [dict(t) for t in targets]})
    files = {
        'plan': (live / 'public' / 'public-collection-plan-v3.json', plan_bytes),
        'windows': (live / 'public' / 'public-collector-windows-v3.json', windows_bytes),
        'directory': (live / 'settings' / 'team-directory-settings-v6.json', directory_bytes),
        'membership': (live / 'settings' / 'team-membership-settings-v5.json', membership_bytes),
        'metadata': (root / 'metadata-baseline.json', metadata_bytes),
    }
    manifest = {}
    for key, (path, data) in files.items():
        path.write_bytes(data)
        manifest[key] = {'path': str(path), 'sha256': sha(data)}
    templates = root / 'templates-src'
    templates.mkdir()
    (templates / 'collector.tmpl').write_text(COLLECTOR_TEMPLATE, encoding='utf-8')
    (templates / 'directory.tmpl').write_text(SETTINGS_TEMPLATE, encoding='utf-8')
    (templates / 'membership.tmpl').write_text(SETTINGS_TEMPLATE, encoding='utf-8')
    manifest.update({
        'collector_template': str(templates / 'collector.tmpl'),
        'directory_template': str(templates / 'directory.tmpl'),
        'membership_template': str(templates / 'membership.tmpl'),
        'collector_dropin_dir': str(dropins['collector']),
        'directory_dropin_dir': str(dropins['directory']),
        'membership_dropin_dir': str(dropins['membership']),
    })
    manifest_path = root / 'manifest.json'
    manifest_path.write_text(json.dumps(manifest), encoding='utf-8')
    base = root / 'base'
    for sub in ('', 'logs', 'status', 'run', 'work', 'gen', 'templates', 'state'):
        AR.ensure_private_dir(base / sub if sub else base)
    AR.init_baseline(base, manifest_path)
    return base


class FakeEnv(AR.RealEnv):
    """Fakes every external call. File operations on the live directories stay real (under the temp dir)."""

    def __init__(self, base, rows, verdicts=None, registered=None):
        super().__init__(base, '/nonexistent/env', 'https://example.invalid', '/nonexistent/owner')
        state = AR.load_state(base)
        current = AR.gen_dir(base, state['generation'])
        plan = owner.parse_json((current / 'plan.json').read_bytes())
        total = len(plan['targets'])
        # The database starts in the state that the current generation's files describe.
        self.db = {'rows': total, 'enabled': total, 'identity': state['identity']}
        self.old_db = dict(self.db)
        self.registered_pairs = registered if registered is not None else [
            (TG.target_kind(t), t['slack_channel_id']) for t in plan['targets']]
        self.rows = rows
        self.verdicts = verdicts or {}
        self.calls = []
        self.active_map = {AR.COLLECTOR_UNIT: True, AR.DIRECTORY_UNIT: True, AR.MEMBERSHIP_UNIT: True}
        self.fail = set()
        self.fail_once = set()
        self.added = 0
        self.new_total = None
        self.new_identity = None

    # ---- external calls -------------------------------------------------------------------------

    def slack_list(self):
        self.calls.append(('slack_list',))
        return list(self.rows)

    def slack_info(self, slack_id, kind, team):
        self.calls.append(('slack_info', kind))
        return self.verdicts.get(slack_id, 'ok')

    def db_registered(self):
        self.calls.append(('db_registered',))
        return list(self.registered_pairs)

    def db_summary(self, workspace_id):
        self.calls.append(('db_summary',))
        return dict(self.db)

    def db_export(self, workspace_id):
        self.calls.append(('db_export',))
        return json.dumps({'schedule_sha256': self.db['identity'], 'source_team_id': U.TEAM,
                           'state_json': {}, 'state_md5': 'a' * 32}).encode('utf-8')

    def db_backup(self, dest):
        self.calls.append(('db_backup',))
        AR.ensure_private_dir(dest)
        (dest / 'channels.csv').write_text('', encoding='utf-8')

    def owner_sql(self, name, cwd, out_path, err_path):
        self.calls.append(('owner', name))
        if name in self.fail:
            return 3
        if name == 'cutover-apply.sql':
            self.db = {'rows': self.new_total, 'enabled': self.new_total, 'identity': self.new_identity}
        if name == 'rollback-apply.sql':
            self.db = dict(self.old_db)
        return 0

    def tool(self, argv, err_path):
        mode = argv[4]
        self.calls.append(('tool', mode))
        pairs = {name[2:]: value for name, value in zip(argv[5::2], argv[6::2])}
        if ('tool', mode) in self.fail:
            return 2, b''
        if mode == 'allocate':
            doc = json.loads(Path(pairs['input']).read_bytes().decode('utf-8'))
            entries = {}
            for channel in doc['channels']:
                entries[channel['slack_channel_id']] = {
                    'channel_id': str(uuid.uuid4()), 'mapping_evidence_hash': channel['mapping_evidence_hash'],
                    'channel_kind': channel['channel_kind']}
            self._write(Path(pairs['out-dir']) / 'additions-map.json', owner.encode_document(entries))
            return 0, b''
        if mode == 'forward':
            out = Path(pairs['out-dir'])
            names = TG.label_names(pairs['label'])
            old_plan = owner.parse_json(Path(pairs['old-plan']).read_bytes())
            additions = TG.parse_additions(owner.parse_json(Path(pairs['additions-map']).read_bytes()))
            new_plan = TG.build_plan(old_plan, additions)
            new_bytes = planlib.encode_document(new_plan)
            old_windows = owner.parse_json(Path(pairs['old-windows']).read_bytes())
            new_windows = TG.build_windows(old_windows, new_plan, sha(new_bytes), additions,
                                           AR.window_for_additions(), True,
                                           gpm.parse_ts_micros(pairs['now-ts']))
            windows_bytes = planlib.encode_document(new_windows)
            self.added = len(additions)
            self.old_db = dict(self.db)
            self.new_total = len(new_plan['targets'])
            self.new_identity = sha(pairs['label'].encode('utf-8'))
            receipt = {'tool': 'fake', 'mode': 'forward',
                       'counts': {'added_targets': self.added, 'new_targets': self.new_total},
                       'facts': {'plan_sha256': sha(new_bytes), 'new_identity_sha256': self.new_identity,
                                 'additions_enabled': True}}
            self._write(out / names['plan'], new_bytes)
            self._write(out / names['windows'], windows_bytes)
            self._write(out / names['directory'], b'{"fake": "directory"}\n')
            self._write(out / names['membership'], b'{"fake": "membership"}\n')
            self._write(out / TG.NAMES['metadata'], Path(pairs['old-metadata']).read_bytes())
            self._write(out / 'cutover-dry.sql', b'-- dry\n')
            self._write(out / 'cutover-apply.sql', b'-- apply\n')
            self._write(out / TG.NAMES['receipt'], json.dumps(receipt).encode('utf-8'))
            return 0, b''
        if mode == 'backward':
            out = Path(pairs['out-dir'])
            self._write(out / 'rollback-dry.sql', b'-- rollback dry\n')
            self._write(out / 'rollback-apply.sql', b'-- rollback apply\n')
            return 0, b''
        raise AssertionError('unexpected generator mode')

    def svc(self, argv):
        key = ' '.join(argv)
        self.calls.append(('svc', key))
        if key in self.fail:
            return 1
        if key in self.fail_once:
            self.fail_once.discard(key)
            return 1
        if argv[-1] == 'collector-stop':
            self.active_map[AR.COLLECTOR_UNIT] = False
        if argv[-1] == 'collector-start':
            self.active_map[AR.COLLECTOR_UNIT] = True
        if 'restart' in argv:
            self.active_map[argv[-1]] = True
        return 0

    def active(self, unit, user=False):
        return self.active_map.get(unit, False)

    def sleep(self, seconds):
        return None

    @staticmethod
    def _write(path, data):
        path.write_bytes(data)
        path.chmod(0o600)

    def names_of(self, kind):
        return [c[1] for c in self.calls if c[0] == kind]


def run_pipeline(base, env, dry_run=False, now=None):
    events = []

    def log(event, **fields):
        events.append((event, fields))

    clock = now or AR.utc_now()
    code, fields, exit_code = AR.pipeline(base, env, log, dry_run, 'test-run', now=lambda: clock)
    return code, fields, exit_code, events


def plan_pairs(path):
    plan = owner.parse_json(Path(path).read_bytes())
    return [(TG.target_kind(t), t['slack_channel_id']) for t in plan['targets']]


class PureTests(unittest.TestCase):
    def test_evidence_hash_is_stable_and_bound_to_kind_and_id(self):
        first = AR.evidence_hash('C700000001', 'private')
        self.assertEqual(first, AR.evidence_hash('C700000001', 'private'))
        self.assertNotEqual(first, AR.evidence_hash('C700000001', 'public'))
        self.assertNotEqual(first, AR.evidence_hash('C700000002', 'private'))
        self.assertEqual(len(first), 64)

    def test_render_requires_each_placeholder_exactly_once(self):
        template = 'a {X} b {Y}'
        self.assertEqual(AR.render(template, {'X': '1', 'Y': '2'}), 'a 1 b 2')
        with self.assertRaises(AR.Stop):
            AR.render(template, {'X': '1'})
        with self.assertRaises(AR.Stop):
            AR.render('{X} {X} {Y}', {'X': '1', 'Y': '2'})
        with self.assertRaises(AR.Stop):
            AR.render(template, {'X': 'has space', 'Y': '2'})

    def test_window_constants_match_the_existing_additions(self):
        window = AR.window_for_additions()
        self.assertEqual(window['bootstrap_start'], U.BOOTSTRAP)
        self.assertEqual(window['observation_start'], U.EPOCH)
        self.assertEqual(window['backfill'], {'oldest': U.BOOTSTRAP, 'latest': U.EPOCH})

    def test_facts_and_metadata_have_the_generator_shapes(self):
        checked = AR.parse_utc('2026-11-05T03:00:00Z')
        doc = AR.facts_doc('a' * 64, checked, ['C700000002', 'C700000001'])
        self.assertEqual(set(doc), {'version', 'collection_plan_sha256', 'checked_at', 'fresh_until', 'channels'})
        self.assertEqual(list(doc['channels']), ['C700000001', 'C700000002'])
        self.assertEqual(doc['channels']['C700000001'], {'ordinary_public': True, 'collector_member': True})
        fresh = AR.parse_utc(doc['fresh_until'])
        self.assertTrue(checked < fresh <= checked + AR.dt.timedelta(days=7))
        meta = AR.additions_metadata([('C700000001', 'private')],
                                     {'C700000001': candidate_row('C700000001', 'private', 'x')})
        self.assertEqual(meta['channels'][0], {'id': 'C700000001', 'name': 'x', 'kind': 'private',
                                               'archived': False, 'shared': False, 'bot_member': True})

    def test_throttle_window(self):
        now = AR.parse_utc('2026-11-05T03:00:00Z')
        self.assertFalse(AR.throttled({}, now))
        self.assertTrue(AR.throttled({'last_apply_utc': '2026-11-05T02:30:00Z'}, now))
        self.assertFalse(AR.throttled({'last_apply_utc': '2026-11-05T01:30:00Z'}, now))

    def test_collector_template_renders_the_new_pins(self):
        text = AR.render(COLLECTOR_TEMPLATE, {'PLAN_PATH': '/p/plan.json', 'PLAN_SHA256': 'a' * 64,
                                              'WINDOWS_PATH': '/p/windows.json', 'WINDOWS_SHA256': 'b' * 64})
        self.assertIn('--plan /p/plan.json --plan-sha256 ' + 'a' * 64, text)
        self.assertIn('--windows-sha256 ' + 'b' * 64, text)
        self.assertNotIn('{', text)

    def test_generator_arguments_parse_with_the_real_parser(self):
        """The forward argument list must be accepted by the reviewed generator's parser."""
        with tempfile.TemporaryDirectory() as tmp:
            base = build_fixture(tmp)
            state = AR.load_state(base)
            current = AR.gen_dir(base, 0)
            ctx = {'out': base / 'x-out', 'label': 'ag0001-ab12', 'current': current, 'state': state,
                   'additions_map': Path(tmp) / 'map.json', 'additions_map_sha': 'a' * 64,
                   'additions_meta': Path(tmp) / 'meta.json', 'additions_meta_sha': 'b' * 64,
                   'checked_text': '2026-11-05T03:00:00Z', 'facts_path': Path(tmp) / 'facts.json',
                   'facts_sha': 'c' * 64}
            now = AR.parse_utc('2026-11-05T03:05:00Z')
            argv = AR.tool_argv('forward', AR.forward_pairs(ctx, now, Path(tmp) / 'export.json', 'd' * 64))
            TG.build_parser().parse_args(argv[4:])
            back = AR.tool_argv('backward', [('out-dir', Path(tmp) / 'rb'), ('current-plan', Path(tmp) / 'p'),
                                             ('current-plan-sha256', 'a' * 64),
                                             ('current-windows', Path(tmp) / 'w'),
                                             ('current-windows-sha256', 'b' * 64),
                                             ('current-schedule-export', Path(tmp) / 'e'),
                                             ('current-schedule-export-sha256', 'c' * 64),
                                             ('target-plan', Path(tmp) / 'tp'), ('target-plan-sha256', 'd' * 64),
                                             ('target-windows', Path(tmp) / 'tw'),
                                             ('target-windows-sha256', 'e' * 64),
                                             ('now-ts', AR.slack_ts(now))])
            TG.build_parser().parse_args(back[4:])


class InitTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_init_records_generation_zero_and_refuses_a_second_time(self):
        base = build_fixture(self.tmp)
        state = AR.load_state(base)
        self.assertEqual(state['generation'], 0)
        self.assertEqual(state['plan']['targets'], OLD_TOTAL)
        self.assertTrue((AR.gen_dir(base, 0) / 'plan.json').exists())
        with self.assertRaises(AR.Stop) as caught:
            AR.init_baseline(base, Path(self.tmp) / 'manifest.json')
        self.assertEqual(caught.exception.code, 'already_initialized')

    def test_init_rejects_a_changed_input(self):
        root = Path(self.tmp)
        base = build_fixture(root / 'first')
        manifest = json.loads((root / 'first' / 'manifest.json').read_text(encoding='utf-8'))
        manifest['plan']['sha256'] = 'f' * 64
        bad = root / 'bad-manifest.json'
        bad.write_text(json.dumps(manifest), encoding='utf-8')
        fresh = root / 'fresh'
        for sub in ('', 'state', 'gen', 'templates'):
            AR.ensure_private_dir(fresh / sub if sub else fresh)
        with self.assertRaises(AR.Stop) as caught:
            AR.init_baseline(fresh, bad)
        self.assertEqual(caught.exception.code, 'baseline_sha_mismatch')
        self.assertIsNotNone(base)


class PipelineTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.base = build_fixture(self.tmp)
        use_fixture_collector_dir(self, self.tmp)
        self.registered_rows = [candidate_row(sid, kind, 'registered') for kind, sid in
                                plan_pairs(AR.gen_dir(self.base, 0) / 'plan.json')]
        self.new_public = candidate_row('C500000001', 'public', 'new-public')
        self.new_private = candidate_row('C500000002', 'private', 'new-private')

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def env(self, extra_rows=(), **kwargs):
        return FakeEnv(self.base, self.registered_rows + list(extra_rows), **kwargs)

    def test_no_candidates_changes_nothing(self):
        env = self.env()
        code, fields, exit_code, _ = run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('no_candidates', 0))
        self.assertEqual(env.names_of('tool'), [])
        self.assertEqual(env.names_of('svc'), [])
        self.assertEqual(AR.load_state(self.base)['generation'], 0)

    def test_dry_run_checks_facts_and_touches_nothing(self):
        env = self.env([self.new_public, self.new_private])
        code, fields, exit_code, _ = run_pipeline(self.base, env, dry_run=True)
        self.assertEqual((code, exit_code), ('dry_run', 0))
        self.assertEqual(fields['candidates'], 2)
        self.assertEqual(fields['facts_ok'], 2)
        self.assertEqual(env.names_of('tool'), [])
        self.assertEqual(env.names_of('owner'), [])
        self.assertEqual(env.names_of('svc'), [])
        self.assertEqual(AR.load_state(self.base)['generation'], 0)

    def test_throttle_defers_without_checking_facts(self):
        state = AR.load_state(self.base)
        state['last_apply_utc'] = AR.fmt_utc(AR.utc_now())
        AR.save_state(self.base, state)
        env = self.env([self.new_public])
        code, fields, exit_code, _ = run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('throttled', 0))
        self.assertEqual(fields, {'pending': 1})
        self.assertEqual(env.names_of('slack_info'), [])

    def test_success_registers_both_kinds_in_order(self):
        env = self.env([self.new_public, self.new_private])
        code, fields, exit_code, events = run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('registered', 0))
        self.assertEqual((fields['added'], fields['public'], fields['private']), (2, 1, 1))
        self.assertEqual(fields['generation'], 1)
        calls = [c[0] + (':' + c[1] if c[0] in ('owner', 'tool') else '') for c in env.calls
                 if c[0] != 'slack_info' and c[0] != 'slack_list']
        expected_order = ['db_registered', 'db_export', 'tool:forward', 'owner:cutover-dry.sql',
                          'db_backup', 'owner:cutover-apply.sql', 'db_summary']
        positions = [calls.index(item) for item in expected_order]
        self.assertEqual(positions, sorted(positions))
        self.assertLess(calls.index('tool:allocate'), calls.index('db_export'))
        stop_index = env.calls.index(('svc', STOP_KEY))
        export_index = env.calls.index(('db_export',))
        self.assertLess(stop_index, export_index)
        self.assertIn(('svc', START_KEY), env.calls)
        self.assertIn(('svc', 'systemctl --user restart ' + AR.DIRECTORY_UNIT), env.calls)
        self.assertIn(('svc', 'systemctl --user restart ' + AR.MEMBERSHIP_UNIT), env.calls)
        state = AR.load_state(self.base)
        self.assertEqual(state['identity'], env.new_identity)
        self.assertEqual(state['plan']['targets'], OLD_TOTAL + 2)
        self.assertIsNotNone(state['last_apply_utc'])
        self.assertTrue((AR.gen_dir(self.base, 1) / 'plan.json').exists())
        self.assertTrue(events)

    def test_success_output_has_no_identifiers(self):
        env = self.env([self.new_public, self.new_private])
        _, _, _, events = run_pipeline(self.base, env)
        text = json.dumps(events, ensure_ascii=False)
        for forbidden in ('C500000001', 'C500000002', 'new-public', 'new-private'):
            self.assertNotIn(forbidden, text)

    def test_partial_facts_excludes_only_the_bad_candidate(self):
        env = self.env([self.new_public, self.new_private],
                       verdicts={'C500000001': 'archived'})
        code, fields, exit_code, _ = run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('registered', 0))
        self.assertEqual(fields['added'], 1)
        self.assertEqual(fields['excluded'], 1)
        self.assertEqual(fields['private'], 1)

    def test_no_usable_facts_stops_without_touching_the_collector(self):
        env = self.env([self.new_public], verdicts={'C500000001': 'shape'})
        code, fields, exit_code, _ = run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('facts_none_ok', 1))
        self.assertEqual(env.names_of('svc'), [])
        self.assertEqual(env.names_of('tool'), [])

    def test_registered_mismatch_stops_before_any_change(self):
        env = FakeEnv(self.base, self.registered_rows + [self.new_public],
                      registered=[('public', 'C100000001')])
        with self.assertRaises(AR.Stop) as caught:
            run_pipeline(self.base, env)
        self.assertEqual(caught.exception.code, 'registered_plan_mismatch')
        self.assertEqual(env.names_of('svc'), [])

    def test_collector_not_active_stops_before_stopping(self):
        env = self.env([self.new_public])
        env.active_map[AR.COLLECTOR_UNIT] = False
        code, _, exit_code, _ = run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('aborted_no_change', 1))
        self.assertEqual(env.names_of('svc'), [])
        self.assertEqual(env.names_of('owner'), [])

    def test_dry_run_failure_restarts_the_collector_and_does_not_apply(self):
        env = self.env([self.new_public])
        env.fail.add('cutover-dry.sql')
        code, fields, exit_code, _ = run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('aborted_restarted', 1))
        self.assertEqual(fields['stop'], 'dry_failed')
        self.assertNotIn(('owner', 'cutover-apply.sql'), env.calls)
        self.assertTrue(env.active(AR.COLLECTOR_UNIT))
        self.assertEqual(AR.load_state(self.base)['generation'], 0)

    def test_a_failed_attempt_is_throttled_too(self):
        """A persistent failure must not stop the collector again on every timer run."""
        env = self.env([self.new_public])
        env.fail_once.add(START_KEY)
        code, _, _, _ = run_pipeline(self.base, env)
        self.assertEqual(code, 'rolled_back')
        env2 = self.env([self.new_public])
        code2, fields2, exit2, _ = run_pipeline(self.base, env2)
        self.assertEqual((code2, exit2), ('throttled', 0))
        self.assertEqual(env2.names_of('svc'), [])

    def test_start_failure_after_apply_rolls_back_the_database_and_config(self):
        env = self.env([self.new_public])
        env.fail_once.add(START_KEY)
        code, fields, exit_code, _ = run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('rolled_back', 1))
        self.assertEqual(fields['stop'], 'collector_start_failed')
        self.assertIn(('tool', 'backward'), env.calls)
        self.assertIn(('owner', 'rollback-apply.sql'), env.calls)
        self.assertNotIn(('svc', 'systemctl --user restart ' + AR.DIRECTORY_UNIT), env.calls)
        self.assertEqual(AR.load_state(self.base)['generation'], 0)
        self.assertEqual(env.db, env.old_db)
        self.assertTrue(env.active(AR.COLLECTOR_UNIT))

    def test_rollback_failure_leaves_the_collector_stopped_for_an_operator(self):
        env = self.env([self.new_public])
        env.fail_once.add(START_KEY)
        env.fail.add(('tool', 'backward'))
        code, fields, exit_code, _ = run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('needs_operator', 1))
        self.assertEqual(fields['rollback_stop'], 'backward_failed')
        self.assertFalse(env.active(AR.COLLECTOR_UNIT))
        self.assertEqual(AR.load_state(self.base)['generation'], 0)

    def test_second_success_uses_the_next_generation(self):
        env = self.env([self.new_public])
        code, _, _, _ = run_pipeline(self.base, env)
        self.assertEqual(code, 'registered')
        state = AR.load_state(self.base)
        state['last_apply_utc'] = None
        state['last_attempt_utc'] = None
        AR.save_state(self.base, state)
        registered = plan_pairs(AR.gen_dir(self.base, 1) / 'plan.json')
        env2 = self.env([self.new_private], registered=registered)
        code, fields, exit_code, _ = run_pipeline(self.base, env2)
        self.assertEqual((code, exit_code), ('registered', 0))
        self.assertEqual(fields['generation'], 2)
        self.assertEqual(AR.load_state(self.base)['plan']['targets'], OLD_TOTAL + 2)
        self.assertTrue((AR.gen_dir(self.base, 2) / 'windows.json').exists())


# ---- backup: the owner connection, not the collector's reader ------------------------------------
# The collector's database role has only column grants on public_collector_schedule (migration 0019) and no
# grant on private_channel_policies, so `SELECT *` from the reader is refused (psql exit 3). The backup must
# go through the owner wrapper. These fakes stand in for the owner wrapper and the reader psql; they only
# understand the `\copy (SELECT * FROM <table>) TO '<file>'` lines that the backup writes.

FAKE_PSQL = r'''#!%(python)s
import json, os, re, sys
here = os.path.dirname(os.path.abspath(__file__))
role = os.path.basename(__file__)
cfg = json.load(open(os.path.join(here, 'config.json')))
args = sys.argv[1:]
if '-f' in args:
    text = open(args[args.index('-f') + 1], encoding='utf-8').read()
else:
    text = sys.stdin.read()
pattern = re.compile(r"^\\copy \(SELECT \* FROM ([a-z_]+)\) TO '([a-z_]+\.csv)' WITH \(FORMAT csv, HEADER true\)$")
tables = []
code = 0
for line in text.splitlines():
    if not line.strip():
        continue
    match = pattern.match(line)
    if match is None:
        sys.stderr.write('syntax error\n')
        code = 2
        break
    table, out = match.groups()
    tables.append(table)
    if table in cfg.get(role + '_denied', []):
        sys.stderr.write('ERROR: permission denied for table ' + table + '\n')
        code = 3
        break
    if table not in cfg.get(role + '_no_file', []):
        with open(out, 'w', encoding='utf-8') as handle:   # like psql: the process umask decides the mode
            handle.write('col_a,col_b\n')
with open(os.path.join(here, 'calls.log'), 'a', encoding='utf-8') as log:
    log.write(json.dumps({'role': role, 'cwd': os.path.basename(os.getcwd()), 'tables': tables, 'code': code}) + '\n')
sys.exit(code)
'''
COLUMN_ONLY_TABLES = ['public_collector_schedule', 'private_channel_policies']


def install_fake_psql(testcase, tmp, **config):
    """Writes the fake owner wrapper and reader psql. Returns (tools dir, env-file path, owner path)."""
    tools = Path(tmp) / 'tools'
    tools.mkdir()
    for role in ('owner', 'reader'):
        script = tools / role
        script.write_text(FAKE_PSQL % {'python': sys.executable}, encoding='utf-8')
        script.chmod(0o700)
    config.setdefault('reader_denied', list(COLUMN_ONLY_TABLES))
    (tools / 'config.json').write_text(json.dumps(config), encoding='utf-8')
    env_file = tools / 'collector.env'
    env_file.write_text('DATABASE_URL=postgres://synthetic.invalid/db\n', encoding='utf-8')
    saved = AR.ADMISSION.READER_PSQL_BIN
    AR.ADMISSION.READER_PSQL_BIN = str(tools / 'reader')
    testcase.addCleanup(setattr, AR.ADMISSION, 'READER_PSQL_BIN', saved)
    return tools, env_file, tools / 'owner'


def fake_calls(tools):
    path = tools / 'calls.log'
    if not path.exists():
        return []
    return [json.loads(line) for line in path.read_text(encoding='utf-8').splitlines()]


class BackupUsesTheOwnerConnectionTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)

    def make_env(self, owner_path=None, **config):
        self.tools, env_file, owner_script = install_fake_psql(self, self.tmp, **config)
        env = AR.RealEnv(Path(self.tmp) / 'base', str(env_file), 'https://example.invalid',
                         str(owner_path or owner_script))
        self.dest = Path(self.tmp) / 'work' / 'backup'
        return env

    def test_the_fake_reader_reproduces_the_production_refusal(self):
        """The old path (the reader's `\\copy ... SELECT *`) is refused for the two tables (psql exit 3)."""
        env = self.make_env()
        self.dest.mkdir(parents=True)
        old_sql = ("\\copy (SELECT * FROM public_collector_schedule) TO 'public_collector_schedule.csv' "
                   "WITH (FORMAT csv, HEADER true)\n")
        with self.assertRaises(AR.ADMISSION.Stop) as caught:
            env._database().copy_out(old_sql, str(self.dest), str(self.dest / 'err.txt'))
        self.assertEqual((caught.exception.code, caught.exception.fields), ('backup_failed', {'rc': 3}))

    def test_backup_goes_through_the_owner_wrapper_for_all_six_tables(self):
        env = self.make_env()
        env.db_backup(self.dest)
        calls = fake_calls(self.tools)
        self.assertEqual([c['role'] for c in calls], ['owner'] * len(AR.BACKUP_TABLES))
        self.assertEqual([c['tables'] for c in calls], [[t] for t in AR.BACKUP_TABLES])
        self.assertEqual({c['cwd'] for c in calls}, {'backup'})
        self.assertEqual(len(AR.BACKUP_TABLES), 6)
        for table in AR.BACKUP_TABLES:
            self.assertTrue((self.dest / (table + '.csv')).is_file())
            sql = (self.dest / ('backup-%s.sql' % table)).read_text(encoding='utf-8')
            self.assertEqual(sql, "\\copy (SELECT * FROM %s) TO '%s.csv' WITH (FORMAT csv, HEADER true)\n"
                             % (table, table))

    def test_backup_succeeds_although_the_reader_refuses_select_star(self):
        env = self.make_env(reader_denied=list(AR.BACKUP_TABLES))  # the reader would refuse every table
        env.db_backup(self.dest)
        self.assertEqual({c['role'] for c in fake_calls(self.tools)}, {'owner'})

    def test_outputs_are_private(self):
        env = self.make_env()
        env.db_backup(self.dest)  # the fake writes with the default umask (0644); the backup must tighten it
        self.assertEqual(self.dest.stat().st_mode & 0o777, 0o700)
        for table in AR.BACKUP_TABLES:
            self.assertEqual((self.dest / (table + '.csv')).stat().st_mode & 0o777, 0o600)
            self.assertEqual((self.dest / ('backup-%s.sql' % table)).stat().st_mode & 0o777, 0o600)
            self.assertEqual((self.dest / (table + '-err.txt')).stat().st_mode & 0o777, 0o600)

    def test_owner_failure_is_backup_failed_and_stops_at_that_table(self):
        env = self.make_env(owner_denied=['collection_targets'])
        with self.assertRaises(AR.Stop) as caught:
            env.db_backup(self.dest)
        self.assertEqual((caught.exception.code, caught.exception.fields), ('backup_failed', {'rc': 3}))
        self.assertTrue((self.dest / 'public_collection_target_admissions.csv').is_file())
        self.assertFalse((self.dest / 'channels.csv').exists())

    def test_failure_on_the_last_table_is_backup_failed(self):
        env = self.make_env(owner_denied=['private_channel_policies'])
        with self.assertRaises(AR.Stop) as caught:
            env.db_backup(self.dest)
        self.assertEqual(caught.exception.code, 'backup_failed')

    def test_missing_wrapper_is_backup_unavailable(self):
        env = self.make_env(owner_path=Path(self.tmp) / 'tools' / 'no-such-wrapper')
        with self.assertRaises(AR.Stop) as caught:
            env.db_backup(self.dest)
        self.assertEqual(caught.exception.code, 'backup_unavailable')

    def test_a_successful_exit_without_the_csv_is_not_accepted(self):
        env = self.make_env(owner_no_file=['channels'])
        with self.assertRaises(AR.Stop) as caught:
            env.db_backup(self.dest)
        self.assertEqual(caught.exception.code, 'backup_output_missing')


class OwnerBackupEnv(FakeEnv):
    """FakeEnv with the real db_backup: every backup statement goes through owner_sql (the owner route)."""

    db_backup = AR.RealEnv.db_backup

    def owner_sql(self, name, cwd, out_path, err_path):
        rc = super().owner_sql(name, cwd, out_path, err_path)
        if rc == 0 and name.startswith('backup-'):
            Path(cwd, name[len('backup-'):-len('.sql')] + '.csv').write_text('col_a\n', encoding='utf-8')
        return rc


class BackupInThePipelineTests(unittest.TestCase):
    """The pipeline with the real db_backup (PipelineTests replaces db_backup with a stub)."""

    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.base = build_fixture(self.tmp)
        use_fixture_collector_dir(self, self.tmp)
        self.registered_rows = [candidate_row(sid, kind, 'registered') for kind, sid in
                                plan_pairs(AR.gen_dir(self.base, 0) / 'plan.json')]
        self.new_public = candidate_row('C500000001', 'public', 'new-public')
        self.new_private = candidate_row('C500000002', 'private', 'new-private')

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def env(self, extra_rows=(), **kwargs):
        return OwnerBackupEnv(self.base, self.registered_rows + list(extra_rows), **kwargs)

    def test_backup_runs_between_dry_run_and_apply_on_the_owner_route(self):
        env = self.env([self.new_public, self.new_private])
        code, _, exit_code, events = run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('registered', 0))
        owner_calls = env.names_of('owner')
        expected = (['cutover-dry.sql'] + ['backup-%s.sql' % t for t in AR.BACKUP_TABLES]
                    + ['cutover-apply.sql'])
        self.assertEqual(owner_calls, expected)
        self.assertIn('backup_ok', [event for event, _ in events])
        backup = next(p for p in (Path(self.base) / 'work').rglob('backup') if p.is_dir())
        self.assertEqual(sorted(p.name for p in backup.glob('*.csv')),
                         sorted(t + '.csv' for t in AR.BACKUP_TABLES))

    def test_a_failed_backup_does_not_apply_and_restarts_the_collector(self):
        env = self.env([self.new_public])
        env.fail.add('backup-public_collector_schedule.sql')
        code, fields, exit_code, events = run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('aborted_restarted', 1))
        self.assertEqual((fields['stop'], fields['rc']), ('backup_failed', 3))
        self.assertNotIn(('owner', 'cutover-apply.sql'), env.calls)
        self.assertNotIn('backup_ok', [event for event, _ in events])
        self.assertTrue(env.active(AR.COLLECTOR_UNIT))
        self.assertEqual(AR.load_state(self.base)['generation'], 0)


class GeneratorEnv(FakeEnv):
    """Runs the reviewed generator for real (allocate, forward, backward). Slack, the database and systemd stay
    fakes. The database state is derived from the plan and windows files that the last apply or rollback installed."""

    def __init__(self, base, rows, verdicts=None, registered=None):
        super().__init__(base, rows, verdicts, registered)
        state = AR.load_state(base)
        current = AR.gen_dir(base, state['generation'])
        self.db_files = (current / 'plan.json', current / 'windows.json')
        self.pending_files = None
        self.rollback_files = None

    def tool(self, argv, err_path):
        import subprocess
        mode = argv[4]
        self.calls.append(('tool', mode))
        pairs = {name[2:]: value for name, value in zip(argv[5::2], argv[6::2])}
        if mode == 'forward':
            names = TG.label_names(pairs['label'])
            out = Path(pairs['out-dir'])
            self.pending_files = (out / names['plan'], out / names['windows'])
        if mode == 'backward':
            self.rollback_files = (Path(pairs['target-plan']), Path(pairs['target-windows']))
        with AR.ADMISSION.open_private(str(err_path)) as err:
            proc = subprocess.run(argv, stdout=subprocess.PIPE, stderr=err, timeout=300)
        return proc.returncode, proc.stdout

    def owner_sql(self, name, cwd, out_path, err_path):
        self.calls.append(('owner', name))
        if name == 'cutover-apply.sql':
            self.db_files = self.pending_files
        if name == 'rollback-apply.sql':
            self.db_files = self.rollback_files
        return 0

    def _db_state(self):
        plan = owner.parse_json(self.db_files[0].read_bytes())
        windows = owner.parse_json(self.db_files[1].read_bytes())
        return plan, windows, gpm.schedule_identity(plan, windows)

    def db_summary(self, workspace_id):
        self.calls.append(('db_summary',))
        plan, _, identity = self._db_state()
        total = len(plan['targets'])
        return {'rows': total, 'enabled': total, 'identity': identity}

    def db_export(self, workspace_id):
        self.calls.append(('db_export',))
        plan, windows, identity = self._db_state()
        state = U.UNIT.fresh_state(plan, windows, identity)
        state_text = json.dumps(state, sort_keys=True)
        doc = {'schedule_sha256': identity, 'source_team_id': plan['slack_team_id'], 'state_json': state,
               'state_md5': hashlib.md5(state_text.encode('utf-8')).hexdigest()}
        return json.dumps(doc, sort_keys=True).encode('utf-8')


class RealGeneratorTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.base = build_fixture(self.tmp)
        use_fixture_collector_dir(self, self.tmp)
        self.registered_rows = [candidate_row(sid, kind, 'registered') for kind, sid in
                                plan_pairs(AR.gen_dir(self.base, 0) / 'plan.json')]
        self.rows = self.registered_rows + [candidate_row('C500000001', 'public', 'new-public'),
                                            candidate_row('C500000002', 'private', 'new-private')]

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    @staticmethod
    def pending_plan_path(env):
        return env.pending_files[0]

    def test_success_with_the_real_generator_matches_the_generated_identity(self):
        env = GeneratorEnv(self.base, self.rows)
        code, fields, exit_code, _ = run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('registered', 0), fields)
        self.assertEqual((fields['added'], fields['public'], fields['private']), (2, 1, 1))
        state = AR.load_state(self.base)
        gdir = AR.gen_dir(self.base, state['generation'])
        plan = owner.parse_json((gdir / 'plan.json').read_bytes())
        windows = owner.parse_json((gdir / 'windows.json').read_bytes())
        self.assertEqual(len(plan['targets']), OLD_TOTAL + 2)
        self.assertEqual(state['identity'], gpm.schedule_identity(plan, windows))
        self.assertEqual(env.names_of('tool'), ['allocate', 'forward'])
        self.assertEqual(env.db_files[0], self.pending_plan_path(env))

    def test_rollback_with_the_real_generator_restores_the_previous_identity(self):
        env = GeneratorEnv(self.base, self.rows)
        env.fail_once.add(START_KEY)
        original = AR.gen_dir(self.base, 0)
        old_plan = owner.parse_json((original / 'plan.json').read_bytes())
        old_windows = owner.parse_json((original / 'windows.json').read_bytes())
        old_identity = gpm.schedule_identity(old_plan, old_windows)
        code, fields, exit_code, _ = run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('rolled_back', 1), fields)
        self.assertEqual(env.names_of('tool'), ['allocate', 'forward', 'backward'])
        self.assertEqual(env.db_summary('unused')['identity'], old_identity)
        self.assertEqual(AR.load_state(self.base)['generation'], 0)
        self.assertTrue(env.active(AR.COLLECTOR_UNIT))


if __name__ == '__main__':
    unittest.main()
