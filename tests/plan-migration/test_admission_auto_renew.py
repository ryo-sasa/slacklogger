"""Unit tests for scripts/admission_auto_renew.py after it follows the current generation (synthetic data only).

Slack (conversations.info), the reader and owner psql, and the database are replaced by a fake that keeps the
state text in memory. The plan, the windows, the schedule identity and the renewal generator are real: the plan
and the windows are written under a temporary directory and the generator runs as a subprocess on them.

Run: python3 -B -m unittest discover -s tests/plan-migration -v
"""
import argparse
import csv
import hashlib
import importlib.util
import json
from pathlib import Path
import shutil
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


ADM = _load('admission_auto_renew', ROOT / 'scripts' / 'admission_auto_renew.py')
U = _load('test_generate_target_addition', Path(__file__).with_name('test_generate_target_addition.py'))
gpm = U.gpm
planlib = U.planlib
TEAM = U.TEAM
cuid = U.cuid

# Generation A: 6 targets (4 public, 2 private). Generation B: A plus 2 more (5 public, 3 private).
ENTRIES_A = list(U.OLD_ENTRIES)
ENTRIES_B = ENTRIES_A + [('C300000001', cuid(41), 'public'), ('C800000009', cuid(42), 'private')]
BDIG = 'b' * 32


def sha_bytes(data):
    return hashlib.sha256(data).hexdigest()


class Generation:
    """A plan and its windows, written to disk, with the identity the schedule row would hold."""

    def __init__(self, directory, entries, label):
        self.plan = U.make_plan(entries)
        plan_bytes = planlib.encode_document(self.plan)
        self.sha = sha_bytes(plan_bytes)
        self.windows = U.make_windows(self.plan, self.sha)
        windows_bytes = planlib.encode_document(self.windows)
        self.identity = gpm.schedule_identity(self.plan, self.windows)
        (directory / ('public-collection-plan-%s.json' % label)).write_bytes(plan_bytes)
        (directory / ('public-collector-windows-%s.json' % label)).write_bytes(windows_bytes)
        self.mapping = [(t['slack_channel_id'], TG_KIND(t), TEAM) for t in self.plan['targets']]
        self.private = sum(1 for t in self.plan['targets'] if TG_KIND(t) == 'private')
        self.rows = len(self.plan['targets'])


def TG_KIND(target):
    return 'private' if target.get('channel_kind') == 'private' else 'public'


def state_text(rows, private, approvals, schedule, mapping, remaining=50.0, expired=0, flags=None, bdig=BDIG):
    count, distinct, identity = schedule
    lines = ['S|%d|%d|%d|%d|%s|%s|v' % (rows, rows if flags is None else flags, expired, private,
                                        remaining, bdig)]
    lines += ['P|%s|%d' % (sha, n) for sha, n in approvals]
    lines.append('H|%d|%d|%s' % (count, distinct, identity))
    lines += ['M|%s|%s|%s' % m for m in mapping]
    return '\n'.join(lines) + '\n'


class FakeDb:
    """Stands in for ADM.Db. read() returns the state texts in order; writes only record the call."""

    def __init__(self, states, post_remaining=168.0):
        self.states = list(states)
        self.post_remaining = post_remaining
        self.owner_calls = []
        self.copies = 0
        self.last_rows = 0

    def read(self, sql):
        if sql == ADM.STATE_SQL:
            text = self.states[0] if len(self.states) == 1 else self.states.pop(0)
            self.last_rows = int(text.split('\n')[0].split('|')[1])
            return text
        # post-check: the fake reports the rows unchanged, with the new expiry in hours
        return 'P|%d|%d|0|%d|%s|%s\n' % (self.last_rows, self.last_rows, self.last_rows,
                                         self.post_remaining, BDIG)

    def copy_out(self, sql, cwd, err_path):
        self.copies += 1
        with open(Path(cwd) / 'pre-apply.csv', 'w', encoding='utf-8', newline='') as handle:
            writer = csv.writer(handle)
            writer.writerow(['workspace_id', 'channel_id'])
            for n in range(self.last_rows):
                writer.writerow(['w', str(n)])

    def owner_file(self, sql_file, cwd, out_path, err_path):
        self.owner_calls.append(sql_file)
        return 0


class AdmissionFollowsGenerationTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(tempfile.mkdtemp(prefix='adm-gen-'))
        self.plan_dir = self.root / 'public'
        self.plan_dir.mkdir(mode=0o700)
        self.base = self.root / 'base'
        scripts = self.base / 'tool' / 'scripts'
        scripts.mkdir(parents=True)
        for name in ('renew_public_admission.py', 'generate_owner_channel_sql.py',
                     'generate_plan_migration.py', 'generate_public_collection_plan.py'):
            (scripts / name).symlink_to(ROOT / 'scripts' / name)
        ADM.ensure_private_dir(self.base)
        self.gen_a = Generation(self.plan_dir, ENTRIES_A, 'v4')
        self.gen_b = Generation(self.plan_dir, ENTRIES_B, 'v5')
        self.events = []
        self.fetches = []
        self._saved = (ADM.Db, ADM.fetch_info, ADM.slack_token)
        ADM.fetch_info = self._fake_fetch
        ADM.slack_token = lambda env_path: 'synthetic-token'

    def tearDown(self):
        ADM.Db, ADM.fetch_info, ADM.slack_token = self._saved
        shutil.rmtree(self.root, ignore_errors=True)

    def _fake_fetch(self, api, token, cid):
        self.fetches.append(cid)
        kind = self.kind_of[cid]
        body = {'ok': True, 'channel': {
            'id': cid, 'context_team_id': TEAM, 'is_channel': True, 'is_group': False,
            'is_private': kind == 'private', 'is_archived': False, 'is_member': True, 'is_im': False,
            'is_mpim': False, 'is_shared': False, 'is_org_shared': False, 'is_ext_shared': False}}
        return 200, json.dumps(body).encode('utf-8'), 1

    def _log(self, event, **fields):
        self.events.append((event, fields))

    def run_with(self, db, dry_run=True, ignore_window=False, plan_gen=None):
        self.kind_of = {cid: kind for cid, kind, _ in (plan_gen or self.gen_b).mapping}
        ADM.Db = lambda reader_cmd, owner_cmd: db
        argv = ['--base', str(self.base), '--reader-psql', '/nonexistent/psql', '--pace', '0',
                '--plan-dir', str(self.plan_dir)]
        if dry_run:
            argv.append('--dry-run')
        if ignore_window:
            argv.append('--ignore-window')
        args = ADM.build_parser().parse_args(argv)
        return ADM.run_once(args, self.base, 'run-test', self._log)

    def stop_code(self, db, **kwargs):
        with self.assertRaises(ADM.Stop) as caught:
            self.run_with(db, **kwargs)
        return caught.exception.code

    def test_not_due_changes_nothing(self):
        gen = self.gen_b
        db = FakeDb([state_text(gen.rows, gen.private, [(gen.sha, gen.rows)],
                                (1, 1, gen.identity), gen.mapping, remaining=200.0)])
        code, fields = self.run_with(db)
        self.assertEqual(code, 'not_due')
        self.assertEqual(self.fetches, [])
        self.assertEqual(db.owner_calls, [])

    def test_dry_run_follows_the_current_generation(self):
        # The database holds generation B (8 targets). Generation A is also on disk and must not be used.
        gen = self.gen_b
        db = FakeDb([state_text(gen.rows, gen.private, [(gen.sha, gen.rows)],
                                (1, 1, gen.identity), gen.mapping)])
        code, fields = self.run_with(db)
        self.assertEqual(code, 'dry_run_ok')
        self.assertEqual(fields['rows'], gen.rows)
        self.assertEqual(sorted(self.fetches), sorted(cid for cid, _, _ in gen.mapping))
        self.assertEqual(db.owner_calls, ['renewal-dry.sql'])
        self.assertIn('precheck_ok', [e for e, _ in self.events])

    def test_identity_mismatch_stops_before_slack(self):
        # The plan matches the approvals, but no windows file gives the schedule's identity.
        gen = self.gen_b
        wrong = 'f' * 64
        db = FakeDb([state_text(gen.rows, gen.private, [(gen.sha, gen.rows)],
                                (1, 1, wrong), gen.mapping)])
        self.assertEqual(self.stop_code(db), 'schedule_identity_mismatch')
        self.assertEqual(self.fetches, [])
        self.assertEqual(db.owner_calls, [])

    def test_missing_plan_file_stops(self):
        gen = self.gen_b
        (self.plan_dir / 'public-collection-plan-v5.json').unlink()
        db = FakeDb([state_text(gen.rows, gen.private, [(gen.sha, gen.rows)],
                                (1, 1, gen.identity), gen.mapping)])
        self.assertEqual(self.stop_code(db), 'plan_file_not_found')
        self.assertEqual(self.fetches, [])

    def test_mixed_approval_plans_stop(self):
        gen = self.gen_b
        other = self.gen_a.sha
        db = FakeDb([state_text(gen.rows, gen.private, [(gen.sha, 6), (other, 2)],
                                (1, 1, gen.identity), gen.mapping)])
        self.assertEqual(self.stop_code(db), 'approval_plan_mixed')
        self.assertEqual(self.fetches, [])

    def test_expired_row_stops(self):
        gen = self.gen_b
        db = FakeDb([state_text(gen.rows, gen.private, [(gen.sha, gen.rows)],
                                (1, 1, gen.identity), gen.mapping, expired=1)])
        self.assertEqual(self.stop_code(db), 'expired_present')
        self.assertEqual(self.fetches, [])

    def test_target_mismatch_stops_before_slack(self):
        gen = self.gen_b
        mapping = list(gen.mapping)
        mapping[0] = ('C999999999', mapping[0][1], TEAM)  # a channel the plan does not have
        db = FakeDb([state_text(gen.rows, gen.private, [(gen.sha, gen.rows)],
                                (1, 1, gen.identity), mapping)])
        self.assertEqual(self.stop_code(db), 'targets_db_mismatch')
        self.assertEqual(self.fetches, [])

    def test_private_count_mismatch_stops(self):
        gen = self.gen_b
        db = FakeDb([state_text(gen.rows, gen.private + 1, [(gen.sha, gen.rows)],
                                (1, 1, gen.identity), gen.mapping)])
        self.assertEqual(self.stop_code(db), 'kind_count_mismatch')
        self.assertEqual(self.fetches, [])

    def test_schedule_with_two_rows_stops(self):
        gen = self.gen_b
        db = FakeDb([state_text(gen.rows, gen.private, [(gen.sha, gen.rows)],
                                (2, 2, gen.identity), gen.mapping)])
        self.assertEqual(self.stop_code(db), 'schedule_row_invalid')

    def test_apply_renews_and_writes_a_restore_for_the_current_row_count(self):
        gen = self.gen_b
        db = FakeDb([state_text(gen.rows, gen.private, [(gen.sha, gen.rows)],
                                (1, 1, gen.identity), gen.mapping)])
        code, fields = self.run_with(db, dry_run=False)
        self.assertEqual(code, 'renewed')
        self.assertEqual(fields['rows'], gen.rows)
        self.assertEqual(db.owner_calls, ['renewal-dry.sql', 'renewal-apply.sql'])
        self.assertEqual(db.copies, 1)
        restore = list((self.base / 'work').glob('run-test/backup/restore.sql'))
        self.assertEqual(len(restore), 1)
        text = restore[0].read_text(encoding='utf-8')
        self.assertNotIn('__ROWS__', text)
        self.assertIn('<> %d THEN' % gen.rows, text)

    def test_state_change_before_apply_stops(self):
        gen = self.gen_b
        first = state_text(gen.rows, gen.private, [(gen.sha, gen.rows)], (1, 1, gen.identity), gen.mapping)
        changed = state_text(gen.rows, gen.private, [(gen.sha, gen.rows)], (1, 1, gen.identity), gen.mapping,
                             bdig='c' * 32)
        db = FakeDb([first, changed])
        self.assertEqual(self.stop_code(db, dry_run=False), 'state_changed_before_apply')
        self.assertEqual(db.owner_calls, ['renewal-dry.sql'])
        self.assertEqual(db.copies, 0)

    def test_ignore_window_runs_the_checks_when_not_due(self):
        gen = self.gen_b
        db = FakeDb([state_text(gen.rows, gen.private, [(gen.sha, gen.rows)],
                                (1, 1, gen.identity), gen.mapping, remaining=200.0)])
        code, _ = self.run_with(db, dry_run=True, ignore_window=True)
        self.assertEqual(code, 'dry_run_ok')
        self.assertEqual(db.owner_calls, ['renewal-dry.sql'])


class ParsingAndPinTests(unittest.TestCase):
    def test_parse_state_reads_summary_approvals_schedule_and_targets(self):
        text = state_text(2, 1, [('a' * 64, 2)], (1, 1, 'b' * 64), [('C1', 'public', 'T1'), ('C2', 'private', 'T1')],
                          remaining=12.5)
        summary, approvals, schedule, mapping = ADM.parse_state(text)
        self.assertEqual((summary['rows'], summary['private'], summary['remaining_h']), (2, 1, 12.5))
        self.assertEqual(approvals, [('a' * 64, 2)])
        self.assertEqual(schedule, {'count': 1, 'distinct': 1, 'identity': 'b' * 64})
        self.assertEqual(mapping, [('C1', 'public', 'T1'), ('C2', 'private', 'T1')])

    def test_parse_state_rejects_an_unknown_line(self):
        with self.assertRaises(ADM.Stop) as caught:
            ADM.parse_state('X|1|2\n')
        self.assertEqual(caught.exception.code, 'state_unexpected_output')

    def test_parse_state_rejects_a_bad_plan_sha(self):
        text = state_text(1, 0, [('not-a-sha', 1)], (1, 1, 'b' * 64), [('C1', 'public', 'T1')])
        with self.assertRaises(ADM.Stop) as caught:
            ADM.parse_state(text)
        self.assertEqual(caught.exception.code, 'plan_sha_invalid')

    def test_restore_sql_has_no_fixed_row_count(self):
        self.assertIn('__ROWS__', ADM.RESTORE_SQL)
        self.assertNotIn('<> 170', ADM.RESTORE_SQL)

    def test_tool_pin_mismatch_is_refused(self):
        root = Path(tempfile.mkdtemp(prefix='adm-pin-'))
        try:
            (root / 'tool' / 'scripts').mkdir(parents=True)
            (root / 'tool' / 'scripts' / 'generate_plan_migration.py').write_text('x = 1\n', encoding='utf-8')
            with self.assertRaises(ADM.Stop) as caught:
                ADM.load_tool(str(root), 'generate_plan_migration.py', ADM.PLAN_TOOL_SHA256, 'plan_tool_sha_mismatch')
            self.assertEqual(caught.exception.code, 'plan_tool_sha_mismatch')
        finally:
            shutil.rmtree(root, ignore_errors=True)


if __name__ == '__main__':
    unittest.main()
