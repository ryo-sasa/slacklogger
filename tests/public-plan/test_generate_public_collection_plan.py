"""Synthetic-only tests for scripts/generate_public_collection_plan.py.

No real Slack, database, channel, UUID or hash values. Output directories are
created under SLACKLOGGER_PUBLIC_PLAN_TEST_ROOT (or the system temp directory).
Run: python3 -B -m unittest discover -s tests/public-plan -v
"""
import contextlib
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import stat
import tempfile
import time
import unittest
import uuid

ROOT = Path(__file__).resolve().parents[2]
GENERATOR = ROOT / 'scripts' / 'generate_public_collection_plan.py'
PREPARE = ROOT / 'scripts' / 'prepare-public-native.py'
RUST_CORE = ROOT / 'crates' / 'archive-core' / 'src' / 'public_collection.rs'
RUST_RUNTIME = ROOT / 'apps' / 'slacklogger' / 'src' / 'public_collector_runtime.rs'


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


gen = load('generate_public_collection_plan', GENERATOR)
prepare = load('public_native_prepare_for_crosscheck', PREPARE)

PLAN = 'public-collection-plan.json'
WINDOWS = 'public-collector-windows.json'
PREVIEW = 'schedule-preview.safe.json'
RECEIPT = 'generation-receipt.safe.json'
COUNT = 140

UUID_RE = re.compile(rb'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}')
SLACK_ID_RE = re.compile(rb'\b[CTUGD][A-Z0-9]{8,31}\b')


def sha(data):
    return hashlib.sha256(data).hexdigest()


def slack_channel(index):
    return f'C{index:08d}'


def channel_uuid(index):
    # Hex letters included so uppercase variants differ from the canonical form.
    return str(uuid.UUID(int=0xA000 + index))


def evidence(index):
    return sha(f'synthetic-evidence-{index}'.encode())


class GenerationTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        root = os.environ.get('SLACKLOGGER_PUBLIC_PLAN_TEST_ROOT') or tempfile.gettempdir()
        cls.root = Path(tempfile.mkdtemp(prefix='public-plan-synthetic-', dir=os.path.realpath(root)))
        os.chmod(cls.root, 0o700)

    def setUp(self):
        self.work = Path(tempfile.mkdtemp(dir=self.root))
        self.out = Path(tempfile.mkdtemp(dir=self.root))
        os.chmod(self.out, 0o700)
        self.scope_doc = {'slack_channel_ids': [slack_channel(i) for i in range(1, COUNT + 1)]}
        self.map_doc = {
            slack_channel(i): {'channel_id': channel_uuid(i), 'mapping_evidence_hash': evidence(i)}
            for i in range(1, COUNT + 1)
        }
        self.overrides_doc = None
        self.raw_map = None
        self.install_inputs()
        self.base = {
            '--database-identity': str(uuid.UUID(int=2)),
            '--workspace-id': str(uuid.UUID(int=1)),
            '--slack-team-id': 'T00000001',
            '--workspace-slug': 'synthetic-workspace',
            '--schedule-epoch': '1700000000.000000',
            '--minimum-turn-gap-seconds': '60',
            '--continuation-gap-seconds': '1800',
            '--overlap-seconds': '600',
            '--round-interval-seconds': '60',
            '--max-turns-per-round': '1',
            '--page-requests-per-turn': '1',
            '--turn-timeout-seconds': '30',
            '--method-minimum-intervals-ms': '1000,1000,1000,1000,1000,1000,1000,1000',
            '--enabled': 'true',
            '--bootstrap-start': '1699000000.000000',
            '--observation-start': '1700000000.000000',
            '--backfill-oldest': '1699000000.000000',
            '--backfill-latest': '1700000000.000000',
            '--out-dir': str(self.out),
        }

    def install_inputs(self):
        scope_bytes = json.dumps(self.scope_doc, indent=1).encode()
        map_bytes = self.raw_map if self.raw_map is not None else json.dumps(self.map_doc, indent=1).encode()
        self.scope_path = self.work / 'scope.json'
        self.map_path = self.work / 'channel-map.json'
        self.scope_path.write_bytes(scope_bytes)
        self.map_path.write_bytes(map_bytes)
        self.scope_sha = sha(scope_bytes)
        self.map_sha = sha(map_bytes)
        if self.overrides_doc is not None:
            self.overrides_path = self.work / 'overrides.json'
            self.overrides_bytes = json.dumps(self.overrides_doc, indent=1).encode()
            self.overrides_path.write_bytes(self.overrides_bytes)

    def argv(self, changes=None):
        args = dict(self.base)
        args.update({
            '--scope': str(self.scope_path),
            '--scope-sha256': self.scope_sha,
            '--channel-map': str(self.map_path),
            '--channel-map-sha256': self.map_sha,
        })
        if self.overrides_doc is not None:
            args['--target-overrides'] = str(self.overrides_path)
            args['--target-overrides-sha256'] = sha(self.overrides_bytes)
        args.update(changes or {})
        flat = []
        for flag, value in args.items():
            if value is not None:
                flat.extend([flag, value])
        return flat

    def run_tool(self, changes=None):
        out, err = io.StringIO(), io.StringIO()
        try:
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
                code = gen.main(self.argv(changes))
        except SystemExit as exc:
            code = exc.code
        return code, err.getvalue()

    def assertRejected(self, changes, code_name):
        code, err = self.run_tool(changes)
        self.assertEqual(code, 2, err)
        self.assertIn(f'rejected: {code_name}', err)
        return err

    def assertArgparseRejected(self, changes):
        code, _ = self.run_tool(changes)
        self.assertEqual(code, 2)

    def output_names(self):
        return sorted(p.name for p in self.out.iterdir())

    def read_output(self, name):
        return (self.out / name).read_bytes()


class SuccessTests(GenerationTests):
    def test_generates_outputs_with_consistent_hashes_and_modes(self):
        code, err = self.run_tool()
        self.assertEqual(code, 0, err)
        plan_bytes = self.read_output(PLAN)
        windows_bytes = self.read_output(WINDOWS)
        receipt = json.loads(self.read_output(RECEIPT))
        plan = json.loads(plan_bytes)
        windows = json.loads(windows_bytes)

        self.assertEqual(self.output_names(), sorted([PLAN, WINDOWS, PREVIEW, RECEIPT]))
        self.assertEqual(receipt['plan_sha256'], sha(plan_bytes))
        self.assertEqual(receipt['windows_sha256'], sha(windows_bytes))
        self.assertEqual(windows['plan_sha256'], sha(plan_bytes))
        self.assertEqual(receipt['outputs_sha256'][PLAN], sha(plan_bytes))
        self.assertEqual(receipt['outputs_sha256'][WINDOWS], sha(windows_bytes))
        self.assertEqual(receipt['outputs_sha256'][PREVIEW], sha(self.read_output(PREVIEW)))
        self.assertEqual(receipt['input_sha256']['scope'], self.scope_sha)
        self.assertEqual(receipt['counts'], {'scope_channels': COUNT, 'enabled_targets': COUNT,
                                             'overridden_targets': 0})
        self.assertEqual(receipt['validation']['rust_validate'], 'not_run')
        for name in (PLAN, WINDOWS, PREVIEW, RECEIPT):
            self.assertEqual(stat.S_IMODE(os.stat(self.out / name).st_mode), 0o600, name)
        self.assertEqual(stat.S_IMODE(os.stat(self.out).st_mode), 0o700)

        self.assertEqual(len(plan['targets']), COUNT)
        self.assertEqual(len(windows['targets']), COUNT)
        self.assertEqual(windows['interval_seconds'], 14400)
        self.assertEqual(windows['method_minimum_intervals_ms'], [1000] * 8)
        self.assertTrue(all(t['enabled'] is True for t in windows['targets']))

    def test_plan_hash_and_validation_agree_with_prepare_script(self):
        code, err = self.run_tool()
        self.assertEqual(code, 0, err)
        plan = json.loads(self.read_output(PLAN))
        identity = plan['database_identity']
        self.assertEqual(plan['db_logical_hash'],
                         prepare.digest(['slacklogger.ledger.database.v1', identity]))
        self.assertEqual(plan['db_logical_hash'], gen.database_logical_hash(identity))
        prepare.validate_plan(plan)
        self.assertEqual(gen.validate_plan_document(plan), plan['targets'])

    def test_preview_slots_are_distinct_and_within_reference_range(self):
        code, err = self.run_tool()
        self.assertEqual(code, 0, err)
        preview = json.loads(self.read_output(PREVIEW))
        self.assertEqual(preview['target_count'], COUNT)
        self.assertEqual(len(preview['slots']), COUNT)
        self.assertEqual(len({s['observation_first_slot'] for s in preview['slots']}), COUNT)
        self.assertEqual(len({s['backfill_first_slot'] for s in preview['slots']}), COUNT)
        low = float(preview['observation_gap_seconds']['min'])
        high = float(preview['observation_gap_seconds']['max'])
        # 14400 s / 140 lanes = 102.857 s per slot.
        self.assertTrue(102 <= low <= high <= 103.000001, (low, high))
        self.assertIs(preview['reference_only'], True)

    def test_receipt_and_preview_contain_no_uuid_or_slack_id(self):
        code, err = self.run_tool()
        self.assertEqual(code, 0, err)
        for name in (RECEIPT, PREVIEW):
            data = self.read_output(name)
            self.assertIsNone(UUID_RE.search(data), name)
            self.assertIsNone(SLACK_ID_RE.search(data), name)
            for index in (1, COUNT):
                self.assertNotIn(slack_channel(index).encode(), data)

    def test_generated_keys_match_rust_struct_fields(self):
        code, err = self.run_tool()
        self.assertEqual(code, 0, err)
        plan = json.loads(self.read_output(PLAN))
        windows = json.loads(self.read_output(WINDOWS))
        core = RUST_CORE.read_text(encoding='utf-8')
        runtime = RUST_RUNTIME.read_text(encoding='utf-8')
        self.assertEqual(set(plan), rust_fields(core, 'PublicCollectionPlan'))
        # channel_kind is optional and written only for a private target (see PrivateChannelPlanTests).
        self.assertEqual(set(plan['targets'][0]), rust_fields(core, 'PublicTargetBinding') - {'channel_kind'})
        self.assertEqual(set(windows), rust_fields(runtime, 'PublicCollectorWindows'))
        self.assertEqual(set(windows['targets'][0]), rust_fields(runtime, 'PublicTargetWindow'))
        self.assertEqual(set(windows['targets'][0]['backfill'] or {'oldest': 0, 'latest': 0}),
                         rust_fields(runtime, 'PublicBackfillWindow'))
        for source, name in ((core, 'PublicCollectionPlan'), (core, 'PublicTargetBinding'),
                             (runtime, 'PublicCollectorWindows'), (runtime, 'PublicTargetWindow'),
                             (runtime, 'PublicBackfillWindow')):
            self.assertIsNotNone(re.search(
                r'#\[serde\(deny_unknown_fields\)\]\s*pub(?:\(super\))? struct ' + name + r'\b', source), name)

    def test_override_disables_selected_targets_and_supplies_missing_global(self):
        self.overrides_doc = {'targets': {
            slack_channel(1): {'enabled': False},
            slack_channel(2): {'observation_start': None},
        }}
        self.install_inputs()
        code, err = self.run_tool()
        self.assertEqual(code, 0, err)
        windows = json.loads(self.read_output(WINDOWS))
        plan = json.loads(self.read_output(PLAN))
        by_channel = {t['channel_id']: t for t in windows['targets']}
        first = next(t for t in plan['targets'] if t['slack_channel_id'] == slack_channel(1))
        second = next(t for t in plan['targets'] if t['slack_channel_id'] == slack_channel(2))
        self.assertIs(by_channel[first['channel_id']]['enabled'], False)
        self.assertIsNone(by_channel[second['channel_id']]['observation_start'])
        self.assertIsNotNone(by_channel[second['channel_id']]['backfill'])
        receipt = json.loads(self.read_output(RECEIPT))
        self.assertEqual(receipt['counts']['enabled_targets'], COUNT - 1)
        self.assertEqual(receipt['counts']['overridden_targets'], 2)


class InputRejectionTests(GenerationTests):
    def test_scope_sha_mismatch_rejected(self):
        self.scope_sha = sha(b'other')
        self.assertRejected({}, 'input_sha256_mismatch')
        self.assertEqual(self.output_names(), [])

    def test_channel_map_missing_and_extra_entries_rejected(self):
        del self.map_doc[slack_channel(COUNT)]
        self.install_inputs()
        self.assertRejected({}, 'channel_map_missing_channel')
        self.map_doc[slack_channel(COUNT)] = {'channel_id': channel_uuid(COUNT),
                                              'mapping_evidence_hash': evidence(COUNT)}
        self.map_doc['C99999999'] = {'channel_id': channel_uuid(999), 'mapping_evidence_hash': evidence(999)}
        self.install_inputs()
        self.assertRejected({}, 'channel_map_extra_channel')
        self.assertEqual(self.output_names(), [])

    def test_duplicate_json_keys_rejected(self):
        self.raw_map = b'{"C00000001": {"channel_id": "00000000-0000-0000-0000-000000000101", ' \
                       b'"mapping_evidence_hash": "' + evidence(1).encode() + b'"}, ' \
                       b'"C00000001": {"channel_id": "00000000-0000-0000-0000-000000000101", ' \
                       b'"mapping_evidence_hash": "' + evidence(1).encode() + b'"}}'
        self.install_inputs()
        self.assertRejected({}, 'duplicate_json_key')

    def test_duplicate_scope_channel_rejected(self):
        self.scope_doc['slack_channel_ids'].append(slack_channel(1))
        self.install_inputs()
        self.assertRejected({}, 'scope_duplicate_channel')

    def test_invalid_scope_ids_rejected(self):
        for bad in ('G00000001', 'C0001', 'c00000001', 'C0000000000000000000000000000000000'):
            with self.subTest(bad=bad):
                self.scope_doc = {'slack_channel_ids': [bad]}
                self.map_doc = {bad: {'channel_id': channel_uuid(1), 'mapping_evidence_hash': evidence(1)}}
                self.install_inputs()
                self.assertRejected({}, 'scope_channel_id_invalid')

    def test_invalid_mapping_fields_rejected(self):
        cases = {
            'uppercase_hash': ('mapping_evidence_hash', evidence(1).upper(), 'mapping_evidence_hash_invalid'),
            'short_hash': ('mapping_evidence_hash', 'a' * 63, 'mapping_evidence_hash_invalid'),
            'uppercase_uuid': ('channel_id', channel_uuid(1).upper(), 'uuid_invalid'),
            'nil_uuid': ('channel_id', '00000000-0000-0000-0000-000000000000', 'uuid_invalid'),
            'braced_uuid': ('channel_id', '{' + channel_uuid(1) + '}', 'uuid_invalid'),
        }
        for label, (field, value, code_name) in cases.items():
            with self.subTest(label=label):
                self.map_doc[slack_channel(1)][field] = value
                self.install_inputs()
                self.assertRejected({}, code_name)
                self.map_doc[slack_channel(1)] = {'channel_id': channel_uuid(1),
                                                  'mapping_evidence_hash': evidence(1)}

    def test_duplicate_channel_uuid_across_slack_channels_rejected(self):
        self.map_doc[slack_channel(2)]['channel_id'] = channel_uuid(1)
        self.install_inputs()
        self.assertRejected({}, 'channel_map_duplicate_channel_id')

    def test_invalid_team_and_database_identity_rejected_at_argument_parsing(self):
        self.assertArgparseRejected({'--slack-team-id': 'X00000001'})
        self.assertArgparseRejected({'--database-identity': str(uuid.UUID(int=0))})
        self.assertArgparseRejected({'--workspace-id': str(uuid.UUID(int=0xABC)).upper()})
        self.assertEqual(self.output_names(), [])

    def test_overrides_must_not_add_unknown_channels_or_fields(self):
        self.overrides_doc = {'targets': {'C99999999': {'enabled': True}}}
        self.install_inputs()
        self.assertRejected({}, 'overrides_extra_channel')
        self.overrides_doc = {'targets': {slack_channel(1): {'enabled': True, 'channel_id': channel_uuid(1)}}}
        self.install_inputs()
        self.assertRejected({}, 'overrides_entry_fields')

    def test_overrides_without_pin_rejected(self):
        self.overrides_doc = {'targets': {}}
        self.install_inputs()
        code, err = self.run_tool({'--target-overrides-sha256': None})
        self.assertEqual(code, 2, err)
        self.assertIn('rejected: input_sha256_required', err)


class ParameterRejectionTests(GenerationTests):
    def test_unspecified_target_field_is_rejected_not_defaulted(self):
        self.assertRejected({'--enabled': None}, 'target_field_missing')
        self.assertRejected({'--bootstrap-start': None}, 'target_field_missing')
        self.assertRejected({'--observation-start': None}, 'target_field_missing')
        self.assertRejected({'--backfill-latest': None}, 'target_field_missing')
        self.assertEqual(self.output_names(), [])

    def test_partial_backfill_pair_rejected(self):
        self.assertRejected({'--backfill-latest': 'null'}, 'backfill_pair_invalid')

    def test_required_argument_is_never_defaulted(self):
        self.assertArgparseRejected({'--minimum-turn-gap-seconds': None})
        self.assertArgparseRejected({'--schedule-epoch': None})

    def test_turn_gap_bounds(self):
        self.assertRejected({'--minimum-turn-gap-seconds': '103'}, 'windows_turn_gap_exceeds_period')
        self.assertRejected({'--minimum-turn-gap-seconds': '9'}, 'windows_turn_gap_range')
        self.assertRejected({'--minimum-turn-gap-seconds': '3601'}, 'windows_turn_gap_range')
        self.assertRejected({'--continuation-gap-seconds': '59'}, 'windows_continuation_gap_range')
        self.assertRejected({'--continuation-gap-seconds': '3601'}, 'windows_continuation_gap_range')

    def test_numeric_window_ranges(self):
        self.assertRejected({'--overlap-seconds': '0'}, 'windows_overlap_range')
        self.assertRejected({'--overlap-seconds': '3601'}, 'windows_overlap_range')
        self.assertRejected({'--round-interval-seconds': '4'}, 'windows_round_interval_range')
        self.assertRejected({'--round-interval-seconds': '61'}, 'windows_round_interval_range')
        self.assertRejected({'--turn-timeout-seconds': '0'}, 'windows_turn_timeout_range')
        self.assertRejected({'--turn-timeout-seconds': '181'}, 'windows_turn_timeout_range')
        self.assertRejected({'--max-turns-per-round': '2'}, 'windows_max_turns')
        self.assertRejected({'--page-requests-per-turn': '0'}, 'windows_page_requests')
        self.assertRejected({'--page-requests-per-turn': '11'}, 'windows_page_requests')

    def test_epoch_format_rejected(self):
        for bad in ('1700000000', '1700000000.00000', '01700000000.000000', '1700000000.0000000',
                    '1700000000,000000', '-1.000000'):
            with self.subTest(bad=bad):
                self.assertArgparseRejected({'--schedule-epoch': bad})

    def test_method_intervals_must_be_eight_bounded_values(self):
        for bad in ('1,2,3,4,5,6,7', '1,2,3,4,5,6,7,8,9', '0,1,1,1,1,1,1,1',
                    '3600001,1,1,1,1,1,1,1', '1,1,1,1,1,1,1,x'):
            with self.subTest(bad=bad):
                self.assertArgparseRejected({'--method-minimum-intervals-ms': bad})

    def test_time_bounds_and_order_rejected(self):
        self.assertRejected({'--bootstrap-start': '1699500000.000000'}, 'windows_backfill_before_bootstrap')
        self.assertRejected({'--observation-start': '1698000000.000000'}, 'windows_observation_before_bootstrap')
        self.assertRejected({'--backfill-oldest': '1700000000.000000', '--backfill-latest': '1700000000.000000'},
                            'windows_backfill_order')
        self.assertRejected({'--observation-start': '1700000001.000000'}, 'windows_observation_after_backfill')
        future = f'{int(time.time()) + 86400}.000000'
        self.assertRejected({'--backfill-latest': future}, 'windows_time_bound')
        self.assertRejected({'--backfill-oldest': 'null', '--backfill-latest': 'null',
                             '--observation-start': future}, 'windows_time_bound')

    def test_target_without_any_lane_rejected(self):
        self.assertRejected({'--observation-start': 'null', '--backfill-oldest': 'null',
                             '--backfill-latest': 'null'}, 'windows_no_lane')


class OutputRejectionTests(GenerationTests):
    def test_output_inside_repository_rejected_without_touching_filesystem(self):
        inside = str(ROOT / 'synthetic-output-should-not-exist')
        self.assertRejected({'--out-dir': inside}, 'output_inside_repository')
        self.assertFalse(os.path.exists(inside))

    def test_output_directory_must_be_owner_only_and_existing(self):
        os.chmod(self.out, 0o755)
        self.assertRejected({}, 'output_dir_permissions')
        os.chmod(self.out, 0o700)
        self.assertRejected({'--out-dir': str(self.out / 'missing')}, 'output_dir_missing')
        self.assertRejected({'--out-dir': 'relative/dir'}, 'output_dir_invalid')

    def test_symlinked_output_directory_rejected(self):
        link = self.work / 'link'
        os.symlink(self.out, link)
        self.assertRejected({'--out-dir': str(link)}, 'output_dir_symlink_or_noncanonical')
        self.assertEqual(self.output_names(), [])

    def test_existing_output_is_never_overwritten(self):
        target = self.out / PLAN
        target.write_bytes(b'keep me')
        self.assertRejected({}, 'output_exists')
        self.assertEqual(target.read_bytes(), b'keep me')
        self.assertEqual(self.output_names(), [PLAN])

    def test_second_run_refuses_to_overwrite_receipt(self):
        code, err = self.run_tool()
        self.assertEqual(code, 0, err)
        before = {n: self.read_output(n) for n in self.output_names()}
        self.assertRejected({}, 'output_exists')
        self.assertEqual({n: self.read_output(n) for n in self.output_names()}, before)


class ValidatorMirrorTests(GenerationTests):
    """Negative cases applied directly to the documents, mirroring Rust validate rules."""

    def setUp(self):
        super().setUp()
        code, err = self.run_tool()
        self.assertEqual(code, 0, err)
        self.plan = json.loads(self.read_output(PLAN))
        self.windows = json.loads(self.read_output(WINDOWS))
        self.plan_sha = sha(self.read_output(PLAN))
        self.now = time.time_ns() // 1000

    def copy(self, doc):
        return json.loads(json.dumps(doc))

    def test_plan_unknown_and_mismatched_fields_rejected(self):
        doc = self.copy(self.plan)
        doc['allow_all'] = True
        with self.assertRaisesRegex(gen.Rejected, 'plan_fields'):
            gen.validate_plan_document(doc)

        doc = self.copy(self.plan)
        doc['targets'][0]['extra'] = 1
        with self.assertRaisesRegex(gen.Rejected, 'plan_target_fields'):
            gen.validate_plan_document(doc)

        doc = self.copy(self.plan)
        doc['targets'][1]['workspace_id'] = str(uuid.UUID(int=9))
        with self.assertRaisesRegex(gen.Rejected, 'plan_scope_mismatch'):
            gen.validate_plan_document(doc)

        doc = self.copy(self.plan)
        doc['targets'][1]['slack_team_id'] = 'T00000009'
        with self.assertRaisesRegex(gen.Rejected, 'plan_scope_mismatch'):
            gen.validate_plan_document(doc)

        doc = self.copy(self.plan)
        doc['targets'][1]['channel_id'] = doc['targets'][0]['channel_id']
        with self.assertRaisesRegex(gen.Rejected, 'plan_duplicate_target'):
            gen.validate_plan_document(doc)

        doc = self.copy(self.plan)
        doc['targets'][1]['slack_channel_id'] = doc['targets'][0]['slack_channel_id']
        with self.assertRaisesRegex(gen.Rejected, 'plan_duplicate_target'):
            gen.validate_plan_document(doc)

        doc = self.copy(self.plan)
        doc['db_logical_hash'] = 'a' * 64
        with self.assertRaisesRegex(gen.Rejected, 'database_identity_hash_mismatch'):
            gen.validate_plan_document(doc)

        doc = self.copy(self.plan)
        doc['targets'] = []
        with self.assertRaisesRegex(gen.Rejected, 'plan_target_count'):
            gen.validate_plan_document(doc)

        doc = self.copy(self.plan)
        doc['targets'] = [doc['targets'][0]] * (gen.MAX_TARGETS + 1)
        with self.assertRaisesRegex(gen.Rejected, 'plan_target_count'):
            gen.validate_plan_document(doc)

    def validate_windows(self, doc, plan_sha=None):
        return gen.validate_windows_document(doc, self.plan, plan_sha or self.plan_sha, self.now)

    def test_windows_baseline_passes(self):
        self.validate_windows(self.copy(self.windows))

    def test_windows_unknown_fields_and_pin_rejected(self):
        doc = self.copy(self.windows)
        doc['allow_all'] = True
        with self.assertRaisesRegex(gen.Rejected, 'windows_fields'):
            self.validate_windows(doc)
        doc = self.copy(self.windows)
        doc['targets'][0]['extra'] = True
        with self.assertRaisesRegex(gen.Rejected, 'windows_target_fields'):
            self.validate_windows(doc)
        doc = self.copy(self.windows)
        doc['targets'][0]['backfill']['extra'] = 1
        with self.assertRaisesRegex(gen.Rejected, 'windows_backfill_fields'):
            self.validate_windows(doc)
        with self.assertRaisesRegex(gen.Rejected, 'windows_plan_sha_mismatch'):
            self.validate_windows(self.copy(self.windows), plan_sha='b' * 64)

    def test_windows_interval_method_and_coverage_rejected(self):
        doc = self.copy(self.windows)
        doc['interval_seconds'] = 172799
        with self.assertRaisesRegex(gen.Rejected, 'windows_interval'):
            self.validate_windows(doc)
        doc = self.copy(self.windows)
        doc['method_minimum_intervals_ms'] = [1000] * 7
        with self.assertRaisesRegex(gen.Rejected, 'windows_method_count'):
            self.validate_windows(doc)
        doc = self.copy(self.windows)
        doc['method_minimum_intervals_ms'][3] = 3600001
        with self.assertRaisesRegex(gen.Rejected, 'windows_method_interval_range'):
            self.validate_windows(doc)
        doc = self.copy(self.windows)
        doc['targets'] = doc['targets'][:-1]
        with self.assertRaisesRegex(gen.Rejected, 'windows_target_count'):
            self.validate_windows(doc)
        doc = self.copy(self.windows)
        doc['targets'][1]['channel_id'] = doc['targets'][0]['channel_id']
        with self.assertRaisesRegex(gen.Rejected, 'windows_target_binding'):
            self.validate_windows(doc)
        doc = self.copy(self.windows)
        doc['targets'][0]['enabled'] = 'true'
        with self.assertRaisesRegex(gen.Rejected, 'windows_enabled_invalid'):
            self.validate_windows(doc)
        doc = self.copy(self.windows)
        doc['schedule_epoch'] = '1700000000'
        with self.assertRaisesRegex(gen.Rejected, 'slack_ts_invalid'):
            self.validate_windows(doc)
        doc = self.copy(self.windows)
        doc['workspace_slug'] = ' synthetic'
        with self.assertRaisesRegex(gen.Rejected, 'workspace_slug_invalid'):
            self.validate_windows(doc)

    def test_schedule_preview_is_reference_only_collision_free(self):
        epoch = gen.parse_ts('1700000000.000000')
        preview = gen.schedule_preview(epoch, COUNT, 1200)
        # Observation slots are ~103 s apart and backfill sits half a slot (~51 s) between them,
        # so a 1200 s turn gap is reported as closer than the lanes; reported, not rejected.
        self.assertIs(preview['all_lane_gap_below_turn_gap'], True)
        self.assertIs(gen.schedule_preview(epoch, COUNT, 5)['all_lane_gap_below_turn_gap'], False)
        self.assertEqual(preview['slots'][0]['index'], 0)
        self.assertEqual(preview['slots'][0]['observation_first_slot'], '1700000000.000000')


def rust_fields(source, name):
    match = re.search(r'pub(?:\(super\))? struct ' + name + r' \{(.*?)\n\}', source, re.S)
    if match is None:
        raise AssertionError(f'Rust struct not found: {name}')
    return set(re.findall(r'^\s*pub (\w+):', match.group(1), re.M))


# Plan bytes of the synthetic public-only inputs produced by the generator before the
# optional channel_kind field existed (HEAD). A change here means the frozen public plan
# of production would change, so the pinned admissions would no longer match.
PUBLIC_ONLY_PLAN_SHA256_BEFORE_CHANNEL_KIND = '7bd625f4da0fc2bd9e0d789a19ad96dde4e39b728a8f7345b2793b2037b52120'


class PrivateChannelPlanTests(GenerationTests):
    def private_map(self, private_indexes):
        for index in private_indexes:
            self.map_doc[slack_channel(index)]['channel_kind'] = 'private'
        self.install_inputs()

    def test_public_only_plan_bytes_are_unchanged_from_before_channel_kind(self):
        code, err = self.run_tool()
        self.assertEqual(code, 0, err)
        plan_bytes = self.read_output(PLAN)
        self.assertEqual(sha(plan_bytes), PUBLIC_ONLY_PLAN_SHA256_BEFORE_CHANNEL_KIND)
        self.assertNotIn(b'channel_kind', plan_bytes)

    def test_private_entries_write_channel_kind_only_on_those_targets(self):
        self.private_map([3, 7])
        code, err = self.run_tool()
        self.assertEqual(code, 0, err)
        plan = json.loads(self.read_output(PLAN))
        kinds = {t['slack_channel_id']: t.get('channel_kind') for t in plan['targets']}
        self.assertEqual(sorted(k for k, v in kinds.items() if v == 'private'),
                         sorted([slack_channel(3), slack_channel(7)]))
        self.assertEqual(sum(1 for v in kinds.values() if v is None), COUNT - 2)
        receipt = json.loads(self.read_output(RECEIPT))
        self.assertEqual(receipt['counts']['scope_channels'], COUNT)
        # The window document is still bound to the private-including plan bytes.
        self.assertEqual(receipt['plan_sha256'], sha(self.read_output(PLAN)))

    def test_private_channel_map_rejects_unknown_kind_and_extra_keys(self):
        self.map_doc[slack_channel(2)]['channel_kind'] = 'shared'
        self.install_inputs()
        self.assertRejected({}, 'channel_map_kind_invalid')
        self.map_doc[slack_channel(2)] = {
            'channel_id': channel_uuid(2), 'mapping_evidence_hash': evidence(2), 'is_member': True}
        self.install_inputs()
        self.assertRejected({}, 'channel_map_entry_fields')

    def test_explicit_public_kind_is_not_canonical_in_a_plan(self):
        code, err = self.run_tool()
        self.assertEqual(code, 0, err)
        plan = json.loads(self.read_output(PLAN))
        plan['targets'][0]['channel_kind'] = 'public'
        with self.assertRaisesRegex(gen.Rejected, 'plan_target_kind_invalid'):
            gen.validate_plan_document(plan)
        plan['targets'][0]['channel_kind'] = 'private'
        self.assertIs(gen.validate_plan_document(plan) is not None, True)
        plan['targets'][0]['channel_kind'] = 'unknown'
        with self.assertRaisesRegex(gen.Rejected, 'plan_target_kind_invalid'):
            gen.validate_plan_document(plan)

    def test_rust_binding_declares_the_optional_channel_kind(self):
        core = RUST_CORE.read_text(encoding='utf-8')
        self.assertIn('channel_kind', rust_fields(core, 'PublicTargetBinding'))


if __name__ == '__main__':
    unittest.main()
