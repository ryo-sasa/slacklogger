"""PostgreSQL end-to-end tests for the frozen-plan migration (synthetic data only).

Runs only on a disposable test cluster. Skipped unless these variables are set. Values are
never printed; test output carries counts and booleans only.

  SLACKLOGGER_PLAN_MIGRATION_PSQL        absolute path to psql 17
  SLACKLOGGER_PLAN_MIGRATION_ADMIN_DSN   superuser DSN (database postgres) for CREATE/DROP DATABASE
  SLACKLOGGER_PLAN_MIGRATION_OWNER_DSN   DSN of the owner role (slacklogger_owner) on the same cluster
  SLACKLOGGER_PLAN_MIGRATION_APP_DSN     DSN of slacklogger_app (optional; app permission checks)
  SLACKLOGGER_PLAN_MIGRATION_TEST_ROOT   absolute scratch directory, owner 0700, outside the repository

Order matters: test_01 through test_06 run in name order on one fresh database.
Run: python3 -B -m unittest discover -s tests/plan-migration -v
"""
import csv
import datetime
import glob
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
import urllib.parse
import uuid

ROOT = Path(__file__).resolve().parents[2]
GENERATOR = ROOT / 'scripts' / 'generate_plan_migration.py'
OWNER_GENERATOR = ROOT / 'scripts' / 'generate_owner_channel_sql.py'
GATE_SOURCE = ROOT / 'crates' / 'archive-adapters' / 'src' / 'public_collector_commit.rs'
PSQL = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_PSQL', '')
ADMIN_DSN = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_ADMIN_DSN', '')
OWNER_DSN = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_OWNER_DSN', '')
APP_DSN = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_APP_DSN', '')
TEST_ROOT = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_TEST_ROOT', '')
SKIP_REASON = 'set SLACKLOGGER_PLAN_MIGRATION_PSQL, _ADMIN_DSN, _OWNER_DSN, _TEST_ROOT to run'


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


UNIT = _load('test_generate_plan_migration', Path(__file__).with_name('test_generate_plan_migration.py'))
gen = UNIT.gen
planlib = UNIT.planlib
owner = UNIT.owner
TEAM = 'TSYNTHETIC01'


def sha(data):
    return hashlib.sha256(data).hexdigest()


def gate_sql():
    """The admission gate text, read from the Rust constant so the test runs the shipped SQL."""
    text = GATE_SOURCE.read_text(encoding='utf-8')
    match = re.search(r'PUBLIC_COLLECTOR_ADMISSION_GATE_SQL: &str =\s*"(.*?)";', text, re.S)
    if match is None:
        raise AssertionError('gate constant not found')
    return match.group(1)


def with_database(dsn, database):
    parts = urllib.parse.urlsplit(dsn)
    return urllib.parse.urlunsplit(parts._replace(path='/' + database))


def psql(dsn, file=None, command=None, cwd=None, check=True):
    code, out, _ = psql_full(dsn, file=file, command=command, cwd=cwd, check=check)
    return code, out


def psql_full(dsn, file=None, command=None, cwd=None, check=True):
    args = [PSQL, '-X', '-q', '-A', '-t', '-v', 'ON_ERROR_STOP=1', '-d', dsn]
    if file is not None:
        args += ['-f', str(file)]
    if command is not None:
        args += ['-c', command]
    result = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE, cwd=cwd, check=False)
    if check and result.returncode != 0:
        raise AssertionError(f'psql failed (exit {result.returncode})')
    return (result.returncode, result.stdout.decode('utf-8', 'replace'),
            result.stderr.decode('utf-8', 'replace'))


def query(dsn, sql):
    code, out = psql(dsn, command=sql)
    return out.strip()


def utc(delta_seconds):
    moment = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(seconds=delta_seconds)
    return moment.strftime('%Y-%m-%dT%H:%M:%SZ')


def slack_ts_now():
    return f'{int(datetime.datetime.now(datetime.timezone.utc).timestamp())}.000000'


@unittest.skipUnless(PSQL and ADMIN_DSN and OWNER_DSN and TEST_ROOT, SKIP_REASON)
class PlanMigrationEndToEnd(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.root = Path(tempfile.mkdtemp(prefix='plan-migration-e2e-', dir=TEST_ROOT))
        os.chmod(cls.root, 0o700)
        cls.database = 'plan_migration_' + uuid.uuid4().hex[:12]
        cls.dsn = with_database(OWNER_DSN, cls.database)
        cls.app_dsn = with_database(APP_DSN, cls.database) if APP_DSN else ''
        psql(ADMIN_DSN, command=f'CREATE DATABASE {cls.database} OWNER slacklogger_owner')
        cls.counts = {}
        cls.seed_old_state()

    @classmethod
    def tearDownClass(cls):
        try:
            psql(ADMIN_DSN, command=f'DROP DATABASE IF EXISTS {cls.database} WITH (FORCE)', check=False)
        finally:
            shutil.rmtree(cls.root, ignore_errors=True)

    # --- seeding: the production-shaped old state, through the reviewed owner generator --------

    @classmethod
    def seed_old_state(cls):
        fx = UNIT.build_fixture(cls.root)
        cls.fx = fx
        for path in sorted(glob.glob(str(ROOT / 'migrations' / '*.sql'))):
            number = int(Path(path).name[:4])
            if number <= 22:
                psql(cls.dsn, file=path)
        old_plan = fx.plan
        old_sha = fx.plan_sha
        scope = sorted(t['slack_channel_id'] for t in old_plan['targets'])
        scope_path = cls.root / 'scope-old.json'
        scope_path.write_bytes(owner.encode_document({'slack_channel_ids': scope}))
        scope_sha = sha(scope_path.read_bytes())
        meta = {'version': 1, 'scope_sha256': scope_sha, 'team_id': TEAM, 'channels': [
            {'id': s, 'name': f'pub-{n}', 'kind': 'public', 'archived': False, 'bot_member': True, 'shared': False}
            for n, s in enumerate(scope, 1)]}
        meta_path = cls.root / 'meta-old.json'
        meta_path.write_bytes(owner.encode_document(meta))
        plan_path = cls.root / 'plan-old.json'
        plan_path.write_bytes(planlib.encode_document(old_plan))
        workspace = old_plan['workspace_id']
        psql(cls.dsn, command=(
            f"INSERT INTO workspaces (id, slack_team_id, display_name) VALUES ('{workspace}', '{TEAM}', '')"))
        checked = utc(-7200)
        for name, extra in (('owner-old', []),):
            out = cls.root / name
            out.mkdir(mode=0o700)
            code, text = cls.run_owner(scope_path, scope_sha, meta_path, meta_sha=sha(meta_path.read_bytes()),
                                       plan_path=plan_path, plan_sha=old_sha, checked=checked, out=out,
                                       extra=extra)
            assert code == 0, text
            for step in ('dry.sql', 'apply.sql'):
                psql(cls.dsn, file=out / step, cwd=out)
        facts = {'version': 1, 'collection_plan_sha256': old_sha, 'checked_at': checked,
                 'fresh_until': utc(5 * 86400 - 7200),
                 'channels': {s: {'ordinary_public': True, 'collector_member': True} for s in scope}}
        facts_path = cls.root / 'facts-old.json'
        facts_path.write_bytes(owner.encode_document(facts))
        out = cls.root / 'owner-old-admissions'
        out.mkdir(mode=0o700)
        code, text = cls.run_owner(scope_path, scope_sha, meta_path, sha(meta_path.read_bytes()), plan_path, old_sha,
                                   checked, out, extra=['--include-admissions', '--admission-facts',
                                                        str(facts_path), '--admission-facts-sha256',
                                                        sha(facts_path.read_bytes())])
        assert code == 0, text
        for step in ('admissions-dry.sql', 'admissions-apply.sql'):
            psql(cls.dsn, file=out / step, cwd=out)
        psql(cls.dsn, command=(
            f"UPDATE collection_targets SET enabled = true WHERE workspace_id = '{workspace}'"))
        psql(cls.dsn, command=(
            "INSERT INTO workspace_directory_targets (workspace_id, channel_id, source_team_id, source_channel_id) "
            f"SELECT workspace_id, channel_id, '{TEAM}', (SELECT slack_channel_id FROM channels c "
            "WHERE c.id = t.channel_id) FROM collection_targets t WHERE enabled"))
        psql(cls.dsn, command=f"INSERT INTO private_channel_policies (workspace_id, enabled) VALUES ('{workspace}', false)")
        identity = fx.identity
        state = json.dumps(fx.state, separators=(',', ':'))
        psql(cls.dsn, command=(
            "INSERT INTO public_collector_schedule (workspace_id, source_team_id, schedule_sha256, state_json) "
            f"VALUES ('{workspace}', '{TEAM}', '{identity}', '{state.replace(chr(39), chr(39) * 2)}'::jsonb)"))
        export_text = query(cls.dsn, (
            "SELECT json_build_object('schedule_sha256', schedule_sha256, 'source_team_id', source_team_id, "
            "'state_json', state_json, 'state_md5', md5(state_json::text))::text "
            f"FROM public_collector_schedule WHERE workspace_id = '{workspace}'"))
        cls.export_path = cls.root / 'export-old.json'
        cls.export_path.write_text(export_text + '\n', encoding='utf-8')
        os.chmod(cls.export_path, 0o600)
        cls.plan_path = plan_path
        cls.scope = scope

    @staticmethod
    def run_owner(scope_path, scope_sha, meta_path, meta_sha, plan_path, plan_sha, checked, out, extra):
        import subprocess as sp
        command = [os.sys.executable, '-I', str(OWNER_GENERATOR), '--scope', str(scope_path),
                   '--scope-sha256', scope_sha, '--channel-metadata', str(meta_path),
                   '--channel-metadata-sha256', meta_sha, '--plan', str(plan_path), '--plan-sha256', plan_sha,
                   '--checked-at', checked, '--out-dir', str(out)] + list(extra)
        result = sp.run(command, stdout=sp.PIPE, stderr=sp.PIPE, check=False)
        return result.returncode, result.stderr.decode('utf-8', 'replace')

    # --- helpers ------------------------------------------------------------------------------

    def gate_true_count(self, plan_sha):
        rows = query(self.dsn, (
            "SELECT a.workspace_id, a.channel_id, a.slack_team_id, a.slack_channel_id, a.mapping_evidence_hash, "
            "a.channel_kind FROM public_collection_target_admissions a"))
        return rows

    def gate_results(self, plan_sha):
        sql = gate_sql()
        rows = query(self.dsn, (
            "SELECT string_agg(concat_ws('|', a.workspace_id, a.channel_id, a.slack_team_id, a.slack_channel_id, "
            "a.mapping_evidence_hash, a.channel_kind), E'\\n') FROM public_collection_target_admissions a"))
        results = []
        for line in rows.splitlines():
            ws, ch, team, slack, mapping, kind = line.split('|')
            statement = (
                "PREPARE pm_gate(uuid,uuid,text,text,text,text,text) AS " + sql + ";\n"
                f"EXECUTE pm_gate('{ws}','{ch}','{team}','{slack}','{mapping}','{plan_sha}','{kind}');\n"
                "DEALLOCATE pm_gate;\n")
            code, out = psql(self.dsn, command=statement.replace('\n', ' '), check=False)
            results.append((kind, out.strip().splitlines()[-1] if out.strip() else ''))
        return results

    def snapshot(self):
        return query(self.dsn, (
            "SELECT concat_ws('|', (SELECT count(*) FROM public_collection_target_admissions),"
            " (SELECT count(*) FROM public_collection_target_admissions WHERE collection_plan_sha256 = "
            f"'{self.fx.plan_sha}'), (SELECT count(*) FROM channels WHERE kind = 'private'),"
            " (SELECT schedule_sha256 FROM public_collector_schedule),"
            " (SELECT tgenabled FROM pg_trigger WHERE tgname = 'public_collection_target_admission_guard'))"))

    def forward_bundle(self, name='cutover', policy='enable', extra_map=None):
        out = self.root / name
        out.mkdir(mode=0o700)
        now = datetime.datetime.now(datetime.timezone.utc)
        checked = utc(-300)
        private_map = {UNIT.slack_private(i): {'channel_id': UNIT.private_uuid(i),
                                               'mapping_evidence_hash': UNIT.mapping_hash(f'private-{i}'),
                                               'channel_kind': 'private'} for i in range(1, UNIT.NEW_PRIVATE + 1)}
        if extra_map:
            private_map = extra_map(private_map)
        priv_path = self.root / f'priv-map-{name}.json'
        priv_path.write_bytes(owner.encode_document(private_map))
        private_ids = sorted(private_map)
        private_meta = {'version': 1, 'scope_sha256': 'f' * 64, 'team_id': TEAM, 'channels': [
            {'id': s, 'name': f'prv-{i}', 'kind': 'private', 'archived': False, 'bot_member': True, 'shared': False}
            for i, s in enumerate(private_ids, 1)]}
        pm_path = self.root / f'priv-meta-{name}.json'
        pm_path.write_bytes(owner.encode_document(private_meta))
        plan_v2 = gen.build_plan_v2(self.fx.plan, {s: {'channel_id': private_map[s]['channel_id'],
                                                       'mapping_evidence_hash': private_map[s]['mapping_evidence_hash']}
                                                   for s in private_ids})
        plan_v2_sha = sha(planlib.encode_document(plan_v2))
        facts = {'version': 1, 'collection_plan_sha256': plan_v2_sha, 'checked_at': checked,
                 'fresh_until': utc(6 * 86400),
                 'channels': {s: {'ordinary_public': True, 'collector_member': True} for s in private_ids}}
        facts_path = self.root / f'facts-{name}.json'
        facts_path.write_bytes(owner.encode_document(facts))
        now_ts = f'{int(now.timestamp())}.000000'
        argv = [os.sys.executable, '-I', str(GENERATOR), 'forward', '--out-dir', str(out),
                '--old-plan', str(self.plan_path), '--old-plan-sha256', self.fx.plan_sha,
                '--old-windows', str(self.root / 'old-windows.json'),
                '--old-windows-sha256', sha((self.root / 'old-windows.json').read_bytes()),
                '--old-schedule-export', str(self.export_path),
                '--old-schedule-export-sha256', sha(self.export_path.read_bytes()),
                '--old-metadata', str(self.root / 'meta-old.json'),
                '--old-metadata-sha256', sha((self.root / 'meta-old.json').read_bytes()),
                '--private-map', str(priv_path), '--private-map-sha256', sha(priv_path.read_bytes()),
                '--private-metadata', str(pm_path), '--private-metadata-sha256', sha(pm_path.read_bytes()),
                '--private-admission-facts', str(facts_path),
                '--private-admission-facts-sha256', sha(facts_path.read_bytes()),
                '--private-bootstrap-start', UNIT.BOOTSTRAP, '--private-observation-start', UNIT.EPOCH,
                '--private-backfill-oldest', UNIT.BOOTSTRAP, '--private-backfill-latest', UNIT.EPOCH,
                '--private-policy', policy, '--checked-at', checked,
                '--now', now.strftime('%Y-%m-%dT%H:%M:%SZ'), '--now-ts', now_ts]
        result = subprocess.run(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
        self.assertEqual(result.returncode, 0, result.stderr.decode('utf-8', 'replace')[:200])
        self.assertNotIn(TEAM.encode(), result.stdout)
        return out, plan_v2, plan_v2_sha

    # --- tests (run in name order on one database) ---------------------------------------------

    def test_01_old_state_gate_passes_and_plan_sha_is_the_old_one(self):
        results = self.gate_results(self.fx.plan_sha)
        self.assertEqual(len(results), UNIT.OLD_COUNT)
        self.assertTrue(all(out == 't' for _, out in results), 'every old admission must pass the old gate')

    def test_02_dry_run_of_the_forward_bundle_succeeds_and_changes_nothing(self):
        before = self.snapshot()
        out, plan_v2, plan_v2_sha = self.forward_bundle('cutover-a')
        self.assertTrue((out / 'cutover-dry.sql').exists())
        code, _ = psql(self.dsn, file=out / 'cutover-dry.sql', cwd=out, check=False)
        self.assertEqual(code, 0)
        self.assertEqual(self.snapshot(), before)
        type(self).bundle = out
        type(self).plan_v2_sha = plan_v2_sha
        type(self).plan_v2 = plan_v2

    def test_03_mutations_of_the_bundle_are_rejected_by_the_dry_run(self):
        """Each step of the procedure is needed: removing or weakening it makes the dry run fail."""
        base = type(self).bundle
        before = self.snapshot()

        def edit_file(name, transform):
            return lambda work: (work / name).write_text(
                transform((work / name).read_text(encoding='utf-8')), encoding='utf-8')

        def edit_params(old, new):
            def apply(work):
                text = (work / 'pm-params.csv').read_text(encoding='utf-8')
                updated, changed = re.subn(old, new, text)
                assert changed == 1, 'parameter pattern not found'
                (work / 'pm-params.csv').write_text(updated, encoding='utf-8')
            return apply

        def drop_line(name, line):
            return edit_file(name, lambda s: s.replace(line + '\n', ''))

        mutations = {
            'no_enable_trigger': (edit_file('pm-rebind.sql', lambda s: s.replace(
                'ALTER TABLE public.public_collection_target_admissions ENABLE TRIGGER '
                'public_collection_target_admission_guard;', '')), 'pm_rebind_trigger_not_restored'),
            'no_disable_trigger': (edit_file('pm-rebind.sql', lambda s: s.replace(
                'ALTER TABLE public.public_collection_target_admissions DISABLE TRIGGER '
                'public_collection_target_admission_guard;', '')), 'binding is immutable'),
            'schedule_delete_skipped': (edit_file('pm-schedule.sql', lambda s: s.replace(
                'AND s.schedule_sha256 = c.old_identity AND md5', 'AND false AND md5')), 'pm_schedule_delete_count'),
            'rebind_step_skipped': (drop_line('cutover-dry.sql', '\\i pm-rebind.sql'), 'pm_final_to_rows'),
            'admissions_step_skipped': (drop_line('cutover-dry.sql', '\\i pm-admissions.sql'), 'pm_final_to_rows'),
            'policy_kept_off_for_private': (edit_params(r'policy_mode,enable', 'policy_mode,keep'),
                                            'precheck_private_policy'),
            'rebind_count_wrong': (edit_params(r'expected_rebind,140', 'expected_rebind,139'),
                                   'pm_precheck_rebind_set'),
            'stale_export_md5': (edit_params(r'old_state_md5,[0-9a-f]{32}', 'old_state_md5,' + '0' * 32),
                                 'pm_precheck_schedule'),
            'identity_in_row_wrong': (edit_params(r'new_identity,[0-9a-f]{64}', 'new_identity,' + '0' * 64),
                                      'check constraint'),
        }
        for label, (apply, marker) in mutations.items():
            with self.subTest(mutation=label):
                work = self.root / f'mut-{label}'
                shutil.copytree(base, work)
                apply(work)
                code, _, err = psql_full(self.dsn, file=work / 'cutover-dry.sql', cwd=work, check=False)
                self.assertNotEqual(code, 0, label)
                self.assertIn(marker, err, label)
                self.assertEqual(self.snapshot(), before, label)
        with self.subTest(mutation='unmodified_bundle_still_passes'):
            code, _ = psql(self.dsn, file=base / 'cutover-dry.sql', cwd=base, check=False)
            self.assertEqual(code, 0)
            self.assertEqual(self.snapshot(), before)

    def test_04_a_running_collector_blocks_the_cutover(self):
        base = type(self).bundle
        before = self.snapshot()
        workspace = self.fx.plan['workspace_id']
        key = f'slacklogger:public-collector-schedule:v1:{workspace}'
        holder = subprocess.Popen([PSQL, '-X', '-q', '-A', '-t', '-d', self.dsn, '-c',
                                   f"SELECT pg_advisory_lock(hashtextextended('{key}', 0)); SELECT pg_sleep(20)"],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            time.sleep(3)
            code, _ = psql(self.dsn, file=base / 'cutover-dry.sql', cwd=base, check=False)
            self.assertNotEqual(code, 0, 'a held schedule lock must stop the cutover')
            self.assertEqual(self.snapshot(), before)
        finally:
            holder.wait(timeout=60)

    def test_05_apply_commits_the_new_plan_and_the_gate_follows_it(self):
        base = type(self).bundle
        code, _ = psql(self.dsn, file=base / 'cutover-apply.sql', cwd=base, check=False)
        self.assertEqual(code, 0)
        results = self.gate_results(type(self).plan_v2_sha)
        self.assertEqual(len(results), UNIT.OLD_COUNT + UNIT.NEW_PRIVATE)
        public_true = sum(1 for kind, out in results if kind == 'public' and out == 't')
        private_true = sum(1 for kind, out in results if kind == 'private' and out == 't')
        self.assertEqual(public_true, UNIT.OLD_COUNT, 'all 140 public admissions pass on the new plan')
        self.assertEqual(private_true, UNIT.NEW_PRIVATE, 'all 10 private admissions pass with policy on')
        old = self.gate_results(self.fx.plan_sha)
        self.assertTrue(all(out != 't' for _, out in old), 'the old plan sha no longer passes any row')
        trigger = query(self.dsn, ("SELECT tgenabled FROM pg_trigger WHERE tgname = "
                                   "'public_collection_target_admission_guard'"))
        self.assertEqual(trigger, 'O')
        schedule = query(self.dsn, 'SELECT schedule_sha256, (SELECT count(*) FROM public_collector_schedule) '
                                   'FROM public_collector_schedule')
        new_identity = gen.schedule_identity(type(self).plan_v2, json.loads(
            (type(self).bundle / 'public-collector-windows-v8.json').read_text()))
        self.assertEqual(schedule, f'{new_identity}|1')

    def test_06_guards_still_refuse_binding_changes_and_deletes(self):
        ws = self.fx.plan['workspace_id']
        code, _ = psql(self.dsn, command=(
            "UPDATE public_collection_target_admissions SET collection_plan_sha256 = "
            f"'{'0' * 64}' WHERE workspace_id = '{ws}'"), check=False)
        self.assertNotEqual(code, 0, 'owner UPDATE of the plan sha must be refused by the trigger')
        code, _ = psql(self.dsn, command=(
            f"DELETE FROM public_collection_target_admissions WHERE workspace_id = '{ws}'"), check=False)
        self.assertNotEqual(code, 0, 'owner DELETE of an admission must be refused')
        self.assertEqual(query(self.dsn, "SELECT count(*) FROM public_collection_target_admissions"), '150')
        if self.app_dsn:
            code, out = psql(self.app_dsn, command=(
                "UPDATE public_collection_target_admissions SET collection_plan_sha256 = "
                f"'{'0' * 64}' WHERE workspace_id = '{ws}'"), check=False)
            self.assertNotEqual(code, 0, 'the application role must not change the binding')

    def test_07_rollback_restores_the_old_plan_and_schedule(self):
        base = type(self).bundle
        new_export = query(self.dsn, (
            "SELECT json_build_object('schedule_sha256', schedule_sha256, 'source_team_id', source_team_id, "
            "'state_json', state_json, 'state_md5', md5(state_json::text))::text "
            "FROM public_collector_schedule"))
        export_path = self.root / 'export-rollback.json'
        export_path.write_text(new_export + '\n', encoding='utf-8')
        out = self.root / 'rollback'
        out.mkdir(mode=0o700)
        now_ts = f'{int(datetime.datetime.now(datetime.timezone.utc).timestamp())}.000000'
        windows_v8 = base / 'public-collector-windows-v8.json'
        argv = [os.sys.executable, '-I', str(GENERATOR), 'backward', '--out-dir', str(out),
                '--current-plan', str(base / 'public-collection-plan-v2.json'),
                '--current-plan-sha256', sha((base / 'public-collection-plan-v2.json').read_bytes()),
                '--current-windows', str(windows_v8),
                '--current-windows-sha256', sha(windows_v8.read_bytes()),
                '--current-schedule-export', str(export_path),
                '--current-schedule-export-sha256', sha(export_path.read_bytes()),
                '--target-plan', str(self.plan_path), '--target-plan-sha256', self.fx.plan_sha,
                '--target-windows', str(self.root / 'old-windows.json'),
                '--target-windows-sha256', sha((self.root / 'old-windows.json').read_bytes()),
                '--retire-private-policy', 'disable', '--now-ts', now_ts]
        result = subprocess.run(argv, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
        self.assertEqual(result.returncode, 0, result.stderr.decode('utf-8', 'replace')[:200])
        code, _ = psql(self.dsn, file=out / 'rollback-dry.sql', cwd=out, check=False)
        self.assertEqual(code, 0)
        code, _ = psql(self.dsn, file=out / 'rollback-apply.sql', cwd=out, check=False)
        self.assertEqual(code, 0)
        results = self.gate_results(self.fx.plan_sha)
        public_true = sum(1 for kind, value in results if kind == 'public' and value == 't')
        self.assertEqual(public_true, UNIT.OLD_COUNT, 'the 140 public admissions pass on the old plan again')
        self.assertEqual(query(self.dsn, "SELECT tgenabled FROM pg_trigger WHERE tgname = "
                                         "'public_collection_target_admission_guard'"), 'O')
        self.assertEqual(query(self.dsn, 'SELECT schedule_sha256 FROM public_collector_schedule'),
                         self.fx.identity)
        self.assertEqual(query(self.dsn, "SELECT enabled FROM private_channel_policies"), 'f')


if __name__ == '__main__':
    unittest.main()
