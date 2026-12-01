"""Unit tests for scripts/detect_new_channels.py (synthetic rows, no Slack, no database).

Run: python3 -B -m unittest discover -s tests/plan-migration -v
"""
import importlib.util
from pathlib import Path
import unittest

ROOT = Path(__file__).resolve().parents[2]
_spec = importlib.util.spec_from_file_location('detect_new_channels', ROOT / 'scripts' / 'detect_new_channels.py')
DET = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(DET)


def public(slack_id, **flags):
    row = {'id': slack_id, 'is_channel': True, 'is_group': False, 'is_private': False, 'is_member': True,
           'is_archived': False, 'is_shared': False, 'is_ext_shared': False, 'is_org_shared': False,
           'is_general': False}
    row.update(flags)
    return row


def private(slack_id, **flags):
    row = public(slack_id, is_private=True)
    row.update(flags)
    return row


class DetectionTests(unittest.TestCase):
    def test_unregistered_member_channels_are_candidates(self):
        rows = [public('C1'), public('C2'), private('C3')]
        counts, candidates = DET.classify(rows, {'public': ['C1'], 'private': []})
        self.assertEqual(candidates, [('C2', 'public'), ('C3', 'private')])
        self.assertEqual((counts['public_candidates'], counts['private_candidates']), (1, 1))

    def test_registered_channels_are_not_reported(self):
        rows = [public('C1'), private('C3')]
        counts, candidates = DET.classify(rows, {'public': ['C1'], 'private': ['C3']})
        self.assertEqual(candidates, [])

    def test_exclusions_are_counted_by_reason(self):
        rows = [
            public('C10', is_member=False),
            public('C11', is_archived=True),
            public('C12', is_shared=True),
            private('C13', is_ext_shared=True),
            public('C14', is_general=True),
        ]
        counts, candidates = DET.classify(rows, {'public': [], 'private': []})
        self.assertEqual(candidates, [])
        self.assertEqual((counts['not_member'], counts['excluded_archived'], counts['excluded_shared'],
                          counts['excluded_general']), (1, 1, 2, 1))

    def test_unknown_shapes_are_not_candidates(self):
        rows = [public('C20', is_group=True), public('C21', is_im=True), {'id': 'C22', 'is_member': True,
                                                                           'is_channel': True}]
        counts, candidates = DET.classify(rows, {'public': [], 'private': []})
        self.assertEqual(candidates, [])
        self.assertEqual(counts['unknown_shape'], 3)

    def test_kind_mismatch_with_registration_is_reported_not_added(self):
        rows = [private('C30')]
        counts, candidates = DET.classify(rows, {'public': ['C30'], 'private': []})
        self.assertEqual(candidates, [])
        self.assertEqual(counts['registered_other_kind'], 1)

    def test_counts_contain_no_identifiers(self):
        rows = [public('C40'), private('C41')]
        counts, _ = DET.classify(rows, {'public': [], 'private': []})
        self.assertTrue(all(isinstance(v, int) for v in counts.values()))
        self.assertFalse(any('C4' in str(v) for v in counts.values()))


if __name__ == '__main__':
    unittest.main()
