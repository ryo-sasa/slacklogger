"""PostgreSQL end-to-end tests for the window-only change (minimum turn gap), synthetic data only.

Runs only on a disposable test cluster (never the production database or unit). Skipped unless the
variables of test_e2e_postgres.py are set (PSQL, ADMIN_DSN, OWNER_DSN, TEST_ROOT). Values are never
printed; test output carries counts and booleans only.

The state is built through the reviewed owner generators: the old 140-target state, then the
150-target cutover (test_e2e_postgres.py helpers), then the window-only change on top of it.
Test order matters (names run in order on one fresh database).
Run: python3 -B -m unittest discover -s tests/plan-migration -v
"""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import time
import unittest
import uuid

ROOT = Path(__file__).resolve().parents[2]
WO_SCRIPT = ROOT / 'scripts' / 'generate_window_only_migration.py'


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


E2E = _load('test_e2e_postgres', Path(__file__).with_name('test_e2e_postgres.py'))
WO = _load('generate_window_only_migration', WO_SCRIPT)
gen = E2E.gen
planlib = E2E.planlib
UNIT = E2E.UNIT
TEAM = E2E.TEAM
SKIP_REASON = 'set SLACKLOGGER_PLAN_MIGRATION_PSQL, _ADMIN_DSN, _OWNER_DSN, _TEST_ROOT to run'
NEW_GAP = 30


def sha(data):
    return hashlib.sha256(data).hexdigest()


def now_ts():
    return f'{int(time.time())}.000000'


def progressed(state, identity):
    """A collector commit under the same identity: sequence, clock and one lane move forward."""
    doc = json.loads(json.dumps(state))
    doc['sequence'] = state['sequence'] + 2
    doc['next_turn'] = state['next_turn'] + 1_000_000
    doc['last_clock'] = state['last_clock'] + 5_000_000
    lane = doc['targets'][0]['observation']
    lane['last_sequence'] = doc['sequence']
    lane['next_due'] = lane['next_due'] + 900_000_000
    doc['identity'] = identity
    return doc


@unittest.skipUnless(E2E.PSQL and E2E.ADMIN_DSN and E2E.OWNER_DSN and E2E.TEST_ROOT, SKIP_REASON)
class WindowOnlyEndToEnd(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.root = Path(tempfile.mkdtemp(prefix='window-only-e2e-', dir=E2E.TEST_ROOT))
        os.chmod(cls.root, 0o700)
        cls.database = 'window_only_' + uuid.uuid4().hex[:12]
        cls.dsn = E2E.with_database(E2E.OWNER_DSN, cls.database)
        cls.app_dsn = E2E.with_database(E2E.APP_DSN, cls.database) if E2E.APP_DSN else ''
        E2E.psql(E2E.ADMIN_DSN, command=f'CREATE DATABASE {cls.database} OWNER slacklogger_owner')
        cls.run_owner = staticmethod(E2E.PlanMigrationEndToEnd.run_owner)
        # Applies migrations 0001-0022 and the old 140-target state (owner generator, dry then apply).
        E2E.PlanMigrationEndToEnd.seed_old_state.__func__(cls)

    @classmethod
    def tearDownClass(cls):
        try:
            E2E.psql(E2E.ADMIN_DSN, command=f'DROP DATABASE IF EXISTS {cls.database} WITH (FORCE)', check=False)
        finally:
            shutil.rmtree(cls.root, ignore_errors=True)

    # --- helpers ----------------------------------------------------------------------------------

    def snapshot(self):
        """Counts and digests of every table the window-only change must not touch, plus the schedule count."""
        return E2E.query(self.dsn, (
            "SELECT concat_ws('|',"
            " (SELECT md5(coalesce(string_agg(a::text, chr(10) ORDER BY a.workspace_id, a.channel_id), ''))"
            "   FROM public_collection_target_admissions a),"
            " (SELECT md5(coalesce(string_agg(t::text, chr(10) ORDER BY t.workspace_id, t.channel_id), ''))"
            "   FROM collection_targets t),"
            " (SELECT md5(coalesce(string_agg(c::text, chr(10) ORDER BY c.id), '')) FROM channels c),"
            " (SELECT md5(coalesce(string_agg(p::text, chr(10) ORDER BY p.workspace_id), ''))"
            "   FROM private_channel_policies p),"
            " (SELECT md5(coalesce(string_agg(d::text, chr(10) ORDER BY d.workspace_id, d.channel_id), ''))"
            "   FROM workspace_directory_targets d),"
            " (SELECT count(*) FROM public_collector_schedule),"
            " (SELECT tgenabled FROM pg_trigger WHERE tgname = 'public_collection_target_admission_guard'))"))

    def schedule_export(self):
        text = E2E.query(self.dsn, (
            "SELECT json_build_object('schedule_sha256', schedule_sha256, 'source_team_id', source_team_id,"
            " 'state_json', state_json, 'state_md5', md5(state_json::text))::text FROM public_collector_schedule"))
        return json.loads(text)

    def write_private(self, name, data):
        path = self.root / name
        path.write_bytes(data)
        os.chmod(path, 0o600)
        return str(path), sha(data)

    def load_json(self, path):
        return json.loads(Path(path).read_text(encoding='utf-8'))

    def collector_load(self):
        """Replays the collector's PgSchedulePersistence::load: team and identity must match, and the state
        must validate against the frozen plan and the windows (identity replica, lane rules)."""
        row = json.loads(E2E.query(self.dsn, (
            "SELECT json_build_object('team', source_team_id, 'identity', schedule_sha256,"
            " 'state', state_json)::text FROM public_collector_schedule"
            f" WHERE workspace_id = '{self.plan150['workspace_id']}'")))
        return row

    def expect_loadable(self, windows_path):
        row = self.collector_load()
        windows = self.load_json(windows_path)
        identity = gen.schedule_identity(self.plan150, windows)
        self.assertEqual(row['team'], TEAM)
        self.assertEqual(row['identity'], identity)
        ids = [t['channel_id'] for t in gen.sorted_plan_targets(self.plan150)]
        gen.validate_state(row['state'], ids, identity)
        return identity, row['state']

    def generate(self, mode, out_name, current, target, export_path, extra=()):
        out = self.root / out_name
        out.mkdir(mode=0o700)
        plan_path = self.plan150_path
        argv = [mode, '--out-dir', str(out), '--plan', plan_path, '--plan-sha256', self.plan150_sha,
                '--current-windows', current[0], '--current-windows-sha256', current[1],
                '--target-windows', target[0], '--target-windows-sha256', target[1],
                '--schedule-export', export_path[0], '--schedule-export-sha256', export_path[1],
                '--now-ts', now_ts()]
        code = WO.main(argv + list(extra))
        self.assertEqual(code, 0, f'{mode} generation rejected')
        return out

    def run_file(self, directory, name, check=True):
        code, _ = E2E.psql(self.dsn, file=directory / name, cwd=directory, check=False)
        if check:
            self.assertEqual(code, 0, name)
        return code

    def collector_rows(self):
        """Whole-row digest, the digest without the period, and the periods with their row counts."""
        whole = E2E.query(self.dsn, (
            "SELECT md5(coalesce(string_agg(s::text, chr(10) ORDER BY s.channel_id), ''))"
            " FROM collector_channel_state s"))
        rest = E2E.query(self.dsn, (
            "SELECT md5(coalesce(string_agg(concat_ws('|', s.channel_id, s.source_team_id, s.source_channel_id,"
            " s.fence_epoch, s.state_version, (s.state_json #- '{config,interval_micros}')::text,"
            " s.created_at, s.updated_at), chr(10) ORDER BY s.channel_id), '')) FROM collector_channel_state s"))
        periods = E2E.query(self.dsn, (
            "SELECT coalesce(string_agg(p || ':' || n, ',' ORDER BY p), '') FROM ("
            " SELECT coalesce(state_json #>> '{config,interval_micros}', 'none') AS p, count(*) AS n"
            " FROM collector_channel_state GROUP BY 1) q"))
        return whole, rest, periods

    def export_input(self, name):
        return self.write_private(name, (json.dumps(self.schedule_export()) + '\n').encode())

    def windows_with_period(self, seconds):
        windows = self.load_json(self.windows_v9[0])
        windows['interval_seconds'] = seconds
        return self.write_private(f'windows-{seconds}.json', planlib.encode_document(windows))

    # --- tests (in name order) ---------------------------------------------------------------------

    def test_01_production_shaped_state_comes_from_the_reviewed_cutover(self):
        out, plan150, plan150_sha = E2E.PlanMigrationEndToEnd.forward_bundle(self, 'cutover')
        self.run_file(out, 'cutover-dry.sql')
        self.run_file(out, 'cutover-apply.sql')
        type(self).plan150_path = str(out / gen.PLAN_NAME)
        type(self).plan150_sha = plan150_sha
        type(self).plan150 = plan150
        self.assertEqual(sha((out / gen.PLAN_NAME).read_bytes()), plan150_sha)
        # Production state before the change: every target enabled (windows v9 shape, gap 60).
        windows = self.load_json(out / gen.WINDOWS_NAME)
        for target in windows['targets']:
            target['enabled'] = True
        self.assertEqual(windows['minimum_turn_gap_seconds'], 60)
        path, digest = self.write_private('windows-v9-shaped.json', planlib.encode_document(windows))
        type(self).windows_v9 = (path, digest)
        E2E.psql(self.dsn, command=(
            f"UPDATE collection_targets SET enabled = true WHERE workspace_id = '{plan150['workspace_id']}'"))
        self.assertEqual(E2E.query(self.dsn, (
            "SELECT count(*) FROM collection_targets WHERE enabled")), str(len(plan150['targets'])))
        identity_db = E2E.query(self.dsn, 'SELECT schedule_sha256 FROM public_collector_schedule')
        self.assertEqual(identity_db, gen.schedule_identity(plan150, windows))

    def test_02_collector_load_matches_before_the_change(self):
        identity, state = self.expect_loadable(self.windows_v9[0])
        type(self).before_identity = identity
        type(self).before_state = state
        type(self).before_snapshot = self.snapshot()
        self.assertEqual(len(state['targets']), len(self.plan150['targets']))

    def test_03_forward_dry_run_changes_nothing(self):
        out_make = self.root / 'out-make'
        out_make.mkdir(mode=0o700)
        code = WO.main(['make-windows', '--out-dir', str(out_make), '--plan', self.plan150_path,
                        '--plan-sha256', self.plan150_sha, '--base-windows', self.windows_v9[0],
                        '--base-windows-sha256', self.windows_v9[1],
                        '--minimum-turn-gap-seconds', str(NEW_GAP), '--now-ts', now_ts()])
        self.assertEqual(code, 0)
        v10_bytes = (out_make / WO.WINDOWS_V10_NAME).read_bytes()
        type(self).windows_v10 = self.write_private('windows-v10.json', v10_bytes)
        self.assertEqual(self.load_json(self.windows_v10[0])['minimum_turn_gap_seconds'], NEW_GAP)
        export = self.schedule_export()
        type(self).export_before = self.write_private('export-before.json', (json.dumps(export) + '\n').encode())
        out = self.generate('forward', 'out-forward', self.windows_v9, self.windows_v10, self.export_before)
        type(self).forward_dir = out
        before = self.snapshot()
        self.assertEqual(before, self.before_snapshot)
        self.run_file(out, 'window-cutover-dry.sql')
        self.assertEqual(self.snapshot(), self.before_snapshot, 'the dry run must roll back everything')
        self.expect_loadable(self.windows_v9[0])

    def test_04_forward_apply_replaces_only_the_schedule_row(self):
        out = type(self).forward_dir
        self.run_file(out, 'window-cutover-apply.sql')
        after = self.snapshot()
        before = self.before_snapshot.split('|')
        now = after.split('|')
        # Positions: admissions, collection targets, channels, policies, directory, schedule count, guard.
        self.assertEqual(now[:5], before[:5], 'admissions, targets, channels, policies, directory unchanged')
        self.assertEqual(now[5], '1', 'exactly one schedule row')
        self.assertEqual(now[6], 'O', 'the admission guard stays enabled')
        identity, state = self.expect_loadable(self.windows_v10[0])
        self.assertNotEqual(identity, self.before_identity)
        expected = WO.strip_identity(self.before_state)
        self.assertEqual(WO.strip_identity(state), expected, 'state is the same except the identity field')
        self.assertEqual(state['identity'], identity)
        type(self).after_forward_state = state
        type(self).after_forward_identity = identity

    def test_05_collector_progress_under_the_new_identity_is_saved_and_loads(self):
        progress_state = progressed(self.after_forward_state, self.after_forward_identity)
        ids = [t['channel_id'] for t in gen.sorted_plan_targets(self.plan150)]
        gen.validate_state(progress_state, ids, self.after_forward_identity)
        E2E.psql(self.dsn, command=(
            "UPDATE public_collector_schedule SET state_json = "
            f"'{json.dumps(progress_state, separators=(',', ':')).replace(chr(39), chr(39) * 2)}'::jsonb"
            f" WHERE workspace_id = '{self.plan150['workspace_id']}'"))
        identity, state = self.expect_loadable(self.windows_v10[0])
        self.assertEqual(identity, self.after_forward_identity)
        self.assertEqual(state['sequence'], progress_state['sequence'])
        type(self).progress_state = progress_state

    def test_06_backward_restores_the_original_identity_and_keeps_progress(self):
        export_after = self.schedule_export()
        export_path = self.write_private('export-after.json', (json.dumps(export_after) + '\n').encode())
        out = self.generate('backward', 'out-backward', self.windows_v10, self.windows_v9, export_path)
        before = self.snapshot()
        self.run_file(out, 'window-rollback-dry.sql')
        self.assertEqual(self.snapshot(), before)
        self.run_file(out, 'window-rollback-apply.sql')
        identity, state = self.expect_loadable(self.windows_v9[0])
        self.assertEqual(identity, self.before_identity, 'the original identity is back')
        expected = dict(self.progress_state, identity=self.before_identity)
        self.assertEqual(state, expected, 'the state after the round trip keeps all progress')
        now = self.snapshot().split('|')
        self.assertEqual(now[:5], self.before_snapshot.split('|')[:5])
        self.assertEqual(now[5], '1')
        self.assertEqual(now[6], 'O')

    def test_07_negative_cases_abort_and_change_nothing(self):
        export_now = self.schedule_export()
        export_path = self.write_private('export-neg.json', (json.dumps(export_now) + '\n').encode())
        base_before = self.snapshot()

        def fresh_bundle(name):
            return self.generate('forward', name, self.windows_v9, self.windows_v10, export_path)

        def edit_params(directory, old, new):
            path = directory / 'wo-params.csv'
            text = path.read_text(encoding='utf-8')
            updated, changed = re.subn(old, new, text)
            self.assertEqual(changed, 1, 'parameter pattern not found')
            path.write_text(updated, encoding='utf-8')

        cases = {}
        stale = fresh_bundle('neg-stale-md5')
        edit_params(stale, r'old_state_md5,[0-9a-f]{32}', 'old_state_md5,' + '0' * 32)
        cases['stale_md5'] = (stale, 'wo_precheck_schedule')

        enabled = fresh_bundle('neg-enabled')
        edit_params(enabled, r'expected_enabled_targets,\d+', 'expected_enabled_targets,1')
        cases['enabled_count'] = (enabled, 'wo_precheck_targets')

        admissions = fresh_bundle('neg-admissions')
        edit_params(admissions, r'expected_admissions,\d+', 'expected_admissions,1')
        cases['admission_count'] = (admissions, 'wo_precheck_admission_rows')

        identity = fresh_bundle('neg-identity')
        edit_params(identity, r'new_identity,[0-9a-f]{64}', 'new_identity,' + '0' * 64)
        cases['identity_in_row_wrong'] = (identity, 'check constraint')

        no_delete = fresh_bundle('neg-no-delete')
        text = (no_delete / 'wo-schedule.sql').read_text(encoding='utf-8')
        mutated = text.replace('DELETE FROM public.public_collector_schedule AS s',
                               'SELECT 1 FROM public.public_collector_schedule AS s', 1)
        self.assertNotEqual(mutated, text)
        (no_delete / 'wo-schedule.sql').write_text(mutated, encoding='utf-8')
        cases['delete_removed'] = (no_delete, None)

        for label, (directory, marker) in cases.items():
            with self.subTest(case=label):
                dry = 'window-cutover-dry.sql'
                code, _, err = E2E.psql_full(self.dsn, file=directory / dry, cwd=directory, check=False)
                self.assertNotEqual(code, 0, label)
                if marker:
                    self.assertIn(marker, err, label)
                self.assertEqual(self.snapshot(), base_before, label)

        holder_dir = fresh_bundle('neg-lock')
        key = f'slacklogger:public-collector-schedule:v1:{self.plan150["workspace_id"]}'
        holder = subprocess.Popen(
            [E2E.PSQL, '-X', '-q', '-A', '-t', '-d', self.dsn, '-c',
             f"SELECT pg_advisory_lock(hashtextextended('{key}', 0)); SELECT pg_sleep(20)"],
            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            time.sleep(3)
            code, _, err = E2E.psql_full(self.dsn, file=holder_dir / 'window-cutover-dry.sql',
                                         cwd=holder_dir, check=False)
            self.assertNotEqual(code, 0, 'a running collector must stop the change')
            self.assertIn('wo_precheck_collector_running', err)
            self.assertEqual(self.snapshot(), base_before)
        finally:
            holder.wait(timeout=60)

        clean = fresh_bundle('neg-clean')
        self.run_file(clean, 'window-cutover-dry.sql')
        self.assertEqual(self.snapshot(), base_before)

    def test_08_the_application_role_cannot_rewrite_the_schedule(self):
        if not self.app_dsn:
            self.skipTest('set SLACKLOGGER_PLAN_MIGRATION_APP_DSN to check the application role')
        before = self.snapshot()
        for statement in (
                "DELETE FROM public_collector_schedule",
                "UPDATE public_collector_schedule SET schedule_sha256 = schedule_sha256"):
            code, _ = E2E.psql(self.app_dsn, command=statement, check=False)
            self.assertNotEqual(code, 0, statement)
        self.assertEqual(self.snapshot(), before)

    def test_09_a_period_change_rewrites_the_collector_state_with_the_schedule(self):
        # One state row per target, as the collector stores it (only the config matters to this SQL), and
        # one of them without a state, which the change must leave alone.
        E2E.psql(self.dsn, command=(
            "INSERT INTO collector_channel_state (workspace_id, channel_id, source_team_id, source_channel_id,"
            " fence_epoch, state_version, state_json)"
            f" SELECT c.workspace_id, c.id, '{TEAM}', c.slack_channel_id, 3, 2, jsonb_build_object("
            "  'schema_version', 2, 'bootstrap_start', '1.000000', 'watermark', NULL,"
            "  'observation', jsonb_build_object('start', '1.000000', 'scan_through', '2.000000'),"
            "  'config', jsonb_build_object('interval_micros', 14400000000::bigint,"
            "   'overlap_micros', 300000000, 'externally_scheduled', true))"
            " FROM channels c JOIN collection_targets t ON t.workspace_id = c.workspace_id AND t.channel_id = c.id"))
        E2E.psql(self.dsn, command=(
            "UPDATE collector_channel_state SET state_version = NULL, state_json = NULL WHERE channel_id ="
            " (SELECT channel_id FROM collector_channel_state ORDER BY channel_id LIMIT 1)"))
        rows = len(self.plan150['targets']) - 1
        type(self).collector_state_rows = rows
        seeded = self.collector_rows()
        self.assertEqual(seeded[2], f'14400000000:{rows},none:1')
        before = self.snapshot().split('|')
        windows48 = self.windows_with_period(172800)
        out = self.generate('backward', 'out-to-48h', self.windows_v9, windows48,
                            self.export_input('export-4h.json'), extra=('--collector-state-rows', str(rows)))
        self.run_file(out, 'window-rollback-dry.sql')
        self.assertEqual(self.collector_rows(), seeded, 'the dry run must roll back the collector rows')
        self.expect_loadable(self.windows_v9[0])
        self.run_file(out, 'window-rollback-apply.sql')
        changed = self.collector_rows()
        self.assertEqual(changed[2], f'172800000000:{rows},none:1')
        self.assertEqual(changed[1], seeded[1], 'only the period changed in the collector rows')
        self.expect_loadable(windows48[0])
        self.assertEqual(self.snapshot().split('|')[:5], before[:5])

        out = self.generate('forward', 'out-to-4h', windows48, self.windows_v9,
                            self.export_input('export-48h.json'), extra=('--collector-state-rows', str(rows)))
        self.run_file(out, 'window-cutover-dry.sql')
        self.assertEqual(self.collector_rows(), changed)
        self.run_file(out, 'window-cutover-apply.sql')
        self.assertEqual(self.collector_rows(), seeded, 'the round trip returns the exact collector rows')
        self.expect_loadable(self.windows_v9[0])
        self.assertEqual(self.snapshot().split('|')[:5], before[:5])

    def test_10_a_period_change_aborts_as_a_whole(self):
        rows = self.collector_state_rows
        windows48 = self.windows_with_period(172800)
        export_path = self.export_input('export-period-neg.json')
        schedule_before = self.schedule_export()
        seeded = self.collector_rows()
        base_before = self.snapshot()

        def bundle(name, count=rows):
            return self.generate('forward', name, self.windows_v9, windows48, export_path,
                                 extra=('--collector-state-rows', str(count)))

        def aborts(directory, marker, expected_rows):
            for runner in ('window-cutover-dry.sql', 'window-cutover-apply.sql'):
                code, _, err = E2E.psql_full(self.dsn, file=directory / runner, cwd=directory, check=False)
                self.assertNotEqual(code, 0, runner)
                self.assertIn(marker, err, runner)
                self.assertEqual(self.collector_rows(), expected_rows, runner)
                self.assertEqual(self.schedule_export(), schedule_before, runner)
                self.assertEqual(self.snapshot(), base_before, runner)

        aborts(bundle('neg-rows', rows - 1), 'wo_collector_precheck_rows', seeded)
        aborts(bundle('neg-rows-more', rows + 1), 'wo_collector_precheck_rows', seeded)

        one_row = (" WHERE channel_id = (SELECT channel_id FROM collector_channel_state"
                   " WHERE state_json IS NOT NULL ORDER BY channel_id DESC LIMIT 1)")
        for name, path, value, restore in (
                ('neg-period', '{config,interval_micros}', '3600000000', '14400000000'),
                ('neg-external', '{config,externally_scheduled}', 'false', 'true')):
            with self.subTest(case=name):
                set_value = "UPDATE collector_channel_state SET state_json = jsonb_set(state_json, '{}', '{}')"
                E2E.psql(self.dsn, command=set_value.format(path, value) + one_row)
                aborts(bundle(name), 'wo_collector_precheck_period', self.collector_rows())
                E2E.psql(self.dsn, command=set_value.format(path, restore) + one_row)
                self.assertEqual(self.collector_rows(), seeded)

        # A failure after the collector rewrite (the schedule insert) also undoes the rewrite.
        late = bundle('neg-late')
        params = late / 'wo-params.csv'
        text, count = re.subn(r'new_identity,[0-9a-f]{64}', 'new_identity,' + '0' * 64,
                              params.read_text(encoding='utf-8'))
        self.assertEqual(count, 1)
        params.write_text(text, encoding='utf-8')
        aborts(late, 'check constraint', seeded)

        clean = bundle('neg-period-clean')
        self.run_file(clean, 'window-cutover-dry.sql')
        self.assertEqual(self.collector_rows(), seeded)
        self.assertEqual(self.snapshot(), base_before)


if __name__ == '__main__':
    unittest.main()
