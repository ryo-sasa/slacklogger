"""Synthetic only. Every fixture/evidence directory is retained outside checkout."""
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
import uuid

SCRIPT = Path(__file__).resolve().parents[2] / 'scripts' / 'prepare-public-native.py'
spec = importlib.util.spec_from_file_location('public_native_prepare', SCRIPT)
prepare = importlib.util.module_from_spec(spec)
spec.loader.exec_module(prepare)


class PreparationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        root = os.environ.get('SLACKLOGGER_PUBLIC_NATIVE_TEST_ROOT')
        if not root:
            raise RuntimeError('Explicit approved OpenCode temporary root required')
        cls.evidence = Path(tempfile.mkdtemp(prefix='public-native-synthetic-', dir=root)).resolve()
        os.chmod(cls.evidence, 0o700)

    def setUp(self):
        self.work = self.evidence / str(uuid.uuid4())
        self.work.mkdir(mode=0o700)
        workspace = str(uuid.UUID(int=2))
        database = str(uuid.UUID(int=7))
        self.targets = [dict(workspace_id=workspace, channel_id=str(uuid.UUID(int=3 + i)),
            slack_team_id='T00000001', slack_channel_id=f'C0000000{i + 1}',
            mapping_evidence_hash=str(i + 1) * 64) for i in range(2)]
        self.plan = dict(version=1, database_identity=database, workspace_id=workspace,
            db_logical_hash=prepare.digest(['slacklogger.ledger.database.v1', database]),
            slack_team_id='T00000001', targets=self.targets)
        self.sources = []
        self.locators = []
        for index, target in enumerate(self.targets):
            data = prepare.encoded([dict(type='message', ts=f'190000000{index}.000001',
                user='U00000001', text='SYNTHETIC_BODY_DO_NOT_PRINT')])
            path = self.work / f'original-{index}.json'
            path.write_bytes(data)
            self.sources.append(dict(source_sha256=prepare.sha(data), source_kind='daily', size_bytes=len(data), records_seen=1,
                source_team_id=target['slack_team_id'], source_channel_id=target['slack_channel_id'],
                mapping_evidence_hash=target['mapping_evidence_hash'],
                historical_scope_status='unique_historical_scope_evidence', unit_id=str(uuid.UUID(int=10 + index))))
            self.locators.append(dict(source_sha256=prepare.sha(data), root_index=0, relative_path=path.name))
        self.inventory = dict(revision='public-native-inventory-v1', source_manifest_sha256='a' * 64,
            manifest_batch_id='synthetic-originals', parser_revision='slack-standard-offline-v5',
            mapping_revision='synthetic-approved-v1', sources=self.sources)

    def build(self, verify=False):
        return prepare.prepare(self.plan, prepare.digest(self.plan), self.inventory,
            prepare.digest(self.inventory), {x['source_sha256']: x for x in self.locators}, [self.work], verify)

    def test_two_channel_whole_file_identity_and_stable_replay(self):
        before = {p.name: (p.stat().st_mtime_ns, prepare.sha(p.read_bytes())) for p in self.work.glob('original-*')}
        summary, artifacts = self.build(True)
        self.assertEqual(summary['selected_sources'], 2)
        self.assertFalse(summary['coverage_complete'])
        self.assertEqual(artifacts, self.build(True)[1])
        wave = prepare.parse_json(artifacts['wave-0001.json'])
        self.assertEqual(len(wave['batches']), 2)
        for name, data in artifacts.items():
            if name.startswith('manifest-'):
                manifest = prepare.parse_json(data)
                self.assertEqual(manifest['batch']['parser_revision'], prepare.PUBLIC_IMPORT_PARSER_REVISION)
                unit = manifest['units'][0]
                self.assertIn(unit['original_source_sha256'], {s['source_sha256'] for s in self.sources})
                self.assertEqual(unit['observations'][0]['original_ordinal'], 0)
                coordinate = dict(source_sha256=unit['original_source_sha256'], direct_index_0based=0)
                self.assertEqual(unit['observations'][0]['observation_id'],
                    prepare.digest(dict(source_kind='daily', source_coordinate=coordinate)))
        self.assertEqual(before, {p.name: (p.stat().st_mtime_ns, prepare.sha(p.read_bytes()))
                                  for p in self.work.glob('original-*')})
        roots = prepare.parse_json(artifacts['roots.json'])
        self.assertEqual(roots, dict(revision='public-native-original-roots-v1', roots=[str(self.work)]))
        self.assertEqual(prepare.parse_json(artifacts['checksums.json'])['roots.json'],
                         prepare.sha(artifacts['roots.json']))

    def test_metadata_only_never_reads_originals_or_makes_runnable_wave(self):
        for path in self.work.glob('original-*'):
            path.unlink()  # Only this test's synthetic fixture, no production path.
        summary, artifacts = self.build(False)
        self.assertEqual(summary['state'], 'metadata_only_paths_pending')
        self.assertFalse(summary['originals_verified'])
        self.assertFalse(any(name.startswith('wave-') for name in artifacts))
        self.assertIsNone(prepare.parse_json(artifacts['locators-0001.json'])['entries'][0]['path'])

    def test_excluded_nonmember_other_team_oversized_and_ambiguous_are_pending_not_read(self):
        self.sources[0]['source_channel_id'] = 'C00000009'  # Future membership is not admission.
        summary, artifacts = self.build(True)
        self.assertEqual(summary['pending_by_reason'], {'outside_frozen_approved_targets': 1})
        self.assertEqual(summary['selected_sources'], 1)
        self.sources[0]['source_team_id'] = 'T00000009'
        self.assertEqual(self.build()[0]['selected_sources'], 1)
        self.sources[0].update(source_team_id='T00000001', source_channel_id='C00000001', records_seen=1001)
        self.assertEqual(self.build(True)[0]['pending_by_reason'], {'record_limit_exceeded': 1})
        self.sources[0].update(records_seen=1, size_bytes=prepare.SOURCE_LIMIT + 1)
        self.assertEqual(self.build(True)[0]['pending_by_reason'], {'input_too_large': 1})
        self.sources[0]['historical_scope_status'] = 'conflicting_historical_scope_evidence'
        self.assertEqual(self.build()[0]['pending_by_reason'], {'conflicting_historical_scope_evidence': 1})

    def test_plan_database_internal_id_and_mapping_tampering_rejected(self):
        self.plan['database_identity'] = str(uuid.UUID(int=99))
        with self.assertRaises(prepare.Rejected):
            self.build()
        self.plan['database_identity'] = str(uuid.UUID(int=7))
        self.plan['targets'][1]['channel_id'] = self.plan['targets'][0]['channel_id']
        with self.assertRaises(prepare.Rejected):
            self.build()
        self.plan['targets'][1]['channel_id'] = str(uuid.UUID(int=4))
        self.plan['targets'][0]['mapping_evidence_hash'] = 'wrong'
        with self.assertRaises(prepare.Rejected):
            self.build()
        self.plan['targets'][0]['mapping_evidence_hash'] = 'f' * 64
        self.assertEqual(self.build()[0]['pending_by_reason'], {'mapping_evidence_mismatch': 1})

    def test_symlink_hash_count_and_root_escape_rejected_without_body_output(self):
        self.sources[0]['source_sha256'] = 'f' * 64
        self.locators[0]['source_sha256'] = 'f' * 64
        with self.assertRaises(prepare.Rejected):
            self.build(True)
        self.sources[0]['source_sha256'] = prepare.sha((self.work / 'original-0.json').read_bytes())
        self.locators[0]['source_sha256'] = self.sources[0]['source_sha256']
        self.sources[0]['records_seen'] = 2
        with self.assertRaises(prepare.Rejected):
            self.build(True)
        self.sources[0]['records_seen'] = 1
        link = self.work / 'alias.json'
        link.symlink_to(self.work / 'original-0.json')
        self.locators[0]['relative_path'] = 'alias.json'
        with self.assertRaises((prepare.Rejected, OSError)):
            self.build(True)
        document = dict(revision='public-native-original-locators-v1', entries=self.locators)
        self.locators[0]['relative_path'] = '../escape.json'
        with self.assertRaises(prepare.Rejected):
            prepare.validate_locators(document, self.inventory)

    def test_original_archive_hardlinks_allowed_but_private_metadata_hardlinks_rejected(self):
        original = self.work / 'original-0.json'
        os.link(original, self.work / 'synthetic-original-hardlink')
        self.assertEqual(self.build(True)[0]['selected_sources'], 2)
        metadata = self.work / 'plan.json'
        data = prepare.encoded(self.plan)
        metadata.write_bytes(data)
        metadata.chmod(0o600)
        os.link(metadata, self.work / 'synthetic-metadata-hardlink')
        with self.assertRaises(prepare.Rejected):
            prepare.pinned_document(metadata, prepare.sha(data))

    def test_cli_private_pins_safe_summary_failure_evidence_and_no_source_copy(self):
        arguments = []
        for label, value in [('plan', self.plan), ('inventory', self.inventory),
            ('locators', dict(revision='public-native-original-locators-v1', entries=self.locators))]:
            path = self.work / f'{label}.json'
            data = prepare.encoded(value)
            path.write_bytes(data)
            path.chmod(0o600)
            arguments.extend([f'--{label}', str(path), f'--{label}-sha256', prepare.sha(data)])
        out = self.work / 'bundle'
        command = [sys.executable, str(SCRIPT), *arguments, '--original-root', str(self.work),
                   '--verify-originals', '--out', str(out)]
        result = subprocess.run(command, capture_output=True, timeout=30)
        (self.work / 'cli-success.stdout').write_bytes(result.stdout)
        (self.work / 'cli-success.stderr').write_bytes(result.stderr)
        self.assertEqual(result.returncode, 0)
        self.assertNotIn(b'SYNTHETIC_BODY_DO_NOT_PRINT', result.stdout + result.stderr)
        self.assertNotIn(str(self.work).encode(), result.stdout + result.stderr)
        self.assertTrue(all(p.stat().st_mode & 0o777 == 0o600 for p in out.iterdir()))
        self.assertEqual(out.stat().st_mode & 0o777, 0o700)
        self.assertFalse(any(p.name.startswith('original') for p in out.iterdir()))
        bad = subprocess.run(command, capture_output=True, timeout=30)
        (self.work / 'cli-replay-rejection.stdout').write_bytes(bad.stdout)
        (self.work / 'cli-replay-rejection.stderr').write_bytes(bad.stderr)
        self.assertEqual(bad.returncode, 2)  # fresh-output-only; failed evidence is retained.

    def test_duplicate_keys_unknown_fields_and_duplicate_source_rejected(self):
        with self.assertRaises(prepare.Rejected):
            prepare.parse_json(b'{"version":1,"version":1}')
        self.plan['allow_all'] = True
        with self.assertRaises(prepare.Rejected):
            self.build()
        del self.plan['allow_all']
        self.inventory['sources'].append(dict(self.sources[0]))
        with self.assertRaises(prepare.Rejected):
            self.build()

    def test_public_path_requires_explicit_v5_not_default_or_unrecognized_revision(self):
        for parser in ['slack-standard-offline-v4', 'slack-standard-offline-v6', 'native-v1']:
            self.inventory['parser_revision'] = parser
            with self.assertRaises(prepare.Rejected):
                self.build()

    def test_original_roots_must_be_explicit_bounded_nonoverlapping_not_blanket_root(self):
        for roots in [[Path('/')], [self.work, self.work], [self.work, self.work / 'child']]:
            with self.assertRaises((prepare.Rejected, OSError)):
                prepare.validate_original_roots(roots)

    def test_derived_excel_inventory_stays_outside_native_and_batch_bounds_keep_original_ordinals(self):
        self.sources[0]['source_kind'] = 'excel'
        self.assertEqual(self.build(True)[0]['pending_by_reason'], {'conversion_lineage_required': 1})
        self.sources[0]['source_kind'] = 'daily'
        template = self.sources[0]
        for index in range(15):
            source = dict(template, source_sha256=f'{index + 100:064x}',
                          unit_id=str(uuid.UUID(int=index + 100)), records_seen=1000)
            self.inventory['sources'].append(source)
        summary, artifacts = self.build(False)
        manifests = [prepare.parse_json(data) for name, data in artifacts.items() if name.startswith('manifest-')]
        self.assertGreater(summary['batch_count'], 2)
        self.assertTrue(all(len(prepare.encoded(m)) <= prepare.METADATA_LIMIT for m in manifests))
        for manifest in manifests:
            self.assertLessEqual(len(manifest['units']), prepare.MAX_UNITS)
            for unit in manifest['units']:
                self.assertEqual([o['original_ordinal'] for o in unit['observations']],
                                 list(range(len(unit['observations']))))
        old = {u['original_source_sha256']: (u['unit_id'], u['observations'])
               for m in manifests for u in m['units']}
        self.plan['targets'][0]['mapping_evidence_hash'] = 'f' * 64
        for source in self.inventory['sources']:
            if source['source_channel_id'] == self.plan['targets'][0]['slack_channel_id']:
                source['mapping_evidence_hash'] = 'f' * 64
        changed = [prepare.parse_json(data) for name, data in self.build(False)[1].items() if name.startswith('manifest-')]
        self.assertEqual(old, {u['original_source_sha256']: (u['unit_id'], u['observations'])
                               for m in changed for u in m['units']})


if __name__ == '__main__':
    unittest.main()
