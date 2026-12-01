"""Synthetic only. Fixture bodies carry a marker that must never reach any output."""
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import uuid
import argparse

REPOSITORY = Path(__file__).resolve().parents[2]
GENERATOR = REPOSITORY / 'scripts' / 'generate_public_native_inventory.py'
PREPARE = REPOSITORY / 'scripts' / 'prepare-public-native.py'
spec = importlib.util.spec_from_file_location('generate_public_native_inventory', GENERATOR)
gen = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gen)
prep = gen.prep

BODY_MARKER = b'SYNTHETIC_BODY_DO_NOT_PRINT'
TEAM = 'T00000001'
SCOPE = '3' * 64
HISTORICAL = 'f' * 64
NFC_ALPHA = 'café-alpha'
NFD_ALPHA = 'café-alpha'  # Same visible name, decomposed on disk.


def private_write(path, data):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'wb') as file:
        file.write(data)
    os.chmod(path, 0o600)


def daily(index):
    return prep.encoded([dict(type='message', ts=f'1900000{index:03d}.000001', user='U00000001',
                              text=BODY_MARKER.decode())])


class Fixture:
    """Builds a self-consistent synthetic export, metadata, approval, plan and pilot list."""

    def __init__(self, root):
        self.base = Path(tempfile.mkdtemp(prefix='public-native-gen-', dir=root)).resolve()
        os.chmod(self.base, 0o700)
        self.export = self.base / 'export'
        self.export.mkdir(mode=0o700)
        self.inputs = self.base / 'inputs'
        self.inputs.mkdir(mode=0o700)
        self.out = self.base / 'outparent'
        self.out.mkdir(mode=0o700)
        self.channels = [
            dict(id='C00000001', name=NFC_ALPHA, kind='public', archived=False, bot_member=True, shared=False),
            dict(id='C00000002', name='synthetic-beta', kind='public', archived=False, bot_member=True, shared=False),
            dict(id='C00000003', name='synthetic-gamma', kind='public', archived=False, bot_member=True, shared=False),
        ]
        self.pilot = ['C00000001', 'C00000002']
        self.plan_team = TEAM
        self.approval_overrides = {}
        self.bad_mapping_channel = None
        self.make_export()

    def make_export(self):
        alpha = self.export / NFD_ALPHA
        beta = self.export / 'synthetic-beta'
        gamma = self.export / 'synthetic-gamma'
        for directory in [alpha, beta, gamma]:
            directory.mkdir(mode=0o700)
        private_write(alpha / '2026-01-01.json', daily(1))
        private_write(alpha / '2026-01-02.json', daily(2))
        private_write(alpha / 'channels.json', b'[]')
        private_write(beta / '2026-01-01.json', daily(3))
        private_write(gamma / '2026-01-01.json', daily(4))

    def write(self):
        metadata = dict(version=1, generated_at='2026-10-11T00:00:00Z', scope_sha256=SCOPE,
                        team_id=TEAM, channels=self.channels, summary=dict(requested=3))
        metadata_bytes = prep.encoded(metadata)
        metadata_sha = prep.sha(metadata_bytes)
        private_write(self.inputs / 'channel-metadata.json', metadata_bytes)
        approval = dict(approval_state='approved_by_owner', approves=['collection', 'historical_import'],
                        scope_count=len(self.channels), scope_sha256=SCOPE,
                        channel_metadata_names_sha256=metadata_sha, historical_mapping_sha256=HISTORICAL)
        approval.update(self.approval_overrides)
        approval_bytes = prep.encoded(approval)
        approval_sha = prep.sha(approval_bytes)
        private_write(self.inputs / 'approval.json', approval_bytes)
        database = str(uuid.UUID(int=7))
        workspace = str(uuid.UUID(int=2))
        targets = []
        for index, channel in enumerate(self.channels):
            mapping = gen.expected_mapping_hash(self.plan_team, channel['id'], HISTORICAL, approval_sha)
            if channel['id'] == self.bad_mapping_channel:
                mapping = 'e' * 64
            targets.append(dict(workspace_id=workspace, channel_id=str(uuid.UUID(int=3 + index)),
                                slack_team_id=self.plan_team, slack_channel_id=channel['id'],
                                mapping_evidence_hash=mapping))
        plan = dict(version=1, database_identity=database, workspace_id=workspace,
                    db_logical_hash=prep.digest(['slacklogger.ledger.database.v1', database]),
                    slack_team_id=self.plan_team, targets=targets)
        plan_bytes = prep.encoded(plan)
        private_write(self.inputs / 'public-collection-plan.json', plan_bytes)
        pilot_bytes = prep.encoded({'slack_channel_ids': self.pilot})
        private_write(self.inputs / 'pilot-ids.json', pilot_bytes)
        definition = b'# mapping_evidence_hash definition\n'
        private_write(self.inputs / 'mapping-evidence-hash-definition-2026-10-11.md', definition)
        self.args = argparse.Namespace(
            plan=self.inputs / 'public-collection-plan.json', plan_sha256=prep.sha(plan_bytes),
            channel_metadata=self.inputs / 'channel-metadata.json', channel_metadata_sha256=metadata_sha,
            approval=self.inputs / 'approval.json', approval_sha256=approval_sha,
            mapping_definition=self.inputs / 'mapping-evidence-hash-definition-2026-10-11.md',
            mapping_definition_sha256=prep.sha(definition),
            pilot_ids=self.inputs / 'pilot-ids.json', pilot_ids_sha256=prep.sha(pilot_bytes),
            export_root=self.export, manifest_batch_id='synthetic-pilot-2026-10-11',
            out=None)
        return self.args

    def run(self, name='bundle', **overrides):
        args = argparse.Namespace(**vars(self.args))
        for key, value in overrides.items():
            setattr(args, key, value)
        args.out = self.out / name
        return gen.generate(args)


class ReadRecorder:
    """Records every path the generator asks the reader to open."""

    def __enter__(self):
        self.paths = []
        self.original = prep.read_file

        def recording(path, limit, private):
            self.paths.append(str(path))
            return self.original(path, limit, private)

        prep.read_file = recording
        return self

    def __exit__(self, *exc):
        prep.read_file = self.original
        return False


class GeneratorTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        root = os.environ.get('SLACKLOGGER_PUBLIC_NATIVE_TEST_ROOT')
        if not root:
            raise RuntimeError('Explicit approved OpenCode temporary root required')
        cls.root = Path(root).resolve()

    def fixture(self):
        fixture = Fixture(self.root)
        fixture.write()
        return fixture

    def bundle_files(self, out):
        return {p.name: p.read_bytes() for p in out.iterdir()}

    def test_normal_generation_counts_pending_and_no_body_in_outputs(self):
        fixture = self.fixture()
        with ReadRecorder() as reads:
            summary = fixture.run()
        out = fixture.out / 'bundle'
        self.assertEqual(summary['inventory_sources'], 3)
        self.assertEqual(summary['pending_sources'], 1)  # channels.json only
        self.assertEqual(summary['records_seen_total'], 3)
        self.assertFalse(any('synthetic-gamma' in p for p in reads.paths))  # not a pilot
        self.assertEqual(out.stat().st_mode & 0o777, 0o700)
        self.assertEqual(set(p.name for p in out.iterdir()),
                         {'inventory.json', 'locators.json', 'pending.json', 'generation-receipt.safe.json'})
        self.assertTrue(all(p.stat().st_mode & 0o777 == 0o600 for p in out.iterdir()))
        for data in self.bundle_files(out).values():
            self.assertNotIn(BODY_MARKER, data)
        inventory = prep.parse_json((out / 'inventory.json').read_bytes())
        self.assertEqual(inventory['revision'], 'public-native-inventory-v1')
        self.assertEqual(inventory['parser_revision'], 'slack-standard-offline-v5')
        self.assertEqual(inventory['mapping_revision'], 'mapping-evidence-hash-definition-2026-10-11')
        self.assertEqual(len({s['unit_id'] for s in inventory['sources']}), 3)
        for source in inventory['sources']:
            self.assertEqual(source['source_kind'], 'daily')
            self.assertEqual(source['historical_scope_status'], gen.HISTORICAL_STATUS)

    def test_nfd_directory_matches_nfc_metadata_and_ambiguity_rejected(self):
        self.assertEqual(gen.find_channel_directory([NFD_ALPHA, 'other'], NFC_ALPHA), NFD_ALPHA)
        with self.assertRaises(prep.Rejected):
            gen.find_channel_directory(['missing'], NFC_ALPHA)
        with self.assertRaises(prep.Rejected):
            gen.find_channel_directory([NFD_ALPHA, NFC_ALPHA], NFC_ALPHA)  # two matches after NFC
        with self.assertRaises(prep.Rejected):
            gen.find_channel_directory(['x'], 'a/b')

    def test_oversized_file_is_pending_and_never_opened(self):
        fixture = self.fixture()
        big = fixture.export / 'synthetic-beta' / '2026-01-03.json'
        with open(big, 'wb') as file:
            file.truncate(prep.SOURCE_LIMIT + 1)
        os.chmod(big, 0o600)
        with ReadRecorder() as reads:
            summary = fixture.run()
        self.assertEqual(summary['pending_sources'], 2)
        self.assertNotIn(str(big), reads.paths)
        out = fixture.out / 'bundle'
        pending = prep.parse_json((out / 'pending.json').read_bytes())['sources']
        reasons = sorted(item['reason'] for item in pending)
        self.assertEqual(reasons, ['input_too_large', 'non_daily_file'])
        big_entry = [item for item in pending if item['reason'] == 'input_too_large'][0]
        self.assertEqual(big_entry['size_bytes'], prep.SOURCE_LIMIT + 1)
        self.assertIsNone(big_entry['records_seen'])

    def test_row_limit_empty_shape_json_and_name_are_pending(self):
        fixture = self.fixture()
        beta = fixture.export / 'synthetic-beta'
        private_write(beta / '2026-01-04.json', prep.encoded(list(range(1001))))
        private_write(beta / '2026-01-05.json', b'[]')
        private_write(beta / '2026-01-06.json', b'{"a":1}')
        private_write(beta / '2026-01-07.json', b'[1,')
        private_write(beta / '2026-02-30.json', daily(9))
        summary = fixture.run()
        pending = prep.parse_json((fixture.out / 'bundle' / 'pending.json').read_bytes())['sources']
        reasons = sorted(item['reason'] for item in pending)
        self.assertEqual(reasons, sorted(['record_limit_exceeded', 'empty_daily_file', 'daily_not_array',
                                          'invalid_daily_json', 'invalid_daily_name', 'non_daily_file']))
        limit = [item for item in pending if item['reason'] == 'record_limit_exceeded'][0]
        self.assertEqual(limit['records_seen'], 1001)
        self.assertEqual(summary['inventory_sources'], 3)

    def test_symlink_and_non_regular_entries_are_pending_and_not_read(self):
        fixture = self.fixture()
        alpha = fixture.export / NFD_ALPHA
        os.symlink(alpha / '2026-01-01.json', alpha / '2026-01-09.json')
        (alpha / '2026-01-10.json').mkdir(mode=0o700)
        with ReadRecorder() as reads:
            fixture.run()
        self.assertNotIn(str(alpha / '2026-01-09.json'), reads.paths)
        pending = prep.parse_json((fixture.out / 'bundle' / 'pending.json').read_bytes())['sources']
        reasons = sorted(item['reason'] for item in pending)
        self.assertIn('symlink_rejected', reasons)
        self.assertIn('not_regular_file', reasons)

    def test_duplicate_content_is_pending_and_unit_ids_stay_unique(self):
        fixture = self.fixture()
        alpha = fixture.export / NFD_ALPHA
        private_write(alpha / '2026-01-11.json', (alpha / '2026-01-01.json').read_bytes())
        summary = fixture.run()
        self.assertEqual(summary['inventory_sources'], 3)
        pending = prep.parse_json((fixture.out / 'bundle' / 'pending.json').read_bytes())['sources']
        self.assertIn('duplicate_source_sha256', [item['reason'] for item in pending])
        inventory = prep.parse_json((fixture.out / 'bundle' / 'inventory.json').read_bytes())
        shas = [s['source_sha256'] for s in inventory['sources']]
        units = [s['unit_id'] for s in inventory['sources']]
        self.assertEqual(len(set(shas)), len(shas))
        self.assertEqual(len(set(units)), len(units))

    def test_pin_approval_scope_and_mapping_mismatches_rejected(self):
        fixture = self.fixture()
        wrong = prep.sha(b'other')
        with self.assertRaises(prep.Rejected):
            fixture.run(plan_sha256=wrong)
        with self.assertRaises(prep.Rejected):
            fixture.run(pilot_ids_sha256=wrong)
        with self.assertRaises(prep.Rejected):
            fixture.run(manifest_batch_id='Not Valid')

        fixture = Fixture(self.root)
        fixture.approval_overrides = dict(approval_state='pending')
        fixture.write()
        with self.assertRaises(prep.Rejected):
            fixture.run()

        fixture = Fixture(self.root)
        fixture.approval_overrides = dict(scope_count=2)
        fixture.write()
        with self.assertRaises(prep.Rejected):
            fixture.run()

        fixture = Fixture(self.root)
        fixture.bad_mapping_channel = 'C00000001'
        fixture.write()
        with self.assertRaises(prep.Rejected):
            fixture.run()

        fixture = Fixture(self.root)
        fixture.pilot = ['C00000009']
        fixture.write()
        with self.assertRaises(prep.Rejected):
            fixture.run()

        fixture = Fixture(self.root)
        fixture.channels[1]['archived'] = True
        fixture.write()
        with self.assertRaises(prep.Rejected):
            fixture.run()

        fixture = Fixture(self.root)
        fixture.plan_team = 'T00000009'
        fixture.write()
        with self.assertRaises(prep.Rejected):
            fixture.run()

    def test_output_must_be_fresh_and_outside_checkout(self):
        fixture = self.fixture()
        fixture.run()
        with self.assertRaises(prep.Rejected):
            fixture.run()  # existing output directory
        with self.assertRaises(prep.Rejected):
            self._inside_checkout(fixture)

    def _inside_checkout(self, fixture):
        args = argparse.Namespace(**vars(fixture.args))
        args.out = REPOSITORY / 'tests' / f'never-created-{uuid.uuid4()}'
        return gen.generate(args)

    def test_export_root_inside_checkout_is_rejected(self):
        fixture = self.fixture()
        with self.assertRaises(prep.Rejected):
            fixture.run(export_root=REPOSITORY / 'tests')

    def test_deterministic_outputs_for_same_inputs(self):
        fixture = self.fixture()
        fixture.run(name='first')
        fixture.run(name='second')
        first = self.bundle_files(fixture.out / 'first')
        second = self.bundle_files(fixture.out / 'second')
        self.assertEqual(first['inventory.json'], second['inventory.json'])
        self.assertEqual(first['pending.json'], second['pending.json'])

    def test_cli_and_prepare_verify_accepts_generated_bundle(self):
        fixture = self.fixture()
        inventory_dir = fixture.base / 'cli'
        command = [sys.executable, '-B', str(GENERATOR),
                   '--plan', str(fixture.args.plan), '--plan-sha256', fixture.args.plan_sha256,
                   '--channel-metadata', str(fixture.args.channel_metadata),
                   '--channel-metadata-sha256', fixture.args.channel_metadata_sha256,
                   '--approval', str(fixture.args.approval), '--approval-sha256', fixture.args.approval_sha256,
                   '--mapping-definition', str(fixture.args.mapping_definition),
                   '--mapping-definition-sha256', fixture.args.mapping_definition_sha256,
                   '--pilot-ids', str(fixture.args.pilot_ids), '--pilot-ids-sha256', fixture.args.pilot_ids_sha256,
                   '--export-root', str(fixture.export), '--manifest-batch-id', 'synthetic-pilot-2026-10-11',
                   '--out', str(inventory_dir)]
        result = subprocess.run(command, capture_output=True, timeout=60)
        (fixture.base / 'gen-stdout.txt').write_bytes(result.stdout)
        self.assertEqual(result.returncode, 0, result.stderr.decode())
        self.assertNotIn(BODY_MARKER, result.stdout + result.stderr)
        summary = json.loads(result.stdout)
        inventory_sha = summary['inventory_sha256']
        locators = inventory_dir / 'locators.json'
        locator_sha = prep.sha(locators.read_bytes())
        plan_sha = fixture.args.plan_sha256
        prepared = fixture.base / 'prepared'
        prepare = subprocess.run(
            [sys.executable, '-B', str(PREPARE), '--plan', str(fixture.args.plan), '--plan-sha256', plan_sha,
             '--inventory', str(inventory_dir / 'inventory.json'), '--inventory-sha256', inventory_sha,
             '--locators', str(locators), '--locators-sha256', locator_sha,
             '--original-root', str(fixture.export), '--verify-originals', '--out', str(prepared)],
            capture_output=True, timeout=60)
        self.assertEqual(prepare.returncode, 0, prepare.stderr.decode())
        self.assertNotIn(BODY_MARKER, prepare.stdout + prepare.stderr)
        report = json.loads(prepare.stdout)
        self.assertEqual(report['selected_sources'], 3)
        self.assertEqual(report['pending_sources'], 0)
        self.assertTrue(report['originals_verified'])
        self.assertFalse(report['coverage_complete'])
        self.assertEqual(report['state'], 'originals_verified_runtime_admission_pending')
        self.assertTrue(all(p.stat().st_mode & 0o777 == 0o600 for p in prepared.iterdir()))
        self.assertFalse(any(p.name.startswith('original') for p in prepared.iterdir()))


if __name__ == '__main__':
    unittest.main()
