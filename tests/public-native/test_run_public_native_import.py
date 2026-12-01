"""Synthetic only. A mock slacklogger records calls; no Slack, no real database, no real originals."""
import importlib.util
import json
import os
from pathlib import Path
import re
import stat
import subprocess
import sys
import tempfile
import unittest
import uuid

REPOSITORY = Path(__file__).resolve().parents[2]
RUNNER = REPOSITORY / 'scripts' / 'run_public_native_import.py'
spec = importlib.util.spec_from_file_location('run_public_native_import', RUNNER)
runner = importlib.util.module_from_spec(spec)
spec.loader.exec_module(runner)
prep = runner.prep

BODY = 'SYNTHETIC_BODY_DO_NOT_PRINT'
DATABASE_URL = 'postgres://synthetic-app:SYNTHETIC-SECRET-VALUE@127.0.0.1:55434/slacklogger'
SLACK_TOKEN = 'xoxb-SYNTHETIC-TOKEN-DO-NOT-FORWARD'
OBSERVED_AT = '2026-10-11T00:00:00Z'

MOCK = r'''#!__PYTHON__
import json, os, sys, time
from pathlib import Path

BODY = 'SYNTHETIC_BODY_DO_NOT_PRINT'
HERE = Path(__file__).resolve().parent
STATE = HERE / 'state.json'
state = json.loads(STATE.read_text()) if STATE.exists() else {}
state.setdefault('committed', {})
state.setdefault('attempts', [])
state.setdefault('fail', [])
state.setdefault('sleep', [])


def save():
    STATE.write_text(json.dumps(state))


if any(key.startswith('SLACK_') for key in os.environ):
    sys.exit(97)  # Slack variables must never reach a ledger child process.
if os.environ.get('SLACKLOGGER_MODE') != 'production-public-import' or not os.environ.get('DATABASE_URL'):
    sys.exit(96)
if os.environ.get('CURSOR_SIGNING_KEY') != '0' * 64:
    sys.exit(95)  # The ledger child needs the cursor signing key.
if 'SYNTHETIC-SECRET-VALUE' in ' '.join(sys.argv):
    sys.exit(98)  # The connection string must not be placed in argv.

command = sys.argv[1]
options = dict(zip(sys.argv[2::2], sys.argv[3::2]))
manifest = json.loads(Path(options['--manifest']).read_text())
batch_id = manifest['batch']['batch_id']
unit_count = manifest['batch']['unit_count']
committed = sorted(state['committed'].get(batch_id, []))

if command == 'ledger-status-public':
    receipted = 0
    while receipted + 1 in committed:
        receipted += 1
    partials = [u for u in state.get('partials', {}).get(batch_id, []) if u in committed]
    complete = receipted == unit_count and not partials
    summary = dict(observations=0, success=0, duplicate_skip=0, held=len(partials), failed=0, planned=0,
                   unprocessed=0, unregistered=0, receipted_complete_units=receipted - len(partials),
                   receipted_partial_units=len(partials), failed_units=state.get('status_failed_units', 0),
                   planned_units=0, unprocessed_units=(0 if state.get('lazy') else unit_count - receipted),
                   complete=complete)
    print('ledger-status-public: ' + json.dumps(summary))
    sys.exit(0 if complete else 1)

if command == 'ledger-import-public':
    unit = int(options['--unit-index'])
    attempt = options['--attempt-id']
    state['attempts'].append([batch_id, unit, attempt])
    save()
    if [batch_id, unit] in state['fail']:
        sys.stderr.write(BODY + ' postgres://synthetic-app:SYNTHETIC-SECRET-VALUE@host\n')
        sys.exit(7)
    for item in state['sleep']:
        if item[0] == batch_id and item[1] == unit:
            time.sleep(item[2])
    if unit not in state['committed'].setdefault(batch_id, []):
        state['committed'][batch_id].append(unit)
    save()
    if [batch_id, unit] in state.get('partial', []):
        state.setdefault('partials', {}).setdefault(batch_id, []).append(unit)
        save()
        sys.stderr.write('public unit receipt is partial; retained for explicit review\n')
        print('ledger-import-public: committed=true unit_complete=false records=1 units_run=1')
        sys.exit(1)
    print('ledger-import-public: committed=true unit_complete=true records=1 units_run=1')
    print(BODY)  # Child stdout body must not be echoed by the runner.
    sys.exit(0)

sys.exit(95)
'''


def private_write(path, data):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'wb') as file:
        file.write(data)
    os.chmod(path, 0o600)


class RunnerFixture:
    def __init__(self, root):
        self.base = Path(tempfile.mkdtemp(prefix='public-native-run-', dir=root)).resolve()
        os.chmod(self.base, 0o700)
        self.originals = self.base / 'originals'
        self.originals.mkdir(mode=0o700)
        self.inputs = self.base / 'inputs'
        self.inputs.mkdir(mode=0o700)
        self.bin = self.base / 'bin'
        self.bin.mkdir(mode=0o700)
        self.mock = self.bin / 'slacklogger'
        private_write(self.mock, MOCK.replace('__PYTHON__', sys.executable).encode())
        os.chmod(self.mock, 0o700)
        self.bundle = self.build_bundle()

    def build_bundle(self):
        workspace = str(uuid.UUID(int=2))
        database = str(uuid.UUID(int=7))
        targets, locators, sources = [], [], []
        for ti in range(2):
            channel = f'C0000000{ti + 1}'
            targets.append(dict(workspace_id=workspace, channel_id=str(uuid.UUID(int=3 + ti)),
                                slack_team_id='T00000001', slack_channel_id=channel,
                                mapping_evidence_hash=str(ti + 1) * 64))
            for si in range(2):
                data = prep.encoded([dict(type='message', ts=f'19000000{ti}{si}.000001', user='U00000001',
                                          text=BODY)])
                path = self.originals / f'o-{ti}-{si}.json'
                private_write(path, data)
                sha = prep.sha(data)
                sources.append(dict(source_sha256=sha, source_kind='daily', size_bytes=len(data), records_seen=1,
                                    source_team_id='T00000001', source_channel_id=channel,
                                    mapping_evidence_hash=str(ti + 1) * 64,
                                    historical_scope_status='unique_historical_scope_evidence',
                                    unit_id=str(uuid.UUID(int=10 + ti * 2 + si))))
                locators.append(dict(source_sha256=sha, root_index=0, relative_path=path.name))
        plan = dict(version=1, database_identity=database, workspace_id=workspace,
                    db_logical_hash=prep.digest(['slacklogger.ledger.database.v1', database]),
                    slack_team_id='T00000001', targets=targets)
        plan_bytes = prep.encoded(plan)
        self.plan = self.inputs / 'plan.json'
        private_write(self.plan, plan_bytes)
        self.plan_sha = prep.sha(plan_bytes)
        inventory = dict(revision='public-native-inventory-v1', source_manifest_sha256='a' * 64,
                         manifest_batch_id='synthetic-runner', parser_revision='slack-standard-offline-v5',
                         mapping_revision='synthetic-approved-v1', sources=sources)
        _, artifacts = prep.prepare(plan, self.plan_sha, inventory, prep.digest(inventory),
                                    {entry['source_sha256']: entry for entry in locators},
                                    [self.originals], True)
        bundle = self.base / 'bundle'
        prep.write_bundle(bundle, artifacts)
        return bundle

    def checksums_sha(self):
        return prep.sha((self.bundle / 'checksums.json').read_bytes())

    def state(self, **values):
        data = {'committed': {}, 'attempts': [], 'fail': [], 'sleep': []}
        data.update(values)
        (self.bin / 'state.json').write_text(json.dumps(data))

    def read_state(self):
        return json.loads((self.bin / 'state.json').read_text())

    def env(self, **extra):
        env = {'PATH': os.environ.get('PATH', ''), 'HOME': os.environ.get('HOME', ''),
               'DATABASE_URL': DATABASE_URL, 'CURSOR_SIGNING_KEY': '0' * 64,
               'SLACK_BOT_TOKEN': SLACK_TOKEN}
        env.update(extra)
        return env

    def run(self, extra_args=(), env=None, bundle=None, checksums=None, slacklogger=None,
            observed_at=OBSERVED_AT, timeout_seconds=None):
        args = [sys.executable, '-B', str(RUNNER),
                '--bundle', str(bundle or self.bundle),
                '--checksums-sha256', checksums or self.checksums_sha(),
                '--plan', str(self.plan), '--plan-sha256', self.plan_sha,
                '--slacklogger', str(slacklogger or self.mock),
                '--observed-at', observed_at]
        if timeout_seconds is not None:
            args += ['--command-timeout-seconds', str(timeout_seconds)]
        args += list(extra_args)
        return subprocess.run(args, env=self.env() if env is None else env, capture_output=True, timeout=120)


class RunnerTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        root = os.environ.get('SLACKLOGGER_PUBLIC_NATIVE_TEST_ROOT')
        if not root:
            raise RuntimeError('Explicit approved OpenCode temporary root required')
        cls.root = Path(root).resolve()

    def fixture(self):
        return RunnerFixture(self.root)

    def attempts_for(self, fixture):
        return [tuple(item) for item in fixture.read_state()['attempts']]

    def batch_ids(self, fixture):
        ids = []
        runtime = json.loads((fixture.bundle / 'runtime-metadata.json').read_text())
        for batch in runtime['batches']:
            ids.append(batch)
        return ids

    def test_complete_run_is_sequential_with_runtime_attempts_and_no_body_or_secret(self):
        fixture = self.fixture()
        fixture.state()
        result = fixture.run()
        output = result.stdout + result.stderr
        self.assertEqual(result.returncode, 0, output.decode())
        batches = self.batch_ids(fixture)
        expected = []
        for batch in batches:
            for unit in batch['units']:
                expected.append((batch['batch_id'], unit['unit_index'], unit['attempt_id']))
        self.assertEqual(self.attempts_for(fixture), expected)
        self.assertIn(b'complete batches=2 units_committed=4', result.stdout)
        for forbidden in [BODY.encode(), b'SYNTHETIC-SECRET-VALUE', SLACK_TOKEN.encode(),
                          str(fixture.bundle).encode(), str(fixture.originals).encode()]:
            self.assertNotIn(forbidden, output)

    def test_failure_stops_immediately_and_reports_unit_attempt_and_exit_code(self):
        fixture = self.fixture()
        runtime = json.loads((fixture.bundle / 'runtime-metadata.json').read_text())
        first_batch = runtime['batches'][0]
        second_batch = runtime['batches'][1]
        fixture.state(fail=[[first_batch['batch_id'], 2]])
        result = fixture.run()
        self.assertEqual(result.returncode, 1)
        self.assertEqual(len(self.attempts_for(fixture)), 2)
        self.assertFalse(any(item[0] == second_batch['batch_id'] for item in self.attempts_for(fixture)))
        attempt = first_batch['units'][1]['attempt_id']
        line = (f'public-native-import: STOPPED reason=unit_failed batch=1 unit_index=2 '
                f'attempt_id={attempt} exit_code=7').encode()
        self.assertIn(line, result.stdout)
        self.assertNotIn(BODY.encode(), result.stdout + result.stderr)
        self.assertNotIn(b'SYNTHETIC-SECRET-VALUE', result.stdout + result.stderr)

    def test_resume_skips_completed_units_and_reuses_the_same_attempt(self):
        fixture = self.fixture()
        runtime = json.loads((fixture.bundle / 'runtime-metadata.json').read_text())
        first_batch = runtime['batches'][0]
        fixture.state(fail=[[first_batch['batch_id'], 2]])
        self.assertEqual(fixture.run().returncode, 1)
        state = fixture.read_state()
        state['fail'] = []
        (fixture.bin / 'state.json').write_text(json.dumps(state))
        result = fixture.run()
        self.assertEqual(result.returncode, 0, result.stdout.decode())
        attempts = self.attempts_for(fixture)
        first_unit_attempts = [item for item in attempts if item[0] == first_batch['batch_id'] and item[1] == 1]
        second_unit_attempts = [item for item in attempts if item[0] == first_batch['batch_id'] and item[1] == 2]
        self.assertEqual(len(first_unit_attempts), 1)  # unit 1 was complete and not rerun
        self.assertEqual(len(second_unit_attempts), 2)
        self.assertEqual(second_unit_attempts[0][2], second_unit_attempts[1][2])  # same attempt ID
        self.assertIn(b'complete batches=2 units_committed=3', result.stdout)

    def test_held_unit_stops_by_default_and_is_skipped_only_when_explicitly_accepted(self):
        fixture = self.fixture()
        runtime = json.loads((fixture.bundle / 'runtime-metadata.json').read_text())
        first_batch = runtime['batches'][0]
        fixture.state(partial=[[first_batch['batch_id'], 2]], lazy=True)
        result = fixture.run()
        self.assertEqual(result.returncode, 1)
        self.assertIn(b'reason=unit_failed batch=1 unit_index=2', result.stdout)
        self.assertIn(b'child_diagnostic=receipt_partial', result.stdout)
        # A partial receipt is never resumed by default.
        result = fixture.run()
        self.assertEqual(result.returncode, 1)
        self.assertIn(b'reason=status_requires_reconciliation batch=1', result.stdout)
        before = len(self.attempts_for(fixture))
        result = fixture.run(extra_args=['--accept-held-units'])
        self.assertEqual(result.returncode, 0, result.stdout.decode())
        self.assertIn(b'batch_complete_with_held batch=1', result.stdout)
        self.assertIn(b'held_units=1', result.stdout)
        attempts = self.attempts_for(fixture)[before:]
        # The held unit and the completed unit 1 are not re-run; only the second batch runs.
        self.assertFalse(any(item[0] == first_batch['batch_id'] for item in attempts))
        # Idempotent: accepting again changes nothing.
        before = len(self.attempts_for(fixture))
        self.assertEqual(fixture.run(extra_args=['--accept-held-units']).returncode, 0)
        self.assertEqual(len(self.attempts_for(fixture)), before)

    def test_held_unit_is_accepted_in_a_single_run_and_continues_to_later_units(self):
        fixture = self.fixture()
        runtime = json.loads((fixture.bundle / 'runtime-metadata.json').read_text())
        first_batch = runtime['batches'][0]
        fixture.state(partial=[[first_batch['batch_id'], 1]], lazy=True)
        result = fixture.run(extra_args=['--accept-held-units'])
        self.assertEqual(result.returncode, 0, result.stdout.decode())
        self.assertIn(b'held=true', result.stdout)
        self.assertIn(b'held_units_this_run=1', result.stdout)
        units = {item[1] for item in self.attempts_for(fixture) if item[0] == first_batch['batch_id']}
        self.assertEqual(units, {1, 2})

    def test_already_complete_run_exits_zero_without_any_import(self):
        fixture = self.fixture()
        fixture.state()
        self.assertEqual(fixture.run().returncode, 0)
        before = len(self.attempts_for(fixture))
        result = fixture.run()
        self.assertEqual(result.returncode, 0)
        self.assertIn(b'already_complete', result.stdout)
        self.assertEqual(len(self.attempts_for(fixture)), before)

    def test_unit_timeout_stops_the_run_and_keeps_the_attempt(self):
        fixture = self.fixture()
        runtime = json.loads((fixture.bundle / 'runtime-metadata.json').read_text())
        first = runtime['batches'][0]
        fixture.state(sleep=[[first['batch_id'], 1, 30]])
        result = fixture.run(timeout_seconds=1)
        self.assertEqual(result.returncode, 1)
        line = (f'STOPPED reason=unit_timeout batch=1 unit_index=1 '
                f'attempt_id={first["units"][0]["attempt_id"]}').encode()
        self.assertIn(line, result.stdout)
        self.assertEqual(len(self.attempts_for(fixture)), 1)

    def test_irregular_status_stops_before_any_unit(self):
        fixture = self.fixture()
        fixture.state(status_failed_units=1)
        result = fixture.run()
        self.assertEqual(result.returncode, 1)
        self.assertIn(b'reason=status_requires_reconciliation', result.stdout)
        self.assertEqual(self.attempts_for(fixture), [])

    def test_status_only_reports_counts_without_importing(self):
        fixture = self.fixture()
        fixture.state()
        result = fixture.run(extra_args=['--status-only'])
        self.assertEqual(result.returncode, 1)
        self.assertIn(b'complete=false', result.stdout)
        self.assertEqual(self.attempts_for(fixture), [])
        fixture.state()
        self.assertEqual(fixture.run().returncode, 0)
        result = fixture.run(extra_args=['--status-only'])
        self.assertEqual(result.returncode, 0)
        self.assertIn(b'complete=true', result.stdout)

    def test_pins_timestamps_env_paths_and_tampered_bundles_are_rejected_before_any_unit(self):
        fixture = self.fixture()
        fixture.state()
        self.assertEqual(fixture.run(checksums='b' * 64).returncode, 2)
        self.assertEqual(fixture.run(observed_at='2026-10-11T00:00:00').returncode, 2)
        self.assertEqual(fixture.run(slacklogger=Path('slacklogger')).returncode, 2)
        self.assertEqual(fixture.run(env={'PATH': os.environ.get('PATH', '')}).returncode, 2)
        manifest = fixture.bundle / 'manifest-0001.json'
        original = manifest.read_bytes()
        manifest.chmod(0o600)
        manifest.write_bytes(original + b' ')
        result = fixture.run()
        self.assertEqual(result.returncode, 2)
        self.assertEqual(self.attempts_for(fixture), [])
        self.assertNotIn(str(fixture.bundle).encode(), result.stderr)

    def test_child_environment_is_allowlisted_and_database_url_is_not_in_argv(self):
        fixture = self.fixture()
        fixture.state()
        # The mock exits 97/98 when Slack variables or the secret reach the child.
        result = fixture.run()
        self.assertEqual(result.returncode, 0, result.stdout.decode())
        self.assertNotIn(b'SYNTHETIC-SECRET-VALUE', result.stdout + result.stderr)

    def test_runner_source_flags_match_rust_cli_definitions(self):
        runtime_source = (REPOSITORY / 'apps' / 'slacklogger' / 'src' / 'public_import_runtime.rs').read_text(
            encoding='utf-8')
        main_source = (REPOSITORY / 'apps' / 'slacklogger' / 'src' / 'main.rs').read_text(encoding='utf-8')
        rust_flags = set(re.findall(r'#\[arg\(long\)\]\s*(?:pub\s+)?([a-z_0-9]+)\s*:', runtime_source))
        rust_flags |= set(re.findall(r'#\[arg\(long\)\]\s*(?:pub\s+)?([a-z_0-9]+)\s*:', main_source))
        source = RUNNER.read_text(encoding='utf-8')
        builders = source[source.index('def common_arguments'):source.index('def run_child')]
        builders += source[source.index('def run_unit'):source.index('def emit')]
        used = {flag.replace('-', '_') for flag in re.findall(r"'--([a-z0-9-]+)'", builders)}
        self.assertTrue(used)
        self.assertLessEqual(used, rust_flags)


if __name__ == '__main__':
    unittest.main()
