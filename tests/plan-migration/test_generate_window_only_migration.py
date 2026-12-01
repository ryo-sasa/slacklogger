"""Synthetic-only tests for scripts/generate_window_only_migration.py (window-only change).

No real Slack, database, channel, UUID or hash values. No psql or database is started; the
database behaviour of the generated files is tested by test_window_only_postgres.py on a
disposable cluster. Fixture directories live under SLACKLOGGER_PLAN_MIGRATION_TEST_ROOT (or the
system temp directory), outside this repository, and are removed afterwards.
Run: python3 -B -m unittest discover -s tests/plan-migration -v
"""
import contextlib
import copy
import csv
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
import types
import unittest

ROOT = Path(__file__).resolve().parents[2]
WO_SCRIPT = ROOT / 'scripts' / 'generate_window_only_migration.py'


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


UNIT = _load('test_generate_plan_migration', Path(__file__).with_name('test_generate_plan_migration.py'))
WO = _load('generate_window_only_migration', WO_SCRIPT)
gen = UNIT.gen
planlib = UNIT.planlib
owner = UNIT.owner
TEAM = UNIT.TEAM
NEW_GAP = 30
OLD_GAP = 60
EXPECTED_SQL = {'wo-prelude.sql', 'wo-precheck.sql', 'wo-schedule.sql', 'wo-final.sql'}


def sha(data):
    return hashlib.sha256(data).hexdigest()


def read_state_csv(path):
    with open(path, newline='', encoding='utf-8') as handle:
        rows = list(csv.DictReader(handle))
    assert len(rows) == 1, 'state csv must hold exactly one row'
    return json.loads(rows[0]['state_json'])


class WindowOnlyTests(unittest.TestCase):
    def setUp(self):
        base = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_TEST_ROOT') or None
        self.tmp = tempfile.mkdtemp(prefix='window-only-test-', dir=base)
        os.chmod(self.tmp, 0o700)
        self.assertFalse(str(Path(self.tmp).resolve()).startswith(str(ROOT)))
        self.ctx = self.production_like()

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    # --- fixture: a production-shaped state (150 targets, 10 private, all enabled, gap 120) ---

    def production_like(self):
        fx = UNIT.build_fixture(self.tmp)
        private_map = {UNIT.slack_private(i): {'channel_id': UNIT.private_uuid(i),
                                               'mapping_evidence_hash': UNIT.mapping_hash(f'private-{i}')}
                       for i in range(1, UNIT.NEW_PRIVATE + 1)}
        plan = gen.build_plan_v2(fx.plan, {s: {'channel_id': v['channel_id'],
                                               'mapping_evidence_hash': v['mapping_evidence_hash']}
                                           for s, v in private_map.items()})
        plan_bytes = planlib.encode_document(plan)
        plan_sha = sha(plan_bytes)
        private_window = {'bootstrap_start': UNIT.BOOTSTRAP, 'observation_start': UNIT.EPOCH,
                          'backfill': {'oldest': UNIT.BOOTSTRAP, 'latest': UNIT.EPOCH}}
        windows = gen.build_windows_v8(fx.windows, plan, plan_sha, private_map, private_window,
                                       gen.parse_ts_micros(UNIT.NOW_TS))
        for target in windows['targets']:
            target['enabled'] = True
        identity = gen.schedule_identity(plan, windows)
        state = gen.carry_state(fx.state, fx.plan, plan, identity, fx.identity)
        export = {'schedule_sha256': identity, 'source_team_id': TEAM, 'state_json': state,
                  'state_md5': UNIT.EXPORT_MD5}
        ctx = types.SimpleNamespace(fx=fx, plan=plan, plan_sha=plan_sha, windows=windows, identity=identity,
                                    state=state, export=export)
        fx.put('plan.json', plan_bytes)
        fx.put('windows-v9.json', planlib.encode_document(windows))
        fx.put('export-v9.json', owner.encode_document(export))
        return ctx

    def put(self, name, data):
        return self.ctx.fx.put(name, data)

    def windows_copy(self, mutate):
        doc = copy.deepcopy(self.ctx.windows)
        mutate(doc)
        return planlib.encode_document(doc)

    def run_wo(self, argv):
        out = io.StringIO()
        err = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = WO.main(argv)
        return code, out.getvalue(), err.getvalue()

    def make_windows(self, gap=NEW_GAP, base_name='windows-v9.json', plan_sha=None, out_name='out-make'):
        fx = self.ctx.fx
        base_path, base_sha = fx.inputs[base_name]
        out = fx.out(out_name)
        plan_path, plan_digest = fx.inputs['plan.json']
        argv = ['make-windows', '--out-dir', out, '--plan', plan_path,
                '--plan-sha256', plan_sha or plan_digest, '--base-windows', base_path,
                '--base-windows-sha256', base_sha, '--minimum-turn-gap-seconds', str(gap),
                '--now-ts', UNIT.NOW_TS]
        code, stdout, stderr = self.run_wo(argv)
        return code, stdout, stderr, Path(out)

    def make_windows_with(self, options, out_name, base_name='windows-v9.json'):
        """make-windows with arbitrary pacing options (a list of argv parts)."""
        fx = self.ctx.fx
        base_path, base_sha = fx.inputs[base_name]
        out = fx.out(out_name)
        plan_path, plan_digest = fx.inputs['plan.json']
        argv = ['make-windows', '--out-dir', out, '--plan', plan_path, '--plan-sha256', plan_digest,
                '--base-windows', base_path, '--base-windows-sha256', base_sha, '--now-ts', UNIT.NOW_TS] + options
        code, stdout, stderr = self.run_wo(argv)
        return code, stdout, stderr, Path(out)

    def transition(self, mode, current='windows-v9.json', target='windows-v10.json', export='export-v9.json',
                   out_name=None, plan_name='plan.json', plan_sha=None, extra=()):
        fx = self.ctx.fx
        plan_path, plan_digest = fx.inputs[plan_name]
        cur_path, cur_sha = fx.inputs[current]
        tgt_path, tgt_sha = fx.inputs[target]
        exp_path, exp_sha = fx.inputs[export]
        out = fx.out(out_name or f'out-{mode}-{len(fx.inputs)}')
        argv = [mode, '--out-dir', out, '--plan', plan_path, '--plan-sha256', plan_sha or plan_digest,
                '--current-windows', cur_path, '--current-windows-sha256', cur_sha,
                '--target-windows', tgt_path, '--target-windows-sha256', tgt_sha,
                '--schedule-export', exp_path, '--schedule-export-sha256', exp_sha, '--now-ts', UNIT.NOW_TS]
        code, stdout, stderr = self.run_wo(argv + list(extra))
        return code, stdout, stderr, Path(out)

    def add_period_inputs(self, mutate_state=None):
        """The schedule before the period change (48-hour windows and its export) and the 4-hour windows."""
        before = copy.deepcopy(self.ctx.windows)
        before['interval_seconds'] = 172800
        identity = gen.schedule_identity(self.ctx.plan, before)
        state = copy.deepcopy(self.ctx.state)
        state['identity'] = identity
        if mutate_state is not None:
            mutate_state(state)
        self.put('windows-48h.json', planlib.encode_document(before))
        self.put('windows-4h.json', planlib.encode_document(self.ctx.windows))
        self.put_export('export-48h.json', identity, state)
        return identity, state

    def period_forward(self, out_name, extra=('--collector-state-rows', '150')):
        return self.transition('forward', current='windows-48h.json', target='windows-4h.json',
                               export='export-48h.json', out_name=out_name, extra=extra)

    def assert_idle_lanes_on_grid(self, state, original, seconds):
        """Every idle lane is the first slot of the target grid at or after the change time."""
        period = seconds * 1_000_000
        now = gen.parse_ts_micros(UNIT.NOW_TS)
        epoch = planlib.parse_ts(self.ctx.windows['schedule_epoch'])
        idle = 0
        for index, (record, before) in enumerate(zip(state['targets'], original['targets'])):
            for name, backfill in (('observation', False), ('backfill', True)):
                lane, old = record[name], before[name]
                if old['continuation'] or old['complete']:
                    self.assertEqual(lane, old)
                    continue
                idle += 1
                first = planlib.phase_first(epoch, index, 150, backfill, period)
                self.assertGreaterEqual(lane['next_due'], now)
                self.assertLess(lane['next_due'], now + period)
                self.assertEqual((lane['next_due'] - first) % period, 0)
                self.assertEqual(dict(lane, next_due=0), dict(old, next_due=0))
        return idle

    def add_v10(self):
        """Creates windows v10 through the tool itself and registers it as an input."""
        code, _, stderr, out = self.make_windows(NEW_GAP, out_name='out-v10')
        self.assertEqual(code, 0, stderr)
        data = (out / WO.WINDOWS_V10_NAME).read_bytes()
        self.ctx.fx.inputs['windows-v10.json'] = (str(out / WO.WINDOWS_V10_NAME), sha(data))
        return out

    def put_export(self, name, identity, state):
        doc = {'schedule_sha256': identity, 'source_team_id': TEAM, 'state_json': state,
               'state_md5': UNIT.EXPORT_MD5}
        return self.put(name, owner.encode_document(doc))

    def mode_of(self, path):
        return stat.S_IMODE(os.stat(path).st_mode)

    # --- make-windows -------------------------------------------------------------------------

    def test_make_windows_changes_only_the_turn_gap(self):
        code, stdout, stderr, out = self.make_windows(NEW_GAP)
        self.assertEqual(code, 0, stderr)
        written = out / WO.WINDOWS_V10_NAME
        doc = json.loads(written.read_text(encoding='utf-8'))
        base = self.ctx.windows
        self.assertEqual(doc[WO.ONLY_CHANGED_KEY], NEW_GAP)
        for key in base:
            if key != WO.ONLY_CHANGED_KEY:
                self.assertEqual(doc[key], base[key], key)
        self.assertEqual(set(doc), set(base))
        planlib.validate_windows_document(doc, self.ctx.plan, self.ctx.plan_sha,
                                          gen.parse_ts_micros(UNIT.NOW_TS))
        self.assertEqual(self.mode_of(written), 0o600)
        self.assertNotEqual(gen.schedule_identity(self.ctx.plan, doc), self.ctx.identity)

    def test_make_windows_stdout_and_receipt_carry_counts_and_hashes_only(self):
        code, stdout, stderr, out = self.make_windows(NEW_GAP)
        self.assertEqual(code, 0, stderr)
        receipt = (out / WO.MAKE_RECEIPT_NAME).read_text(encoding='utf-8')
        for text in (stdout, receipt):
            self.assertNotIn(TEAM, text)
            self.assertNotIn(self.ctx.plan['workspace_id'], text)
            self.assertNotIn(UNIT.slack_public(1), text)
            self.assertNotIn(UNIT.channel_uuid(1), text)

    def test_make_windows_refuses_out_of_range_values_and_writes_nothing(self):
        # 14400 s / 150 targets = 96 s, so 97 is the first value above the period bound.
        cases = {
            9: 'windows_turn_gap_range',
            3601: 'windows_turn_gap_range',
            97: 'windows_turn_gap_exceeds_period',
            OLD_GAP: 'window_only_no_change',
        }
        for gap, code_text in cases.items():
            with self.subTest(gap=gap):
                code, stdout, stderr, out = self.make_windows(gap, out_name=f'out-bad-{gap}')
                self.assertEqual(code, 2)
                self.assertIn(code_text, stderr)
                self.assertEqual(list(out.iterdir()), [])

    def test_make_windows_refuses_a_continuation_gap_below_the_new_turn_gap(self):
        base = self.windows_copy(lambda d: None)
        base_doc = json.loads(base.decode('utf-8'))
        # The period bound (14400 / targets) leaves room only for a small turn gap, so the
        # continuation gap of the base is set to the base turn gap and the new gap is one step above.
        base_doc['continuation_gap_seconds'] = OLD_GAP
        path, digest = self.put('windows-cont.json', planlib.encode_document(base_doc))
        fx = self.ctx.fx
        out = fx.out('out-cont')
        plan_path, plan_digest = fx.inputs['plan.json']
        code, _, stderr = self.run_wo(['make-windows', '--out-dir', out, '--plan', plan_path,
                                       '--plan-sha256', plan_digest, '--base-windows', path,
                                       '--base-windows-sha256', digest,
                                       '--minimum-turn-gap-seconds', str(OLD_GAP + 1),
                                       '--now-ts', UNIT.NOW_TS])
        self.assertEqual(code, 2)
        self.assertIn('windows_continuation_gap_range', stderr)

    # --- make-windows: other pacing keys ------------------------------------------------------

    def test_make_windows_changes_only_the_continuation_gap(self):
        code, stdout, stderr, out = self.make_windows_with(
            ['--continuation-gap-seconds', '120', '--out-name', 'windows-cg120.json'], 'out-cg')
        self.assertEqual(code, 0, stderr)
        written = out / 'windows-cg120.json'
        doc = json.loads(written.read_text(encoding='utf-8'))
        base = self.ctx.windows
        self.assertEqual(doc['continuation_gap_seconds'], 120)
        for key in base:
            if key != 'continuation_gap_seconds':
                self.assertEqual(doc[key], base[key], key)
        self.assertEqual(self.mode_of(written), 0o600)
        self.assertNotEqual(gen.schedule_identity(self.ctx.plan, doc), self.ctx.identity)
        result = json.loads(stdout)
        self.assertEqual(result['changed_keys'], ['continuation_gap_seconds'])
        self.assertEqual(result['base_values'], {'continuation_gap_seconds': 900})
        self.assertEqual(result['new_values'], {'continuation_gap_seconds': 120})
        self.assertEqual(result['windows_name'], 'windows-cg120.json')
        receipt = json.loads((out / WO.MAKE_RECEIPT_NAME).read_text(encoding='utf-8'))
        self.assertEqual(receipt['facts']['changed_keys'], ['continuation_gap_seconds'])
        self.assertNotIn('changed_key', receipt['facts'])
        self.assertNotIn(TEAM, stdout)
        self.assertNotIn(self.ctx.plan['workspace_id'], stdout)

    def test_make_windows_changes_several_pacing_keys_at_once(self):
        code, stdout, stderr, out = self.make_windows_with(
            ['--continuation-gap-seconds', '120', '--round-interval-seconds', '10',
             '--method-minimum-intervals-ms', '3000,60000,3000,3000,3000,3000,3000,3000'], 'out-multi')
        self.assertEqual(code, 0, stderr)
        doc = json.loads((out / WO.WINDOWS_V10_NAME).read_text(encoding='utf-8'))
        self.assertEqual(doc['continuation_gap_seconds'], 120)
        self.assertEqual(doc['round_interval_seconds'], 10)
        self.assertEqual(doc['method_minimum_intervals_ms'], [3000, 60000, 3000, 3000, 3000, 3000, 3000, 3000])
        self.assertEqual(doc['minimum_turn_gap_seconds'], OLD_GAP)
        self.assertEqual(json.loads(stdout)['changed_keys'],
                         ['continuation_gap_seconds', 'round_interval_seconds', 'method_minimum_intervals_ms'])
        # round_interval_seconds is not part of the identity; the other two are.
        self.assertNotEqual(gen.schedule_identity(self.ctx.plan, doc), self.ctx.identity)

    def test_make_windows_keeps_the_v1_receipt_fields_for_a_turn_gap_only_change(self):
        code, stdout, stderr, out = self.make_windows(NEW_GAP, out_name='out-v1-fields')
        self.assertEqual(code, 0, stderr)
        receipt = json.loads((out / WO.MAKE_RECEIPT_NAME).read_text(encoding='utf-8'))
        self.assertEqual(receipt['facts']['changed_key'], WO.ONLY_CHANGED_KEY)
        self.assertEqual(receipt['facts']['base_value'], OLD_GAP)
        self.assertEqual(receipt['facts']['new_value'], NEW_GAP)
        self.assertEqual(receipt['facts']['changed_keys'], [WO.ONLY_CHANGED_KEY])

    def test_make_windows_refuses_when_no_pacing_option_is_given(self):
        code, _, stderr, out = self.make_windows_with([], 'out-none')
        self.assertEqual(code, 2)
        self.assertIn('window_only_no_change', stderr)
        self.assertEqual(list(out.iterdir()), [])

    def test_make_windows_refuses_a_pacing_value_equal_to_the_base(self):
        code, _, stderr, out = self.make_windows_with(
            ['--continuation-gap-seconds', '900', '--round-interval-seconds', '10'], 'out-same-cg')
        self.assertEqual(code, 2)
        self.assertIn('window_only_no_change', stderr)
        self.assertEqual(list(out.iterdir()), [])

    def test_make_windows_refuses_a_continuation_gap_out_of_range(self):
        for value, text in ((str(OLD_GAP - 1), 'windows_continuation_gap_range'),
                            ('3601', 'windows_continuation_gap_range')):
            with self.subTest(value=value):
                code, _, stderr, out = self.make_windows_with(
                    ['--continuation-gap-seconds', value], 'out-cg-bad-' + value)
                self.assertEqual(code, 2)
                self.assertIn(text, stderr)
                self.assertEqual(list(out.iterdir()), [])

    def test_make_windows_refuses_a_malformed_method_interval_list(self):
        for value in ('3000,3000', '3000,60000,3000,3000,3000,3000,3000,x', ''):
            with self.subTest(value=value):
                code, _, stderr, out = self.make_windows_with(
                    ['--method-minimum-intervals-ms', value], 'out-mi-bad-%d' % len(value))
                self.assertEqual(code, 2)
                self.assertIn('method_intervals_invalid', stderr)
                self.assertEqual(list(out.iterdir()), [])

    def test_make_windows_refuses_an_out_name_that_is_not_a_json_file_name(self):
        for name in ('../windows.json', 'windows', '.hidden.json'):
            with self.subTest(name=name):
                code, _, stderr, out = self.make_windows_with(
                    ['--continuation-gap-seconds', '120', '--out-name', name], 'out-name-bad-%d' % len(name))
                self.assertEqual(code, 2)
                self.assertIn('out_name_invalid', stderr)
                self.assertEqual(list(out.iterdir()), [])

    def test_forward_carries_the_state_for_a_continuation_gap_change(self):
        code, _, stderr, out = self.make_windows_with(
            ['--continuation-gap-seconds', '120', '--out-name', 'windows-cg120.json'], 'out-cg-fwd-make')
        self.assertEqual(code, 0, stderr)
        data = (out / 'windows-cg120.json').read_bytes()
        self.ctx.fx.inputs['windows-cg120.json'] = (str(out / 'windows-cg120.json'), sha(data))
        code, stdout, stderr, out_fwd = self.transition('forward', target='windows-cg120.json', out_name='out-cg-fwd')
        self.assertEqual(code, 0, stderr)
        receipt = json.loads((out_fwd / WO.RECEIPT_NAME).read_text(encoding='utf-8'))
        self.assertEqual(receipt['facts']['changed_keys'], ['continuation_gap_seconds'])
        self.assertEqual(receipt['facts']['changed_key'], 'continuation_gap_seconds')
        self.assertEqual(receipt['facts']['current_pacing']['continuation_gap_seconds'], 900)
        self.assertEqual(receipt['facts']['target_pacing']['continuation_gap_seconds'], 120)
        self.assertEqual(receipt['facts']['current_minimum_turn_gap_seconds'], OLD_GAP)
        self.assertEqual(receipt['facts']['target_minimum_turn_gap_seconds'], OLD_GAP)
        state = read_state_csv(out_fwd / WO.STATE_CSV)
        self.assertEqual(WO.strip_identity(state), WO.strip_identity(self.ctx.state))
        self.assertEqual(state['identity'], receipt['facts']['target_identity_sha256'])
        self.assertNotEqual(state['identity'], self.ctx.identity)

    def test_make_windows_refuses_a_base_bound_to_another_plan(self):
        doc = copy.deepcopy(self.ctx.windows)
        doc['plan_sha256'] = '0' * 64
        self.put('windows-other-plan.json', planlib.encode_document(doc))
        code, _, stderr, _ = self.make_windows(NEW_GAP, base_name='windows-other-plan.json',
                                               out_name='out-other-plan')
        self.assertEqual(code, 2)
        self.assertIn('windows_plan_sha_mismatch', stderr)

    # --- forward and backward: file set, identity and the carried state -----------------------

    def test_forward_writes_the_fixed_file_set_with_mode_0600(self):
        self.add_v10()
        code, stdout, stderr, out = self.transition('forward', current='windows-v9.json',
                                                    target='windows-v10.json', out_name='out-fwd')
        self.assertEqual(code, 0, stderr)
        names = {entry.name for entry in out.iterdir()}
        self.assertEqual(names, EXPECTED_SQL | {'wo-params.csv', 'wo-schedule-state.csv',
                                                'window-cutover-dry.sql', 'window-cutover-apply.sql',
                                                WO.RECEIPT_NAME})
        for entry in out.iterdir():
            self.assertEqual(self.mode_of(entry), 0o600, entry.name)

    def test_forward_identity_replica_and_carried_state(self):
        self.add_v10()
        code, stdout, stderr, out = self.transition('forward', out_name='out-fwd2')
        self.assertEqual(code, 0, stderr)
        receipt = json.loads((out / WO.RECEIPT_NAME).read_text(encoding='utf-8'))
        v10_path = self.ctx.fx.inputs['windows-v10.json'][0]
        v10 = json.loads(Path(v10_path).read_text(encoding='utf-8'))
        expected_identity = gen.schedule_identity(self.ctx.plan, v10)
        self.assertEqual(receipt['facts']['target_identity_sha256'], expected_identity)
        self.assertEqual(receipt['facts']['current_identity_sha256'], self.ctx.identity)
        self.assertNotEqual(expected_identity, self.ctx.identity)
        state = read_state_csv(out / WO.STATE_CSV)
        self.assertEqual(state['identity'], expected_identity)
        self.assertEqual(WO.strip_identity(state), WO.strip_identity(self.ctx.state))
        self.assertEqual(receipt['counts']['targets'], 150)
        self.assertEqual(receipt['counts']['private_targets'], UNIT.NEW_PRIVATE)
        self.assertEqual(receipt['counts']['enabled_targets'], 150)
        self.assertEqual(receipt['counts']['lane_records_carried'], 300)
        self.assertEqual(receipt['counts']['lanes_blocked'], 1)
        self.assertEqual(receipt['counts']['lanes_complete'], 1)
        self.assertEqual(receipt['counts']['lanes_pending_cutoff'], 1)
        self.assertEqual(receipt['counts']['lanes_with_failures'], 1)
        self.assertEqual(receipt['facts']['target_minimum_turn_gap_seconds'], NEW_GAP)
        self.assertEqual(receipt['facts']['current_minimum_turn_gap_seconds'], OLD_GAP)

    def test_forward_stdout_has_counts_and_hashes_only(self):
        self.add_v10()
        code, stdout, stderr, out = self.transition('forward', out_name='out-fwd3')
        self.assertEqual(code, 0, stderr)
        result = json.loads(stdout)
        self.assertEqual(set(result), {'counts', 'validation', 'target_identity_sha256'})
        for name in (TEAM, self.ctx.plan['workspace_id'], UNIT.slack_public(1), UNIT.channel_uuid(1)):
            self.assertNotIn(name, stdout)
            self.assertNotIn(name, stderr)

    def test_generated_sql_touches_only_the_schedule_table(self):
        self.add_v10()
        code, _, stderr, out = self.transition('forward', out_name='out-fwd4')
        self.assertEqual(code, 0, stderr)
        for name in EXPECTED_SQL:
            text = (out / name).read_text(encoding='utf-8')
            self.assertIsNone(WO._ADMISSION_WRITE.search(text), name)
            self.assertIsNone(re.search(r'\b(UPDATE|INSERT\s+INTO|DELETE\s+FROM|ALTER\s+TABLE)\s+'
                                        r'(public\.)?(collection_targets|channels|workspace_directory_targets|'
                                        r'private_channel_policies)\b', text, re.IGNORECASE), name)
            self.assertIsNone(re.search(r'\bALTER\b', text, re.IGNORECASE), name)
        schedule = (out / 'wo-schedule.sql').read_text(encoding='utf-8')
        self.assertEqual(len(re.findall(r'DELETE FROM public\.public_collector_schedule', schedule)), 1)
        self.assertEqual(len(re.findall(r'INSERT INTO public\.public_collector_schedule', schedule)), 1)
        precheck = (out / 'wo-precheck.sql').read_text(encoding='utf-8')
        self.assertIn('pg_try_advisory_xact_lock', precheck)
        self.assertNotIn('pg_try_advisory_lock(', precheck)
        self.assertEqual(len(re.findall(r'\bUPDATE\b', ''.join((out / n).read_text(encoding='utf-8')
                                                              for n in EXPECTED_SQL))), 0)

    def test_schedule_delete_is_keyed_on_the_old_identity_and_state_md5(self):
        self.add_v10()
        code, _, stderr, out = self.transition('forward', out_name='out-keyed')
        self.assertEqual(code, 0, stderr)
        schedule = (out / 'wo-schedule.sql').read_text(encoding='utf-8')
        self.assertIn('AND s.schedule_sha256 = c.old_identity AND md5(s.state_json::text) = c.old_state_md5;',
                      schedule)
        self.assertIn("IF removed <> 1 THEN", schedule)
        precheck = (out / 'wo-precheck.sql').read_text(encoding='utf-8')
        self.assertIn("md5(s.state_json::text) = c.old_state_md5", precheck)
        self.assertIn("RAISE EXCEPTION 'wo_precheck_collector_running'", precheck)

    def test_runner_files_order_and_finish_lines(self):
        self.add_v10()
        code, _, stderr, out = self.transition('forward', out_name='out-fwd5')
        self.assertEqual(code, 0, stderr)
        dry = (out / 'window-cutover-dry.sql').read_text(encoding='utf-8')
        apply = (out / 'window-cutover-apply.sql').read_text(encoding='utf-8')
        includes = re.findall(r'^\\i (\S+)$', dry, re.MULTILINE)
        self.assertEqual(includes, WO.WO_ORDER)
        self.assertEqual(includes, re.findall(r'^\\i (\S+)$', apply, re.MULTILINE))
        self.assertEqual(dry.strip().splitlines()[-1], 'ROLLBACK;')
        self.assertEqual(apply.strip().splitlines()[-1], 'COMMIT;')
        self.assertIn('BEGIN;', dry)

    def test_backward_refuses_the_export_taken_before_forward(self):
        self.add_v10()
        self.put_export('export-before-forward.json', self.ctx.identity, self.ctx.state)
        code, _, stderr, out = self.transition('backward', current='windows-v10.json',
                                               target='windows-v9.json', export='export-before-forward.json',
                                               out_name='out-back-old')
        self.assertEqual(code, 2)
        self.assertIn('replica_identity_mismatch_with_export', stderr)
        self.assertEqual(list(out.iterdir()), [])

    def test_backward_writes_the_rollback_names_from_the_forward_export(self):
        self.add_v10()
        code, _, stderr, out_fwd = self.transition('forward', out_name='out-bn-fwd')
        self.assertEqual(code, 0, stderr)
        forward_state = read_state_csv(out_fwd / WO.STATE_CSV)
        self.put_export('export-bn.json', forward_state['identity'], forward_state)
        code, _, stderr, out = self.transition('backward', current='windows-v10.json',
                                               target='windows-v9.json', export='export-bn.json',
                                               out_name='out-back')
        self.assertEqual(code, 0, stderr)
        self.assertTrue((out / 'window-rollback-dry.sql').exists())
        self.assertTrue((out / 'window-rollback-apply.sql').exists())
        self.assertFalse((out / 'window-cutover-dry.sql').exists())

    def test_round_trip_returns_the_original_identity_and_state(self):
        self.add_v10()
        code, _, stderr, out_fwd = self.transition('forward', out_name='out-rt-fwd')
        self.assertEqual(code, 0, stderr)
        forward_state = read_state_csv(out_fwd / WO.STATE_CSV)
        forward_identity = forward_state['identity']
        self.put_export('export-rt.json', forward_identity, forward_state)
        code, _, stderr, out_back = self.transition('backward', current='windows-v10.json',
                                                    target='windows-v9.json', export='export-rt.json',
                                                    out_name='out-rt-back')
        self.assertEqual(code, 0, stderr)
        back_state = read_state_csv(out_back / WO.STATE_CSV)
        self.assertEqual(back_state, self.ctx.state)
        receipt = json.loads((out_back / WO.RECEIPT_NAME).read_text(encoding='utf-8'))
        self.assertEqual(receipt['facts']['target_identity_sha256'], self.ctx.identity)

    def test_progress_made_after_forward_is_kept_by_backward(self):
        self.add_v10()
        code, _, stderr, out_fwd = self.transition('forward', out_name='out-prog-fwd')
        self.assertEqual(code, 0, stderr)
        forward_state = read_state_csv(out_fwd / WO.STATE_CSV)
        progressed = copy.deepcopy(forward_state)
        progressed['sequence'] = forward_state['sequence'] + 3
        progressed['next_turn'] = forward_state['next_turn'] + 1_000_000
        progressed['last_clock'] = forward_state['last_clock'] + 5_000_000
        lane = progressed['targets'][0]['observation']
        lane['last_sequence'] = progressed['sequence']
        lane['next_due'] = lane['next_due'] + 900_000_000
        ids = [t['channel_id'] for t in gen.sorted_plan_targets(self.ctx.plan)]
        gen.validate_state(progressed, ids, forward_state['identity'])
        self.put_export('export-prog.json', forward_state['identity'], progressed)
        code, _, stderr, out_back = self.transition('backward', current='windows-v10.json',
                                                    target='windows-v9.json', export='export-prog.json',
                                                    out_name='out-prog-back')
        self.assertEqual(code, 0, stderr)
        restored = read_state_csv(out_back / WO.STATE_CSV)
        self.assertEqual(restored['sequence'], progressed['sequence'])
        self.assertEqual(restored['next_turn'], progressed['next_turn'])
        self.assertEqual(restored['last_clock'], progressed['last_clock'])
        self.assertEqual(restored['targets'], progressed['targets'])
        self.assertEqual(restored['identity'], self.ctx.identity)

    # --- period change ------------------------------------------------------------------------

    def test_make_windows_changes_only_the_period(self):
        self.add_period_inputs()
        code, stdout, stderr, out = self.make_windows_with(['--interval-seconds', '14400'], 'out-period',
                                                           base_name='windows-48h.json')
        self.assertEqual(code, 0, stderr)
        self.assertEqual(json.loads(stdout)['changed_keys'], ['interval_seconds'])
        doc = json.loads((out / WO.WINDOWS_V10_NAME).read_text(encoding='utf-8'))
        self.assertEqual(doc, self.ctx.windows)
        code, _, stderr, out = self.make_windows_with(['--interval-seconds', '3600'], 'out-period-bad',
                                                      base_name='windows-48h.json')
        self.assertEqual(code, 2)
        self.assertIn('windows_interval', stderr)
        self.assertEqual(list(out.iterdir()), [])

    def test_period_change_writes_the_collector_state_rewrite_before_the_schedule(self):
        self.add_period_inputs()
        code, stdout, stderr, out = self.period_forward('out-period-files')
        self.assertEqual(code, 0, stderr)
        names = {entry.name for entry in out.iterdir()}
        self.assertEqual(names, EXPECTED_SQL | {'wo-collector.sql', 'wo-params.csv', 'wo-schedule-state.csv',
                                                'window-cutover-dry.sql', 'window-cutover-apply.sql',
                                                WO.RECEIPT_NAME})
        for runner in ('window-cutover-dry.sql', 'window-cutover-apply.sql'):
            includes = re.findall(r'^\\i (\S+)$', (out / runner).read_text(encoding='utf-8'), re.MULTILINE)
            self.assertEqual(includes, ['wo-prelude.sql', 'wo-precheck.sql', 'wo-collector.sql',
                                        'wo-schedule.sql', 'wo-final.sql'])
        with open(out / 'wo-params.csv', newline='', encoding='utf-8') as handle:
            params = {row['name']: row['value'] for row in csv.DictReader(handle)}
        self.assertEqual(params['old_interval_micros'], '172800000000')
        self.assertEqual(params['new_interval_micros'], '14400000000')
        self.assertEqual(params['expected_collector_state_rows'], '150')

    def test_period_change_moves_idle_lanes_to_the_new_grid(self):
        _, original = self.add_period_inputs()
        code, stdout, stderr, out = self.period_forward('out-period-grid')
        self.assertEqual(code, 0, stderr)
        state = read_state_csv(out / WO.STATE_CSV)
        idle = self.assert_idle_lanes_on_grid(state, original, 14400)
        self.assertEqual(idle, 298)
        for key in ('next_turn', 'last_clock', 'sequence'):
            self.assertEqual(state[key], original[key], key)
        receipt = json.loads((out / WO.RECEIPT_NAME).read_text(encoding='utf-8'))
        self.assertEqual(receipt['counts']['lanes_regridded'], 298)
        self.assertEqual(receipt['counts']['collector_state_rows'], 150)
        self.assertEqual(receipt['facts']['current_interval_seconds'], 172800)
        self.assertEqual(receipt['facts']['target_interval_seconds'], 14400)
        self.assertTrue(receipt['facts']['state_carried_except_identity_and_idle_next_due'])
        self.assertNotIn('state_carried_except_identity', receipt['facts'])
        self.assertEqual(json.loads(stdout)['counts']['lanes_regridded'], 298)

    def test_period_change_keeps_a_later_backoff(self):
        later = gen.parse_ts_micros(UNIT.NOW_TS) + 20_000 * 1_000_000

        def failed_far_ahead(state):
            state['targets'][8]['observation']['next_due'] = later

        self.add_period_inputs(failed_far_ahead)
        code, _, stderr, out = self.period_forward('out-period-backoff')
        self.assertEqual(code, 0, stderr)
        lane = read_state_csv(out / WO.STATE_CSV)['targets'][8]['observation']
        self.assertEqual((lane['next_due'], lane['failures']), (later, 2))

    def test_period_rollback_returns_the_idle_lanes_to_the_old_grid(self):
        identity48, _ = self.add_period_inputs()
        code, _, stderr, out = self.period_forward('out-period-there')
        self.assertEqual(code, 0, stderr)
        after = read_state_csv(out / WO.STATE_CSV)
        self.put_export('export-4h.json', after['identity'], after)
        code, _, stderr, back = self.transition('backward', current='windows-4h.json', target='windows-48h.json',
                                                export='export-4h.json', out_name='out-period-back',
                                                extra=('--collector-state-rows', '150'))
        self.assertEqual(code, 0, stderr)
        restored = read_state_csv(back / WO.STATE_CSV)
        self.assertEqual(restored['identity'], identity48)
        self.assertEqual(self.assert_idle_lanes_on_grid(restored, after, 172800), 298)
        self.assertTrue((back / 'window-rollback-apply.sql').is_file())
        params = (back / 'wo-params.csv').read_text(encoding='utf-8')
        self.assertIn('old_interval_micros,14400000000', params)
        self.assertIn('new_interval_micros,172800000000', params)

    def test_period_change_needs_a_collector_state_row_count_within_the_targets(self):
        self.add_period_inputs()
        for number, extra in enumerate(((), ('--collector-state-rows', '0'), ('--collector-state-rows', '151'))):
            with self.subTest(extra=extra):
                code, _, stderr, out = self.period_forward(f'out-period-rows-{number}', extra=extra)
                self.assertEqual(code, 2)
                self.assertIn('collector_state_rows_invalid', stderr)
                self.assertEqual(list(out.iterdir()), [])

    def test_a_pacing_change_refuses_a_collector_state_row_count(self):
        self.add_v10()
        code, _, stderr, out = self.transition('forward', out_name='out-pacing-rows',
                                               extra=('--collector-state-rows', '150'))
        self.assertEqual(code, 2)
        self.assertIn('collector_state_rows_without_period_change', stderr)
        self.assertEqual(list(out.iterdir()), [])

    # --- refusals -----------------------------------------------------------------------------

    def test_refuses_a_change_other_than_the_turn_gap(self):
        self.add_v10()
        self.put('windows-overlap.json', self.windows_copy(
            lambda d: d.update({'overlap_seconds': d['overlap_seconds'] + 1, 'minimum_turn_gap_seconds': NEW_GAP})))
        code, _, stderr, out = self.transition('forward', target='windows-overlap.json', out_name='out-overlap')
        self.assertEqual(code, 2)
        self.assertIn('window_only_other_change', stderr)
        self.assertEqual(list(out.iterdir()), [])

    def test_refuses_a_target_window_change(self):
        self.put('windows-enabled.json', self.windows_copy(
            lambda d: (d['targets'][0].update({'enabled': False}),
                       d.update({'minimum_turn_gap_seconds': NEW_GAP}))))
        code, _, stderr, out = self.transition('forward', target='windows-enabled.json', out_name='out-enabled')
        self.assertEqual(code, 2)
        self.assertIn('window_only_targets_changed', stderr)

    def test_refuses_an_unchanged_turn_gap(self):
        code, _, stderr, out = self.transition('forward', target='windows-v9.json', out_name='out-same')
        self.assertEqual(code, 2)
        self.assertIn('window_only_no_change', stderr)

    def test_refuses_current_windows_bound_to_another_plan(self):
        self.add_v10()
        # The identity does not include plan_sha256, so only the windows validation catches this.
        self.put('windows-v9-badsha.json', self.windows_copy(lambda d: d.update({'plan_sha256': '0' * 64})))
        code, _, stderr, out = self.transition('forward', current='windows-v9-badsha.json',
                                               out_name='out-badsha')
        self.assertEqual(code, 2)
        self.assertIn('windows_plan_sha_mismatch', stderr)
        self.assertEqual(list(out.iterdir()), [])

    def test_refuses_an_export_that_does_not_match_the_current_windows(self):
        self.add_v10()
        # forward expects the export of v9. Passing v10 as the current windows must not match it.
        code, _, stderr, out = self.transition('forward', current='windows-v10.json',
                                               target='windows-v9.json', out_name='out-mismatch')
        self.assertEqual(code, 2)
        self.assertIn('replica_identity_mismatch_with_export', stderr)

    def test_refuses_an_export_with_a_different_identity(self):
        self.add_v10()
        self.put_export('export-wrong.json', '0' * 64, self.ctx.state)
        code, _, stderr, out = self.transition('forward', export='export-wrong.json', out_name='out-wrong')
        self.assertEqual(code, 2)
        self.assertIn('replica_identity_mismatch_with_export', stderr)

    def test_refuses_windows_bound_to_a_different_plan(self):
        self.add_v10()
        other = copy.deepcopy(self.ctx.plan)
        other['targets'] = other['targets'][:-1]
        self.put('plan-other.json', planlib.encode_document(other))
        code, _, stderr, out = self.transition('forward', plan_name='plan-other.json', out_name='out-plan2')
        self.assertEqual(code, 2)
        self.assertIn('windows_plan_sha_mismatch', stderr)
        self.assertEqual(list(out.iterdir()), [])

    def test_refuses_an_output_directory_inside_the_repository(self):
        self.add_v10()
        inside = str(ROOT / 'does-not-exist-window-only')
        plan_path, plan_digest = self.ctx.fx.inputs['plan.json']
        cur_path, cur_sha = self.ctx.fx.inputs['windows-v9.json']
        tgt_path, tgt_sha = self.ctx.fx.inputs['windows-v10.json']
        exp_path, exp_sha = self.ctx.fx.inputs['export-v9.json']
        code, _, stderr = self.run_wo(['forward', '--out-dir', inside, '--plan', plan_path,
                                       '--plan-sha256', plan_digest, '--current-windows', cur_path,
                                       '--current-windows-sha256', cur_sha, '--target-windows', tgt_path,
                                       '--target-windows-sha256', tgt_sha, '--schedule-export', exp_path,
                                       '--schedule-export-sha256', exp_sha, '--now-ts', UNIT.NOW_TS])
        self.assertEqual(code, 2)
        self.assertIn('output_inside_repository', stderr)
        self.assertFalse(os.path.exists(inside))

    def test_refuses_to_overwrite_an_existing_output(self):
        self.add_v10()
        code, _, stderr, out = self.transition('forward', out_name='out-twice')
        self.assertEqual(code, 0, stderr)
        code, _, stderr = self.run_wo(['forward', '--out-dir', str(out),
                                       '--plan', self.ctx.fx.inputs['plan.json'][0],
                                       '--plan-sha256', self.ctx.fx.inputs['plan.json'][1],
                                       '--current-windows', self.ctx.fx.inputs['windows-v9.json'][0],
                                       '--current-windows-sha256', self.ctx.fx.inputs['windows-v9.json'][1],
                                       '--target-windows', self.ctx.fx.inputs['windows-v10.json'][0],
                                       '--target-windows-sha256', self.ctx.fx.inputs['windows-v10.json'][1],
                                       '--schedule-export', self.ctx.fx.inputs['export-v9.json'][0],
                                       '--schedule-export-sha256', self.ctx.fx.inputs['export-v9.json'][1],
                                       '--now-ts', UNIT.NOW_TS])
        self.assertEqual(code, 2)
        self.assertIn('output_exists', stderr)

    def test_identity_matches_the_existing_identity_command(self):
        self.add_v10()
        code, _, stderr, out = self.transition('forward', out_name='out-ident')
        self.assertEqual(code, 0, stderr)
        receipt = json.loads((out / WO.RECEIPT_NAME).read_text(encoding='utf-8'))
        v10_path, v10_sha = self.ctx.fx.inputs['windows-v10.json']
        plan_path, plan_sha = self.ctx.fx.inputs['plan.json']
        out_buffer = io.StringIO()
        with contextlib.redirect_stdout(out_buffer), contextlib.redirect_stderr(io.StringIO()):
            status = gen.main(['identity', '--plan', plan_path, '--plan-sha256', plan_sha,
                               '--windows', v10_path, '--windows-sha256', v10_sha, '--now-ts', UNIT.NOW_TS])
        self.assertEqual(status, 0)
        printed = json.loads(out_buffer.getvalue())
        self.assertEqual(printed['schedule_identity_sha256'], receipt['facts']['target_identity_sha256'])


class WindowOnlySqlCheckTests(unittest.TestCase):
    def test_every_generated_file_passes_its_allowlist(self):
        for direction in ('forward', 'backward'):
            texts = WO.assemble(direction)
            for name, text in texts.items():
                allowed = WO.WO_ALLOWED.get(name, WO.WO_ALLOWED['runner.sql'])
                self.assertEqual(gen.static_check(text, allowed), [], name)

    def test_the_period_change_files_pass_their_allowlist(self):
        texts = WO.assemble('forward', True)
        self.assertIn('wo-collector.sql', texts)
        self.assertNotIn('wo-collector.sql', WO.assemble('forward'))
        for name, text in texts.items():
            allowed = WO.WO_ALLOWED.get(name, WO.WO_ALLOWED['runner.sql'])
            self.assertEqual(gen.static_check(text, allowed), [], name)

    def test_the_collector_state_update_is_allowed_only_in_its_own_file(self):
        statement = 'UPDATE public.collector_channel_state AS s SET state_json = s.state_json;\n'
        self.assertEqual(gen.static_check(statement, WO.WO_ALLOWED['wo-collector.sql']), [])
        for name in ('wo-schedule.sql', 'wo-precheck.sql', 'runner.sql'):
            self.assertIn('statement_not_allowed', gen.static_check(statement, WO.WO_ALLOWED[name]), name)
        self.assertIn('statement_not_allowed', gen.static_check(
            'DELETE FROM public.collector_channel_state;\n', WO.WO_ALLOWED['wo-collector.sql']))

    def test_an_admission_write_is_rejected(self):
        text = "UPDATE public.public_collection_target_admissions SET collection_plan_sha256 = 'x';\n"
        self.assertIn('statement_not_allowed', gen.static_check(text, WO.WO_ALLOWED['wo-schedule.sql']))
        self.assertIsNotNone(WO._ADMISSION_WRITE.search(text))

    def test_an_admission_insert_or_delete_is_rejected_in_the_schedule_file(self):
        for text in ("INSERT INTO public.public_collection_target_admissions (workspace_id) SELECT 1;\n",
                     "DELETE FROM public.public_collection_target_admissions;\n"):
            with self.subTest(text=text):
                codes = gen.static_check(text, WO.WO_ALLOWED['wo-schedule.sql'])
                self.assertTrue(codes)

    def test_target_and_channel_writes_are_rejected(self):
        for text in ("UPDATE public.collection_targets SET enabled = false;\n",
                     "DELETE FROM public.channels;\n",
                     "INSERT INTO public.private_channel_policies (workspace_id) VALUES (1);\n"):
            with self.subTest(text=text):
                self.assertTrue(gen.static_check(text, WO.WO_ALLOWED['wo-schedule.sql']))

    def test_alter_and_drop_are_rejected(self):
        self.assertIn('alter_not_allowed', gen.static_check(
            'ALTER TABLE public.public_collector_schedule DISABLE TRIGGER x;\n', WO.WO_ALLOWED['wo-schedule.sql']))
        self.assertTrue(gen.static_check('DROP TABLE public.public_collector_schedule;\n',
                                         WO.WO_ALLOWED['wo-schedule.sql']))

    def test_a_schedule_delete_is_the_only_delete_allowed(self):
        self.assertEqual(gen.static_check(
            'DELETE FROM public.public_collector_schedule AS s WHERE s.workspace_id = 1;\n',
            WO.WO_ALLOWED['wo-schedule.sql']), [])
        self.assertTrue(gen.static_check('DELETE FROM public.public_collector_schedule;\n',
                                         WO.WO_ALLOWED['wo-precheck.sql']))


class WindowOnlyRuleTests(unittest.TestCase):
    def test_pacing_keys_are_the_only_keys_allowed_to_change(self):
        base = {key: 1 for key in planlib.WINDOWS_KEYS}
        base['targets'] = [{'channel_id': 'a'}]
        for key in WO.PACING_KEYS:
            with self.subTest(key=key):
                target = dict(base, **{key: 2})
                WO.check_window_only(base, target)
                self.assertEqual(WO.changed_keys(base, target), [key])
        target = dict(base, interval_seconds=2)
        WO.check_window_only(base, target)
        self.assertEqual(WO.changed_keys(base, target), ['interval_seconds'])
        target = dict(base, minimum_turn_gap_seconds=2)
        for key in planlib.WINDOWS_KEYS - set(WO.CHANGEABLE_KEYS) - {'targets'}:
            changed = dict(target, **{key: 9})
            with self.subTest(key=key):
                with self.assertRaises(WO.gen.Rejected) as caught:
                    WO.check_window_only(base, changed)
                self.assertEqual(caught.exception.args[0], 'window_only_other_change')
        with self.assertRaises(WO.gen.Rejected) as caught:
            WO.check_window_only(base, dict(base))
        self.assertEqual(caught.exception.args[0], 'window_only_no_change')
        self.assertEqual(set(WO.PACING_KEYS) <= planlib.WINDOWS_KEYS, True)

    def test_strip_identity_keeps_everything_else(self):
        state = {'version': 1, 'identity': 'a', 'next_turn': 3, 'targets': []}
        self.assertEqual(WO.strip_identity(state), {'version': 1, 'next_turn': 3, 'targets': []})


if __name__ == '__main__':
    unittest.main()
