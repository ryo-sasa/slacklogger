"""Synthetic-only tests for tests/owner-sql/synthetic_rollout.py.

No database, psql, Slack, SSH or network. Fixture directories live under
SLACKLOGGER_OWNER_SQL_TEST_ROOT (or the system temp directory) and are removed afterwards.
Run: python3 -B -m unittest discover -s tests/owner-sql -v
"""
import contextlib
import csv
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
HELPER = ROOT / 'tests' / 'owner-sql' / 'synthetic_rollout.py'
EXISTING_UUID = str(uuid.UUID(int=0xA000))
EXISTING_SLACK = 'C00000000'


def load_helper():
    spec = importlib.util.spec_from_file_location('synthetic_rollout', HELPER)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


helper = load_helper()
SLACK_TOKEN = re.compile(r'\b[CTU](?=[A-Z0-9]*[0-9])[A-Z0-9]{8,31}\b')


def read_csv(path):
    with open(path, encoding='utf-8', newline='') as handle:
        return list(csv.DictReader(handle))


class SyntheticRolloutTests(unittest.TestCase):
    def setUp(self):
        base = os.environ.get('SLACKLOGGER_OWNER_SQL_TEST_ROOT') or tempfile.gettempdir()
        self.base = Path(tempfile.mkdtemp(prefix='rollout-synthetic-', dir=os.path.realpath(base)))
        os.chmod(self.base, 0o700)

    def tearDown(self):
        shutil.rmtree(self.base, ignore_errors=True)

    def run_variant(self, variant, existing_uuid=EXISTING_UUID, existing_slack=EXISTING_SLACK, root=None):
        out, err = io.StringIO(), io.StringIO()
        argv = ['--root', str(root or self.base), '--variant', variant]
        if existing_uuid is not None:
            argv += ['--existing-uuid', existing_uuid]
        if existing_slack is not None:
            argv += ['--existing-slack', existing_slack]
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            code = helper.main(argv)
        return code, out.getvalue(), err.getvalue()

    def test_existing_variant_stages_140_rows_with_the_existing_one_listed_in_existing_ids(self):
        code, out, err = self.run_variant('existing')
        self.assertEqual(code, 0, err)
        receipt = json.loads(out)
        self.assertEqual(receipt['counts'], {
            'admissions': 0, 'existing_selected': 1, 'new_channels': 139,
            'scope_channels': 140, 'selected_channels': 140, 'targets': 140,
        })
        out_dir = self.base / 'existing-out'
        self.assertEqual(read_csv(out_dir / 'stage_existing.csv'),
                         [{'slack_channel_id': EXISTING_SLACK, 'id': EXISTING_UUID}])
        channels = read_csv(out_dir / 'stage_channels.csv')
        self.assertEqual({row['slack_channel_id'] for row in channels},
                         {f'C{i:08d}' for i in range(1, 140)})
        self.assertNotIn(EXISTING_SLACK, {row['slack_channel_id'] for row in channels})
        self.assertTrue(all(row['kind'] == 'public' and row['archived'] == 'false' for row in channels))
        targets = read_csv(out_dir / 'stage_targets.csv')
        self.assertEqual(len(targets), 140)
        self.assertTrue(all(row['enabled'] == 'false' and row['approved_scope'] == 'messages'
                            for row in targets))

    def test_missing_existing_ids_treats_the_existing_row_as_new_and_is_not_given_existing_ids(self):
        code, out, err = self.run_variant('missing-existing')
        self.assertEqual(code, 0, err)
        receipt = json.loads(out)
        self.assertEqual(receipt['counts']['existing_selected'], 0)
        self.assertEqual(receipt['counts']['new_channels'], 140)
        self.assertEqual(read_csv(self.base / 'missing-existing-out' / 'stage_existing.csv'), [])

    def test_existing_mismatch_gives_the_existing_channel_a_different_uuid_only(self):
        self.assertEqual(self.run_variant('existing')[0], 0)
        self.assertEqual(self.run_variant('existing-mismatch')[0], 0)
        plain = read_csv(self.base / 'existing-out' / 'stage_existing.csv')
        mismatch = read_csv(self.base / 'existing-mismatch-out' / 'stage_existing.csv')
        self.assertEqual(plain[0]['slack_channel_id'], mismatch[0]['slack_channel_id'])
        self.assertNotEqual(plain[0]['id'], mismatch[0]['id'])
        self.assertEqual(plain[0]['id'], EXISTING_UUID)

    def test_id_mismatch_moves_new_channel_uuids_and_keeps_the_slack_channels(self):
        self.assertEqual(self.run_variant('existing')[0], 0)
        self.assertEqual(self.run_variant('id-mismatch', existing_uuid=None, existing_slack=None)[0], 0)
        normal = read_csv(self.base / 'existing-out' / 'stage_channels.csv')
        mismatch = read_csv(self.base / 'id-mismatch-out' / 'stage_channels.csv')
        self.assertEqual({r['slack_channel_id'] for r in normal}, {r['slack_channel_id'] for r in mismatch})
        self.assertTrue({r['id'] for r in normal}.isdisjoint({r['id'] for r in mismatch}))

    def test_outputs_are_owner_only_and_stdout_carries_only_counts(self):
        code, out, err = self.run_variant('existing')
        self.assertEqual(code, 0, err)
        out_dir = self.base / 'existing-out'
        self.assertEqual(stat.S_IMODE(os.stat(out_dir).st_mode), 0o700)
        for name in ('stage_workspace.csv', 'stage_channels.csv', 'stage_existing.csv',
                     'stage_targets.csv', 'body.sql', 'dry.sql', 'apply.sql'):
            self.assertEqual(stat.S_IMODE(os.stat(out_dir / name).st_mode), 0o600, name)
        self.assertEqual(SLACK_TOKEN.findall(out), [])
        self.assertEqual(err, '')

    def test_generated_sql_has_no_literal_identifiers(self):
        self.assertEqual(self.run_variant('existing')[0], 0)
        for name in ('body.sql', 'verify.sql', 'dry.sql', 'apply.sql'):
            text = (self.base / 'existing-out' / name).read_text(encoding='utf-8')
            self.assertEqual(SLACK_TOKEN.findall(text), [], name)
            self.assertNotRegex(text, r'[0-9a-f]{8}-[0-9a-f]{4}-', name)

    def test_reuse_relative_root_repository_root_and_bad_existing_values_are_refused(self):
        self.assertEqual(self.run_variant('existing')[0], 0)
        code, _, err = self.run_variant('existing')
        self.assertEqual(code, 2)
        self.assertEqual(err, 'synthetic rollout refused: input_or_filesystem\n')
        self.assertNotIn(EXISTING_SLACK, err)
        self.assertEqual(helper.generate('relative-root', 'existing', EXISTING_UUID, EXISTING_SLACK), 2)
        self.assertEqual(helper.generate(str(ROOT / 'tests'), 'existing', EXISTING_UUID, EXISTING_SLACK), 2)
        self.assertEqual(helper.generate(str(self.base), 'existing', None, EXISTING_SLACK), 2)
        self.assertEqual(helper.generate(str(self.base), 'existing', 'not-a-uuid', EXISTING_SLACK), 2)
        self.assertEqual(helper.generate(str(self.base), 'existing', EXISTING_UUID, 'c0000'), 2)
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                helper.main(['--root', str(self.base), '--variant', 'unknown'])


if __name__ == '__main__':
    unittest.main()
