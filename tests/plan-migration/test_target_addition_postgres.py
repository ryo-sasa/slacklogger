"""PostgreSQL round trip for scripts/generate_target_addition_migration.py (synthetic data only).

Runs only on a disposable test cluster (Unix socket only). Skipped unless the variables below are set.
Values are never printed; test output carries counts and booleans only.

  SLACKLOGGER_PLAN_MIGRATION_PSQL        absolute path to psql 17
  SLACKLOGGER_PLAN_MIGRATION_ADMIN_DSN   superuser DSN (database postgres) for CREATE/DROP DATABASE
  SLACKLOGGER_PLAN_MIGRATION_OWNER_DSN   DSN of the owner role (slacklogger_owner) on the same cluster
  SLACKLOGGER_PLAN_MIGRATION_TEST_ROOT   absolute scratch directory, owner 0700, outside the repository

Order matters: test_01 through test_06 run in name order on one fresh database.
Run: python3 -B -m unittest discover -s tests/plan-migration -v
"""
import datetime
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.parse
import uuid

ROOT = Path(__file__).resolve().parents[2]
TG_PATH = ROOT / 'scripts' / 'generate_target_addition_migration.py'
PSQL = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_PSQL', '')
ADMIN_DSN = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_ADMIN_DSN', '')
OWNER_DSN = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_OWNER_DSN', '')
TEST_ROOT = os.environ.get('SLACKLOGGER_PLAN_MIGRATION_TEST_ROOT', '')
SKIP_REASON = 'set SLACKLOGGER_PLAN_MIGRATION_PSQL, _ADMIN_DSN, _OWNER_DSN, _TEST_ROOT to run'


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


TG = _load('generate_target_addition_migration', TG_PATH)
U = _load('test_generate_target_addition', Path(__file__).with_name('test_generate_target_addition.py'))
gpm = TG.gpm
planlib = TG.planlib
owner = TG.owner
UNIT = U.UNIT
TEAM = U.TEAM
WORKSPACE = U.WORKSPACE


def sha(data):
    return hashlib.sha256(data).hexdigest()


def with_database(dsn, database):
    parts = urllib.parse.urlsplit(dsn)
    return urllib.parse.urlunsplit(parts._replace(path='/' + database))


def psql_full(dsn, file=None, command=None, cwd=None):
    args = [PSQL, '-X', '-q', '-A', '-t', '-v', 'ON_ERROR_STOP=1', '-d', dsn]
    if file is not None:
        args += ['-f', str(file)]
    if command is not None:
        args += ['-c', command]
    result = subprocess.run(args, stdout=subprocess.PIPE, stderr=subprocess.PIPE, cwd=cwd, check=False)
    return result.returncode, result.stdout.decode('utf-8', 'replace')


def psql(dsn, file=None, command=None, cwd=None):
    code, out = psql_full(dsn, file=file, command=command, cwd=cwd)
    if code != 0:
        raise AssertionError(f'psql failed (exit {code})')
    return out


def query(dsn, sql):
    return psql(dsn, command=sql).strip()


def utc(delta_seconds):
    moment = datetime.datetime.now(datetime.timezone.utc) + datetime.timedelta(seconds=delta_seconds)
    return moment.strftime('%Y-%m-%dT%H:%M:%SZ')


def slack_ts_now():
    return f'{int(datetime.datetime.now(datetime.timezone.utc).timestamp())}.000000'


def run_tool(args):
    result = subprocess.run([sys.executable, '-I', '-B', str(TG_PATH)] + args, stdout=subprocess.PIPE,
                            stderr=subprocess.PIPE, check=False)
    return result.returncode, result.stdout.decode('utf-8', 'replace')


def write(path, data, mode=0o600):
    path.write_bytes(data)
    os.chmod(path, mode)
    return str(path), sha(data)


@unittest.skipUnless(PSQL and ADMIN_DSN and OWNER_DSN and TEST_ROOT, SKIP_REASON)
class AdditionRoundTrip(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.root = Path(tempfile.mkdtemp(prefix='target-addition-', dir=TEST_ROOT))
        os.chmod(cls.root, 0o700)
        cls.database = 'target_addition_' + uuid.uuid4().hex[:12]
        cls.dsn = with_database(OWNER_DSN, cls.database)
        psql(ADMIN_DSN, command=f'CREATE DATABASE {cls.database} OWNER slacklogger_owner')
        for path in sorted((ROOT / 'migrations').glob('*.sql')):
            if int(path.name[:4]) <= 22:
                psql(cls.dsn, file=cls._migration_copy(path))
        psql(cls.dsn, command=f"INSERT INTO workspaces (id, slack_team_id, display_name) VALUES ('{WORKSPACE}', '{TEAM}', '')")
        psql(cls.dsn, command=f"INSERT INTO private_channel_policies (workspace_id, enabled) VALUES ('{WORKSPACE}', true)")
        cls.seed_old_state()

    @classmethod
    def _migration_copy(cls, path):
        """A test-only copy of a migration. The disposable cluster may lack pgvector, so the one
        vector extension and the one vector-typed column of 0001 are replaced by bytea. Nothing else
        changes, and the replacement must take effect or the test stops."""
        text = path.read_text(encoding='utf-8')
        if path.name.startswith('0001_'):
            changed = text.replace('CREATE EXTENSION IF NOT EXISTS vector;', '-- pgvector not used in the test cluster')
            changed = changed.replace('    vector              vector NOT NULL,', '    vector              bytea NOT NULL,')
            assert changed != text and 'CREATE EXTENSION IF NOT EXISTS vector' not in changed, 'vector substitution'
            text = changed
        target = cls.root / ('mig-' + path.name)
        target.write_text(text, encoding='utf-8')
        os.chmod(target, 0o600)
        return target

    @classmethod
    def tearDownClass(cls):
        try:
            psql_full(ADMIN_DSN, command=f'DROP DATABASE IF EXISTS {cls.database} WITH (FORCE)')
        finally:
            shutil.rmtree(cls.root, ignore_errors=True)

    @classmethod
    def seed_old_state(cls):
        """Old state: 4 public + 2 private targets, registered through the reviewed owner generator."""
        old_plan = U.make_plan(U.OLD_ENTRIES)
        old_sha = sha(planlib.encode_document(old_plan))
        old_windows = U.make_windows(old_plan, old_sha)
        identity = gpm.schedule_identity(old_plan, old_windows)
        state = UNIT.fresh_state(old_plan, old_windows, identity)
        cls.old_plan, cls.old_sha, cls.old_windows, cls.old_identity = old_plan, old_sha, old_windows, identity
        scope = sorted(t['slack_channel_id'] for t in old_plan['targets'])
        scope_bytes = owner.encode_document({'slack_channel_ids': scope})
        scope_path, scope_sha = write(cls.root / 'scope-old.json', scope_bytes)
        meta_doc = U.old_metadata_doc(old_plan)
        meta_doc.update({'scope_sha256': scope_sha, 'team_id': TEAM})
        meta_path, meta_sha = write(cls.root / 'meta-old.json', owner.encode_document(meta_doc))
        plan_path, _ = write(cls.root / 'old-plan.json', planlib.encode_document(old_plan))
        win_path, _ = write(cls.root / 'old-windows.json', planlib.encode_document(old_windows))
        checked = utc(-3600)
        facts = {'version': 1, 'collection_plan_sha256': old_sha, 'checked_at': checked,
                 'fresh_until': utc(5 * 86400),
                 'channels': {t['slack_channel_id']: {'ordinary_public': True, 'collector_member': True}
                              for t in old_plan['targets']}}
        facts_path, facts_sha = write(cls.root / 'facts-old.json', owner.encode_document(facts))
        for name, extra in (('owner-old', []),
                            ('owner-old-admissions', ['--include-admissions', '--admission-facts', facts_path,
                                                      '--admission-facts-sha256', facts_sha])):
            out = cls.root / name
            out.mkdir(mode=0o700)
            command = [sys.executable, '-I', str(ROOT / 'scripts' / 'generate_owner_channel_sql.py'),
                       '--scope', scope_path, '--scope-sha256', scope_sha, '--channel-metadata', meta_path,
                       '--channel-metadata-sha256', meta_sha, '--plan', plan_path, '--plan-sha256', old_sha,
                       '--checked-at', checked, '--out-dir', str(out)] + extra
            result = subprocess.run(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, check=False)
            assert result.returncode == 0, 'owner generator (seed) failed: ' + result.stderr.decode('utf-8', 'replace').strip().splitlines()[-1][:300]
            steps = ('dry.sql', 'apply.sql') if name == 'owner-old' else ('admissions-dry.sql', 'admissions-apply.sql')
            for step in steps:
                psql(cls.dsn, file=out / step, cwd=out)
        psql(cls.dsn, command=f"UPDATE collection_targets SET enabled = true WHERE workspace_id = '{WORKSPACE}'")
        state_text = json.dumps(state, separators=(',', ':')).replace("'", "''")
        psql(cls.dsn, command=(
            "INSERT INTO public_collector_schedule (workspace_id, source_team_id, schedule_sha256, state_json) "
            f"VALUES ('{WORKSPACE}', '{TEAM}', '{identity}', '{state_text}'::jsonb)"))
        cls.export_old = cls.export_now()

    @classmethod
    def export_now(cls):
        text = query(cls.dsn, (
            "SELECT json_build_object('schedule_sha256', schedule_sha256, 'source_team_id', source_team_id, "
            "'state_json', state_json, 'state_md5', md5(state_json::text))::text "
            f"FROM public_collector_schedule WHERE workspace_id = '{WORKSPACE}'"))
        path = cls.root / f'export-{uuid.uuid4().hex[:8]}.json'
        path.write_text(text + '\n', encoding='utf-8')
        os.chmod(path, 0o600)
        return str(path), sha(path.read_bytes()), json.loads(text)

    # --- shared inputs for the forward and backward runs -------------------------------------

    def common_args(self):
        add_map_path, add_map_sha = write(self.root / 'additions-map.json',
                                          owner.encode_document(U.ADD_MAP))
        add_meta_path, add_meta_sha = write(
            self.root / 'additions-metadata.json',
            owner.encode_document(U.add_metadata_doc(TG.parse_additions(U.ADD_MAP))))
        old_meta_path, old_meta_sha = write(self.root / 'meta-old-for-forward.json',
                                            owner.encode_document(U.old_metadata_doc(self.old_plan)))
        targets = [{'workspace_id': WORKSPACE, 'team_id': TEAM, 'channel_id': t['channel_id'],
                    'channel_slack_id': t['slack_channel_id']} for t in self.old_plan['targets']]
        directory = {'version': 2, 'scope': {'workspace_id': WORKSPACE, 'team_id': TEAM}, 'targets': targets,
                     'interval_seconds': 21600, 'freshness_seconds': 345600}
        membership = {'version': 2, 'acquisition_timeout_seconds': 240,
                      'directory_scopes': [dict(t) for t in targets]}
        dir_path, dir_sha = write(self.root / 'directory-old.json', json.dumps(directory).encode('utf-8'))
        mem_path, mem_sha = write(self.root / 'membership-old.json', json.dumps(membership).encode('utf-8'))
        export_path, export_sha, _ = self.export_old
        plan_path = str(self.root / 'old-plan.json')
        windows_path = str(self.root / 'old-windows.json')
        return {
            '--old-plan': plan_path, '--old-plan-sha256': self.old_sha,
            '--old-windows': windows_path, '--old-windows-sha256': sha(planlib.encode_document(self.old_windows)),
            '--old-schedule-export': export_path, '--old-schedule-export-sha256': export_sha,
            '--old-metadata': old_meta_path, '--old-metadata-sha256': old_meta_sha,
            '--additions-map': add_map_path, '--additions-map-sha256': add_map_sha,
            '--additions-metadata': add_meta_path, '--additions-metadata-sha256': add_meta_sha,
            '--additions-bootstrap-start': U.WINDOW['bootstrap_start'],
            '--additions-observation-start': U.WINDOW['observation_start'],
            '--additions-backfill-oldest': U.WINDOW['backfill']['oldest'],
            '--additions-backfill-latest': U.WINDOW['backfill']['latest'],
            '--additions-enabled': 'true', '--now': utc(0), '--now-ts': slack_ts_now(),
            '--directory-settings': dir_path, '--directory-settings-sha256': dir_sha,
            '--membership-settings': mem_path, '--membership-settings-sha256': mem_sha,
        }

    @staticmethod
    def flatten(args):
        out = []
        for key, value in args.items():
            out += [key, value]
        return out

    def counts(self):
        rows = query(self.dsn, (
            "SELECT json_build_object("
            "'adm_old', (SELECT count(*) FROM public_collection_target_admissions WHERE collection_plan_sha256 = '%s'),"
            "'adm_new', (SELECT count(*) FROM public_collection_target_admissions WHERE collection_plan_sha256 = '%s'),"
            "'channels', (SELECT count(*) FROM channels WHERE workspace_id = '%s'),"
            "'private_channels', (SELECT count(*) FROM channels WHERE workspace_id = '%s' AND kind = 'private'),"
            "'targets', (SELECT count(*) FROM collection_targets WHERE workspace_id = '%s'),"
            "'enabled', (SELECT count(*) FROM collection_targets WHERE workspace_id = '%s' AND enabled),"
            "'schedule_rows', (SELECT count(*) FROM public_collector_schedule WHERE workspace_id = '%s'),"
            "'schedule_is_old', (SELECT count(*) FROM public_collector_schedule WHERE workspace_id = '%s' AND schedule_sha256 = '%s'),"
            "'guard', (SELECT tgenabled FROM pg_trigger WHERE tgname = 'public_collection_target_admission_guard'))::text"
        ) % (self.old_sha, self.new_sha, WORKSPACE, WORKSPACE, WORKSPACE, WORKSPACE, WORKSPACE, WORKSPACE,
             self.old_identity))
        return json.loads(rows)

    def run_sql_pair(self, out, step):
        code, _ = psql_full(self.dsn, file=out / step, cwd=out)
        return code

    def apply_step(self, out, step):
        result = subprocess.run([PSQL, '-X', '-q', '-A', '-t', '-v', 'ON_ERROR_STOP=1', '-d', self.dsn,
                                 '-f', str(out / step)], stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                cwd=str(out), check=False)
        code = result.returncode
        err = result.stderr.decode('utf-8', 'replace')
        error_lines = [line[:160] for line in err.splitlines() if 'ERROR' in line]
        self.assertEqual(code, 0, f'{step}: ' + (error_lines[0] if error_lines else 'no ERROR line'))

    # --- the ordered scenario ----------------------------------------------------------------

    def test_01_preview_and_forward_generation(self):
        args = self.common_args()
        preview_args = {k: v for k, v in args.items() if not k.startswith(('--directory-', '--membership-'))}
        code, out = run_tool(['preview'] + self.flatten(preview_args))
        self.assertEqual(code, 0)
        preview = json.loads(out)
        self.assertEqual(preview['counts'], {'existing': 6, 'added': 3, 'added_public': 2, 'added_private': 1})
        self.assertEqual(preview['enabled_after_forward'], 9)
        # The new plan SHA is needed for the admission facts, so it comes from the same parser.
        parsed = TG.build_parser().parse_args(['preview'] + self.flatten(preview_args))
        self.__class__.new_sha = TG.compute_forward(parsed)['new_plan_sha']
        checked = utc(-600)
        facts = {'version': 1, 'collection_plan_sha256': self.new_sha, 'checked_at': checked,
                 'fresh_until': utc(5 * 86400),
                 'channels': {sid: {'ordinary_public': True, 'collector_member': True}
                              for sid in TG.parse_additions(U.ADD_MAP)}}
        facts_path, facts_sha = write(self.root / 'facts-new.json', owner.encode_document(facts))
        self.__class__.facts = (facts_path, facts_sha)
        self.__class__.args = args
        self.__class__.checked = checked
        out_dir = self.root / 'fwd'
        out_dir.mkdir(mode=0o700)
        self.__class__.fwd = out_dir
        code, text = run_tool(['forward', '--out-dir', str(out_dir), '--label', 'v3',
                               '--checked-at', checked, '--admission-facts', facts_path,
                               '--admission-facts-sha256', facts_sha, '--policy-mode', 'keep']
                              + self.flatten(args))
        self.assertEqual(code, 0, text)
        self.assertTrue((out_dir / 'cutover-dry.sql').exists())
        self.assertTrue((out_dir / 'cutover-apply.sql').exists())
        self.assertTrue((out_dir / 'team-directory-settings-v3.json').exists())
        self.assertTrue((out_dir / 'team-membership-settings-v3.json').exists())
        before = self.counts()
        self.assertEqual((before['adm_old'], before['adm_new'], before['channels']), (6, 0, 6))

    def test_02_dry_run_changes_nothing(self):
        out = self.fwd
        self.assertEqual(self.run_sql_pair(out, 'cutover-dry.sql'), 0)
        after = self.counts()
        self.assertEqual((after['adm_old'], after['adm_new'], after['channels'], after['targets'],
                          after['enabled'], after['schedule_is_old']), (6, 0, 6, 6, 6, 1))

    def test_01b_staged_run_has_no_enable_step(self):
        """--additions-enabled false: the same plan, the added targets stay disabled, no enable file."""
        args = dict(self.args)
        args['--additions-enabled'] = 'false'
        out = self.root / 'fwd-staged'
        out.mkdir(mode=0o700)
        facts_path, facts_sha = self.facts
        code, text = run_tool(['forward', '--out-dir', str(out), '--label', 'v3', '--checked-at',
                               self.checked, '--admission-facts', facts_path, '--admission-facts-sha256',
                               facts_sha, '--policy-mode', 'keep'] + self.flatten(args))
        self.assertEqual(code, 0, text)
        self.assertNotIn('pm-enable.sql', (out / 'cutover-apply.sql').read_text(encoding='utf-8'))
        self.assertNotIn('pm-enable.sql', (out / 'cutover-dry.sql').read_text(encoding='utf-8'))
        windows = json.loads((out / 'public-collector-windows-v3.json').read_text(encoding='utf-8'))
        self.assertEqual([w['enabled'] for w in windows['targets'][-3:]], [False, False, False])

    def test_02a_tampered_count_stops_the_dry_run(self):
        """A changed expected count must stop the dry run before anything is written."""
        mut = self.root / 'mut'
        shutil.copytree(self.fwd, mut)
        os.chmod(mut, 0o700)
        params = mut / 'pm-params.csv'
        text = params.read_text(encoding='utf-8')
        changed = text.replace('expected_added_admissions,3', 'expected_added_admissions,2')
        self.assertNotEqual(changed, text)
        params.write_text(changed, encoding='utf-8')
        self.assertNotEqual(self.run_sql_pair(mut, 'cutover-dry.sql'), 0)
        after = self.counts()
        self.assertEqual((after['adm_old'], after['adm_new'], after['targets'], after['enabled']), (6, 0, 6, 6))

    def test_03_collector_lock_stops_the_run(self):
        """A running collector holds the schedule advisory lock. The precheck must stop the run."""
        key_sql = ("SELECT pg_advisory_lock(hashtextextended('slacklogger:public-collector-schedule:v1:"
                   + WORKSPACE + "', 0)); SELECT pg_sleep(30);")
        holder = subprocess.Popen([PSQL, '-X', '-q', '-A', '-t', '-d', self.dsn, '-c', key_sql],
                                  stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            time.sleep(2)
            code = self.run_sql_pair(self.fwd, 'cutover-dry.sql')
        finally:
            psql_full(self.dsn, command=(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity "
                "WHERE query LIKE '%pg_sleep(30)%' AND pid <> pg_backend_pid()"))
            holder.kill()
            holder.wait()
        for _ in range(20):
            if query(self.dsn, "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory'") == '0':
                break
            time.sleep(0.5)
        self.assertNotEqual(code, 0)
        after = self.counts()
        self.assertEqual((after['adm_old'], after['adm_new']), (6, 0))

    def test_04_apply_moves_all_approvals_and_adds_nine_targets(self):
        self.apply_step(self.fwd, 'cutover-apply.sql')
        after = self.counts()
        self.assertEqual((after['adm_old'], after['adm_new']), (0, 9))
        self.assertEqual((after['channels'], after['private_channels']), (9, 3))
        self.assertEqual((after['targets'], after['enabled']), (9, 9))
        self.assertEqual(after['schedule_rows'], 1)
        self.assertEqual(after['schedule_is_old'], 0)
        self.assertEqual(after['guard'], 'O')

    def test_05_backward_restores_the_previous_plan_and_identity(self):
        new_windows_path = self.fwd / 'public-collector-windows-v3.json'
        new_plan_path = self.fwd / 'public-collection-plan-v3.json'
        export_path, export_sha, _ = self.export_now()
        out = self.root / 'back'
        out.mkdir(mode=0o700)
        code, text = run_tool([
            'backward', '--out-dir', str(out),
            '--current-plan', str(new_plan_path), '--current-plan-sha256', self.new_sha,
            '--current-windows', str(new_windows_path),
            '--current-windows-sha256', sha(new_windows_path.read_bytes()),
            '--current-schedule-export', export_path, '--current-schedule-export-sha256', export_sha,
            '--target-plan', str(self.root / 'old-plan.json'), '--target-plan-sha256', self.old_sha,
            '--target-windows', str(self.root / 'old-windows.json'),
            '--target-windows-sha256', sha(planlib.encode_document(self.old_windows)),
            '--now-ts', slack_ts_now()])
        self.assertEqual(code, 0, text)
        self.apply_step(out, 'rollback-dry.sql')
        self.apply_step(out, 'rollback-apply.sql')
        after = self.counts()
        self.assertEqual((after['adm_old'], after['adm_new']), (6, 3))
        self.assertEqual((after['targets'], after['enabled']), (9, 6))
        self.assertEqual(after['schedule_is_old'], 1)
        self.assertEqual(after['guard'], 'O')

    def test_06_channel_row_counts_are_unchanged_by_the_rollback(self):
        after = self.counts()
        self.assertEqual(after['channels'], 9)
        self.assertEqual(after['private_channels'], 3)


if __name__ == '__main__':
    unittest.main()
