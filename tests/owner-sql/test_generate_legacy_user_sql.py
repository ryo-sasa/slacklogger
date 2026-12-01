"""Synthetic-only tests for scripts/generate_legacy_user_sql.py and migration 0021.

No real Slack export, user, name, ID, URL or e-mail value is used: every value below is synthetic.
No psql or database is started and no generated SQL is executed (the generated SQL was exercised
separately on a disposable PostgreSQL 17; see docs/user-resolution.md). Fixture directories live
under SLACKLOGGER_OWNER_SQL_TEST_ROOT (or the system temp directory) and are removed afterwards.
Run: python3 -B -m unittest discover -s tests/owner-sql -v
"""
import base64
import contextlib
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

ROOT = Path(__file__).resolve().parents[2]
TOOL = ROOT / 'scripts' / 'generate_legacy_user_sql.py'
MIGRATION = ROOT / 'migrations' / '0021_user_resolution.sql'

WORKSPACE = '3f5c2a1e-8b7d-4c9a-9e2f-1a2b3c4d5e6f'
TEAM = 'T0SYNTHTEAM1'
NAME_A = 'テスト太郎'
NAME_B = 'Synth Bot'
NAME_C = "O'Brien \\ x"
SYNTH_URL = 'https://files.example.invalid/synthetic-image.png'
SYNTH_HANDLE = 'synth.handle1'
SYNTH_MAIL = 'synthetic1@example.invalid'
ID_A = 'U0SYNTH0001'
ID_B = 'W0SYNTH0002'
ID_C = 'U0SYNTH0003'
FILES = {
    'legacy-user-body.sql', 'legacy-user-verify.sql', 'legacy-user-dry.sql',
    'legacy-user-apply.sql', 'legacy-user-receipt.safe.json',
}
SQL_FILES = ('legacy-user-body.sql', 'legacy-user-verify.sql', 'legacy-user-dry.sql',
             'legacy-user-apply.sql')
UUID_TOKEN = re.compile(r'[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}')
SLACK_TOKEN = re.compile(r'\b[CTUW](?=[A-Z0-9]*[0-9])[A-Z0-9]{8,31}\b')


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


tool = load('generate_legacy_user_sql', TOOL)
gen = tool.gen


def b64(text):
    return base64.b64encode(text.encode('utf-8')).decode('ascii')


def synthetic_user(user_id, **overrides):
    user = {
        'id': user_id,
        'team_id': TEAM,
        'name': SYNTH_HANDLE,
        'deleted': False,
        'is_bot': False,
        'is_app_user': False,
        'real_name': '',
        'profile': {'display_name': '', 'real_name': '', 'image_72': SYNTH_URL, 'email': SYNTH_MAIL},
    }
    user.update(overrides)
    return user


def synthetic_users():
    return [
        synthetic_user(ID_A, real_name=NAME_A,
                       profile={'display_name': NAME_A, 'real_name': NAME_A,
                                'image_72': SYNTH_URL, 'email': SYNTH_MAIL}),
        synthetic_user(ID_B, deleted=True, is_bot=True, is_app_user=True, real_name=NAME_B,
                       profile={'display_name': '  ', 'real_name': NAME_B}),
        synthetic_user(ID_C, real_name='', profile={'display_name': '', 'real_name': NAME_C}),
        synthetic_user('U0SYNTH0004', profile={}),
    ]


class FixtureTestCase(unittest.TestCase):
    def setUp(self):
        base = os.environ.get('SLACKLOGGER_OWNER_SQL_TEST_ROOT') or tempfile.gettempdir()
        self.root = tempfile.mkdtemp(prefix='lu-test-', dir=os.path.realpath(base))
        os.chmod(self.root, 0o700)
        self.addCleanup(shutil.rmtree, self.root, ignore_errors=True)
        self.inputs = os.path.join(os.path.realpath(self.root), 'in')
        os.mkdir(self.inputs, 0o700)
        self.out = os.path.join(os.path.realpath(self.root), 'out')
        os.mkdir(self.out, 0o700)

    def sha_of(self, path):
        with open(path, 'rb') as handle:
            return gen.sha256_hex(handle.read())

    def write_raw(self, data, name='users.json'):
        path = os.path.join(self.inputs, name)
        with open(path, 'wb') as handle:
            handle.write(data)
        os.chmod(path, 0o600)
        return path, gen.sha256_hex(data)

    def write_users(self, users, name='users.json'):
        return self.write_raw(json.dumps(users, ensure_ascii=False).encode('utf-8'), name)

    def run_tool(self, users_path, sha, out=None, workspace=WORKSPACE):
        argv = ['--workspace-id', workspace, '--users-json', users_path,
                '--users-sha256', sha, '--out-dir', out or self.out]
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            code = tool.main(argv)
        return code, stdout.getvalue(), stderr.getvalue()

    def read(self, name, directory=None):
        return Path(directory or self.out, name).read_text(encoding='utf-8')

    def expect_rejected(self, data, code):
        path, sha = self.write_raw(data)
        status, _, stderr = self.run_tool(path, sha)
        self.assertEqual(status, 2)
        self.assertIn('rejected: ' + code, stderr)
        return stderr


class NameSelectionTests(unittest.TestCase):
    def name(self, **fields):
        return tool.display_name_for(synthetic_user(ID_A, **fields))

    def test_profile_display_name_wins_when_present(self):
        self.assertEqual(self.name(profile={'display_name': '  ' + NAME_A + ' ', 'real_name': NAME_C},
                                   real_name=NAME_B), NAME_A)

    def test_top_level_real_name_is_second(self):
        self.assertEqual(self.name(profile={'display_name': ' ', 'real_name': NAME_C}, real_name=NAME_B),
                         NAME_B)

    def test_profile_real_name_is_third(self):
        self.assertEqual(self.name(profile={'display_name': '', 'real_name': NAME_C}, real_name=None),
                         NAME_C)

    def test_all_empty_gives_none(self):
        self.assertIsNone(self.name(profile={'display_name': '  ', 'real_name': ''}, real_name=' '))
        self.assertIsNone(self.name(profile={}))
        self.assertIsNone(self.name(profile=None))

    def test_non_string_name_rejected(self):
        with self.assertRaises(gen.Rejected) as caught:
            self.name(profile={'display_name': 7})
        self.assertEqual(caught.exception.args[0], 'name_type_invalid')

    def test_length_limit_is_256_characters(self):
        self.assertEqual(len(self.name(profile={'display_name': 'a' * 256})), 256)
        with self.assertRaises(gen.Rejected) as caught:
            self.name(profile={'display_name': 'a' * 257})
        self.assertEqual(caught.exception.args[0], 'name_too_long')

    def test_control_characters_rejected(self):
        with self.assertRaises(gen.Rejected) as caught:
            self.name(profile={'display_name': 'line\nbreak'})
        self.assertEqual(caught.exception.args[0], 'name_invalid')


class GenerationTests(FixtureTestCase):
    def generate_default(self):
        path, sha = self.write_users(synthetic_users())
        code, stdout, stderr = self.run_tool(path, sha)
        self.assertEqual(code, 0, stderr)
        return stdout

    def test_outputs_exist_with_mode_0600_and_expected_counts(self):
        stdout = self.generate_default()
        self.assertEqual(set(os.listdir(self.out)), FILES)
        for name in FILES:
            mode = stat.S_IMODE(os.stat(os.path.join(self.out, name)).st_mode)
            self.assertEqual(mode, 0o600, name)
        receipt = json.loads(self.read('legacy-user-receipt.safe.json'))
        self.assertEqual(receipt['input'], {
            'users': 4, 'bots': 1, 'deleted': 1, 'app_users': 1,
            'names_present': 3, 'names_absent': 1,
            'source_sha256': receipt['input']['source_sha256'],
        })
        self.assertEqual(receipt['execution']['sql_executed_by_tool'], False)
        self.assertEqual(receipt['validation']['sql_execution'], 'not_run')
        self.assertEqual(json.loads(stdout)['input']['users'], 4)

    def test_dry_run_rolls_back_and_apply_commits(self):
        self.generate_default()
        dry = [line for line in self.read('legacy-user-dry.sql').splitlines()
               if line and not line.startswith('--')]
        apply_ = [line for line in self.read('legacy-user-apply.sql').splitlines()
                  if line and not line.startswith('--')]
        self.assertEqual(dry[-1], 'ROLLBACK;')
        self.assertEqual(apply_[-1], 'COMMIT;')
        self.assertNotIn('COMMIT;', dry)
        self.assertNotIn('ROLLBACK;', apply_)
        self.assertIn('\\i legacy-user-body.sql', dry)
        self.assertIn('\\i legacy-user-verify.sql', apply_)

    def test_sql_files_contain_no_values_except_set_lines(self):
        self.generate_default()
        for name in ('legacy-user-body.sql', 'legacy-user-verify.sql'):
            text = self.read(name)
            self.assertNotIn(ID_A, text)
            self.assertNotIn(TEAM, text)
            self.assertNotIn(WORKSPACE, text)
            self.assertNotIn(NAME_A, text)
            self.assertNotIn(b64(NAME_A), text)
            self.assertNotIn(SYNTH_URL, text)
            self.assertNotIn(SYNTH_HANDLE, text)
            self.assertNotIn(SYNTH_MAIL, text)
            self.assertIsNone(UUID_TOKEN.search(text), name)
            self.assertIsNone(SLACK_TOKEN.search(text), name)
            self.assertNotIn('\\copy', text)
            self.assertFalse(any(line.startswith('\\set') for line in text.splitlines()), name)
        body = self.read('legacy-user-body.sql')
        self.assertIn(":'lu_r0000_id'", body)
        self.assertIn(":'lu_r0000_name'", body)
        self.assertIn(":'lu_workspace'", body)

    def test_values_are_bound_only_in_set_lines(self):
        self.generate_default()
        for name in ('legacy-user-dry.sql', 'legacy-user-apply.sql'):
            text = self.read(name)
            set_lines = [line for line in text.splitlines() if line.startswith('\\set ')]
            self.assertTrue(set_lines)
            joined = '\n'.join(set_lines)
            self.assertIn('\\set lu_r0000_id ' + ID_A, joined)
            self.assertIn('\\set lu_r0000_name ' + b64(NAME_A), joined)
            self.assertIn('\\set lu_r0001_name ' + b64(NAME_C), joined)
            self.assertIn('\\set lu_workspace ' + WORKSPACE, joined)
            self.assertIn('\\set lu_team ' + TEAM, joined)
            non_set = '\n'.join(line for line in text.splitlines() if not line.startswith('\\set '))
            self.assertNotIn(ID_A, non_set)
            self.assertNotIn(NAME_A, text)
            self.assertNotIn(b64(NAME_A), non_set)

    def test_insert_never_overwrites_and_skips_current_users(self):
        self.generate_default()
        body = self.read('legacy-user-body.sql')
        self.assertIn('ON CONFLICT (workspace_id, slack_user_id) DO NOTHING', body)
        self.assertEqual(len(re.findall(r'\bINSERT INTO legacy_user_profiles\b', body)), 1)
        self.assertIsNone(re.search(r'DO\s+UPDATE|\bUPDATE\b|\bDELETE\b|\bTRUNCATE\b', body))
        self.assertIn('FROM slack_users AS u', body)
        self.assertIn('WHERE NOT EXISTS (', body)

    def test_stored_fields_exclude_handle_image_and_mail(self):
        self.generate_default()
        decoded = set()
        for name in ('legacy-user-dry.sql', 'legacy-user-apply.sql'):
            for line in self.read(name).splitlines():
                match = re.match(r'\\set lu_r[0-9]{4}_name(?: (\S+))?$', line)
                if match and match.group(1):
                    decoded.add(base64.b64decode(match.group(1)).decode('utf-8'))
        self.assertEqual(decoded, {NAME_A, NAME_B, NAME_C})
        for name in SQL_FILES:
            text = self.read(name)
            for forbidden in (SYNTH_HANDLE, SYNTH_URL, SYNTH_MAIL, 'image_72', 'real_name'):
                self.assertNotIn(forbidden, text, name)

    def test_empty_name_emits_bare_set_line(self):
        self.generate_default()
        apply_ = self.read('legacy-user-apply.sql')
        self.assertIn('\n\\set lu_r0002_name\n', apply_)

    def test_stdout_and_receipt_contain_no_names_ids_or_contacts(self):
        stdout = self.generate_default()
        receipt = self.read('legacy-user-receipt.safe.json')
        for text in (stdout, receipt):
            for forbidden in (NAME_A, NAME_B, NAME_C, b64(NAME_A), ID_A, ID_B, ID_C, TEAM, WORKSPACE,
                              SYNTH_HANDLE, SYNTH_URL, SYNTH_MAIL, 'synth'):
                self.assertNotIn(forbidden, text)

    def test_rejection_message_contains_no_identifier(self):
        bad = synthetic_users()
        bad[0]['id'] = 'X0SYNTH0001'
        path, sha = self.write_users(bad)
        code, stdout, stderr = self.run_tool(path, sha)
        self.assertEqual(code, 2)
        self.assertIn('user_id_invalid', stderr)
        self.assertNotIn('X0SYNTH0001', stderr)
        self.assertEqual(stdout, '')

    def test_generation_is_deterministic_and_sorted(self):
        self.generate_default()
        first = {name: self.read(name) for name in SQL_FILES}
        other = os.path.join(os.path.realpath(self.root), 'out2')
        os.mkdir(other, 0o700)
        path = os.path.join(self.inputs, 'users.json')
        status, _, stderr = self.run_tool(path, self.sha_of(path), out=other)
        self.assertEqual(status, 0, stderr)
        for name in SQL_FILES:
            self.assertEqual(first[name], self.read(name, other), name)
        set_order = re.findall(r'\\set lu_r[0-9]{4}_id (\S+)', self.read('legacy-user-apply.sql'))
        self.assertEqual(set_order, sorted(set_order))

    def test_existing_output_is_never_overwritten(self):
        self.generate_default()
        path = os.path.join(self.inputs, 'users.json')
        status, _, stderr = self.run_tool(path, self.sha_of(path))
        self.assertEqual(status, 2)
        self.assertIn('output_exists', stderr)


class LimitAndRejectionTests(FixtureTestCase):
    def test_1000_users_accepted_and_1001_rejected(self):
        users = [synthetic_user('U%08d' % (index + 1)) for index in range(1000)]
        for user in users:
            user['name'] = 'h'
        path, sha = self.write_users(users)
        code, _, stderr = self.run_tool(path, sha)
        self.assertEqual(code, 0, stderr)
        more = users + [synthetic_user('U%08dA' % 9999)]
        path, sha = self.write_users(more, name='more.json')
        code, _, stderr = self.run_tool(path, sha)
        self.assertEqual(code, 2)
        self.assertIn('user_count_out_of_range', stderr)

    def test_empty_array_rejected(self):
        self.expect_rejected(b'[]', 'user_count_out_of_range')

    def test_top_level_must_be_array(self):
        self.expect_rejected(b'{"id": "U0SYNTH0001"}', 'users_not_list')

    def test_invalid_user_ids_rejected(self):
        for bad in ('U1', 'u0SYNTH0001', 'C0SYNTH0001', 'U0SYNTH0001 ', 'U0SYNTH0001;', 'U0SYN-TH'):
            with self.subTest(bad=bad):
                users = [synthetic_user(bad)]
                path, sha = self.write_users(users)
                code, _, stderr = self.run_tool(path, sha)
                self.assertEqual(code, 2)
                self.assertIn('user_id_invalid', stderr)
                self.assertNotIn(bad, stderr)

    def test_duplicate_ids_rejected(self):
        users = [synthetic_user(ID_A), synthetic_user(ID_A)]
        path, sha = self.write_users(users)
        code, _, stderr = self.run_tool(path, sha)
        self.assertEqual(code, 2)
        self.assertIn('duplicate_user_id', stderr)

    def test_mixed_team_ids_rejected(self):
        users = [synthetic_user(ID_A), synthetic_user(ID_B, team_id='T0OTHERTEAM1')]
        path, sha = self.write_users(users)
        code, _, stderr = self.run_tool(path, sha)
        self.assertEqual(code, 2)
        self.assertIn('team_id_mixed', stderr)

    def test_missing_required_key_rejected(self):
        user = synthetic_user(ID_A)
        del user['is_bot']
        path, sha = self.write_users([user])
        code, _, stderr = self.run_tool(path, sha)
        self.assertEqual(code, 2)
        self.assertIn('required_key_missing', stderr)

    def test_flag_type_must_be_boolean(self):
        path, sha = self.write_users([synthetic_user(ID_A, deleted='false')])
        code, _, stderr = self.run_tool(path, sha)
        self.assertEqual(code, 2)
        self.assertIn('flag_type_invalid', stderr)

    def test_duplicate_json_key_rejected(self):
        raw = ('[{"id": "U0SYNTH0001", "id": "U0SYNTH0002", "team_id": "%s", "deleted": false,'
               ' "is_bot": false, "is_app_user": false}]' % TEAM).encode('utf-8')
        self.expect_rejected(raw, 'duplicate_json_key')

    def test_input_sha_mismatch_rejected(self):
        path, _ = self.write_users(synthetic_users())
        code, _, stderr = self.run_tool(path, '0' * 64)
        self.assertEqual(code, 2)
        self.assertIn('input_sha256_mismatch', stderr)

    def test_workspace_uuid_must_be_canonical(self):
        path, sha = self.write_users(synthetic_users())
        code, _, stderr = self.run_tool(path, sha, workspace=WORKSPACE.upper())
        self.assertEqual(code, 2)
        self.assertIn('uuid_invalid', stderr)

    def test_output_inside_repository_rejected(self):
        with self.assertRaises(gen.Rejected) as caught:
            tool.gen.check_output_directory(str(ROOT / 'scripts'))
        self.assertEqual(caught.exception.args[0], 'output_inside_repository')

    def test_output_directory_must_be_owner_0700(self):
        loose = os.path.join(os.path.realpath(self.root), 'loose')
        os.mkdir(loose, 0o755)
        os.chmod(loose, 0o755)
        path, sha = self.write_users(synthetic_users())
        code, _, stderr = self.run_tool(path, sha, out=loose)
        self.assertEqual(code, 2)
        self.assertIn('output_dir_permissions', stderr)


class StaticCheckTests(unittest.TestCase):
    def test_static_check_accepts_generated_shapes(self):
        body = tool.BODY_SQL.replace('VALUES_PLACEHOLDER', tool.values_sql(
            [{'id': ID_A, 'name': NAME_A, 'deleted': False, 'is_bot': False, 'is_app_user': False}]))
        self.assertEqual(tool.static_violations('legacy-user-body.sql', body), [])
        self.assertEqual(tool.static_violations('legacy-user-verify.sql', tool.VERIFY_SQL), [])

    def test_static_check_rejects_copy_values_and_forbidden_statements(self):
        body = tool.BODY_SQL.replace('VALUES_PLACEHOLDER', '')
        self.assertIn('forbidden_statement', tool.static_violations('legacy-user-body.sql', body + '\n\\copy x FROM y'))
        self.assertIn('literal_identifier', tool.static_violations('legacy-user-body.sql', body + '\n-- ' + ID_A))
        self.assertIn('forbidden_statement', tool.static_violations('legacy-user-body.sql', body + '\nDELETE FROM x;'))
        self.assertIn('unknown_psql_variable', tool.static_violations('legacy-user-body.sql', body + "\nSELECT :'password';"))

    def test_static_check_rejects_unexpected_set_lines_in_entry_files(self):
        entry = ('\\set ON_ERROR_STOP on\n\\set lu_count 1\n\\set other_value 1\nBEGIN;\n'
                 '\\i legacy-user-body.sql\n\\i legacy-user-verify.sql\nROLLBACK;\n')
        self.assertIn('unexpected_set_line', tool.static_violations('legacy-user-dry.sql', entry))

    def test_entry_files_must_end_with_the_right_terminal(self):
        dry = tool.entry_sql(WORKSPACE, TEAM, '0' * 64, [], 'COMMIT')
        self.assertIn('transaction_shape', tool.static_violations('legacy-user-dry.sql', dry))


class MigrationTests(unittest.TestCase):
    def setUp(self):
        self.sql = MIGRATION.read_text(encoding='utf-8')
        self.code = '\n'.join(line for line in self.sql.splitlines() if not line.strip().startswith('--'))

    def test_creates_legacy_table_with_only_allowed_columns(self):
        match = re.search(r'CREATE TABLE legacy_user_profiles \((.*?)\n\);', self.code, re.DOTALL)
        self.assertIsNotNone(match)
        columns = [c for c in re.findall(r'^\s+(\w+)\s', match.group(1), re.MULTILINE) if c != 'PRIMARY']
        self.assertEqual(columns, ['workspace_id', 'slack_user_id', 'display_name', 'deleted', 'is_bot',
                                   'is_app_user', 'source_sha256', 'imported_at'])
        for forbidden in ('handle', 'name_handle', 'image', 'avatar', 'email', 'phone', 'timezone'):
            self.assertNotIn(forbidden, match.group(1).lower())

    # 0001 の既定の権限で slacklogger_app にも SELECT・INSERT・UPDATE・DELETE が付くので、両方から取り消す。
    REVOKE = 'REVOKE ALL ON legacy_user_profiles FROM PUBLIC, slacklogger_app;'

    def test_primary_key_and_revoke_from_public_and_app_role(self):
        self.assertIn('PRIMARY KEY (workspace_id, slack_user_id)', self.code)
        self.assertIn(self.REVOKE, self.code)

    def test_avatar_retry_after_is_nullable_without_default(self):
        self.assertIn('ALTER TABLE slack_users ADD COLUMN avatar_retry_after timestamptz;', self.code)

    def test_no_role_names_or_grants_in_executable_sql(self):
        self.assertNotIn('slacklogger_', self.code.replace(self.REVOKE, '', 1))
        self.assertIsNone(re.search(r'^\s*GRANT\b', self.code, re.MULTILINE))
        self.assertIn('GRANT SELECT (workspace_id, slack_user_id, display_name, deleted, is_bot)', self.sql)


if __name__ == '__main__':
    unittest.main()
