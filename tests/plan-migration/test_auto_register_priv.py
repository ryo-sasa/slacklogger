"""Unit tests for deploy/linux/auto-register/auto-register-priv.py (no root, no systemd, synthetic data).

The helper's checks run on synthetic bytes. Placement runs in a temporary directory with an injected owner uid
and reload function, so the real /etc and /home/slackdev paths are never written. main() is never run as root
here: its root check is exercised as a non-root refusal only.

Run: python3 -B -m unittest discover -s tests/plan-migration -p 'test_auto_register_priv*.py' -v
"""
import hashlib
import importlib.util
import os
from pathlib import Path
import shutil
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


P = _load('auto_register_priv', ROOT / 'deploy' / 'linux' / 'auto-register' / 'auto-register-priv.py')
AR = _load('auto_register_new_channels', ROOT / 'scripts' / 'auto_register_new_channels.py')
TEMPLATE = ROOT / 'deploy' / 'linux' / 'auto-register' / 'collector-dropin.conf.tmpl'

GEN = '0007'
LABEL = 'ag0007-ab12'
PLAN_SHA = 'a' * 64
WIN_SHA = 'b' * 64
PUBLIC = '/home/slackdev/.config/slacklogger/public'
BUNDLE = '/home/slackdev/slacklogger-collector-runtime-a0774f0f77bb/bin/slacklogger'
EXEC = ('ExecStart=' + BUNDLE + ' slack-collect-public --plan ' + PUBLIC + '/public-collection-plan-'
        + LABEL + '.json --plan-sha256 ' + PLAN_SHA + ' --windows ' + PUBLIC
        + '/public-collector-windows-' + LABEL + '.json --windows-sha256 ' + WIN_SHA)
GOOD_TEXT = '# テスト用の drop-in\n[Service]\nExecStart=\n' + EXEC + '\n'
GOOD = GOOD_TEXT.encode('utf-8')


def enc(text):
    return text.encode('utf-8')


class CheckDropinTests(unittest.TestCase):
    def test_accepts_the_exact_shape_and_returns_the_digest(self):
        self.assertEqual(P.check_dropin(GOOD, GEN), hashlib.sha256(GOOD).hexdigest())

    def test_accepts_the_repo_template_rendered_with_the_generation_labels(self):
        text = TEMPLATE.read_text(encoding='utf-8').replace('<HOME>', '/home/slackdev')
        rendered = AR.render(text, {'PLAN_PATH': PUBLIC + '/public-collection-plan-' + LABEL + '.json',
                                    'PLAN_SHA256': PLAN_SHA,
                                    'WINDOWS_PATH': PUBLIC + '/public-collector-windows-' + LABEL + '.json',
                                    'WINDOWS_SHA256': WIN_SHA})
        P.check_dropin(enc(rendered), GEN)

    def test_refuses_each_deviation_with_its_reason(self):
        cases = [
            ('empty', b'', 'size'),
            ('no_final_newline', GOOD.rstrip(b'\n'), 'no_final_newline'),
            ('crlf', GOOD.replace(b'\n', b'\r\n'), 'forbidden_byte'),
            ('tab', enc(GOOD_TEXT.replace('ExecStart=\n', 'ExecStart=\t\n')), 'forbidden_byte'),
            ('nul', enc(GOOD_TEXT.replace('# テスト', '#\x00 テスト')), 'forbidden_byte'),
            ('control_char', enc(GOOD_TEXT.replace('[Service]', '[Service]\x01')), 'forbidden_char'),
            ('backslash_in_comment', enc(GOOD_TEXT.replace('# テスト', '# \\ テスト')), 'forbidden_byte'),
            ('backslash_continuation', enc(GOOD_TEXT.replace(EXEC + '\n', EXEC + ' \\\n--retry-blocked\n')),
             'forbidden_byte'),
            ('bad_utf8_comment', b'# \xff\n[Service]\nExecStart=\n' + enc(EXEC + '\n'), 'encoding'),
            ('no_service_section', enc('[Unit]\nDescription=x\n'), 'no_service_section'),
            ('blank_line_before_service', enc('\n' + GOOD_TEXT), 'unexpected_line'),
            ('directive_before_service', enc('User=root\n' + GOOD_TEXT), 'unexpected_line'),
            ('user_root_in_service', enc(GOOD_TEXT.replace('[Service]\n', '[Service]\nUser=root\n')),
             'unexpected_directive'),
            ('execstartpre', enc(GOOD_TEXT.replace('[Service]\n', '[Service]\nExecStartPre=/bin/sh -c id\n')),
             'unexpected_directive'),
            ('environment_after_exec', enc(GOOD_TEXT + 'Environment=X=1\n'), 'unexpected_directive'),
            ('install_section', enc(GOOD_TEXT + '[Install]\nWantedBy=multi-user.target\n'),
             'unexpected_directive'),
            ('comment_after_exec', enc(GOOD_TEXT + '# 後ろの行\n'), 'unexpected_directive'),
            ('no_reset_line', enc('[Service]\n' + EXEC + '\n'), 'unexpected_directive'),
            ('two_reset_lines', enc('[Service]\nExecStart=\nExecStart=\n' + EXEC + '\n'), 'unexpected_directive'),
            ('exec_root_prefix', enc(GOOD_TEXT.replace('ExecStart=/home', 'ExecStart=+/home')), 'exec_mismatch'),
            ('multi_runtime_bundle', enc(GOOD_TEXT.replace(
                'slacklogger-collector-runtime-a0774f0f77bb', 'slacklogger-multi-runtime-237a824237f7')),
             'exec_mismatch'),
            ('other_bundle', enc(GOOD_TEXT.replace('a0774f0f77bb', '237a824237f7')), 'exec_mismatch'),
            ('previous_collector_bundle', enc(GOOD_TEXT.replace('a0774f0f77bb', '96af72db4df7')),
             'exec_mismatch'),
            ('retired_multi_runtime_bundle', enc(GOOD_TEXT.replace(
                'slacklogger-collector-runtime-a0774f0f77bb', 'slacklogger-multi-runtime-77982a9dc0e4')),
             'exec_mismatch'),
            ('other_binary', enc(GOOD_TEXT.replace('/bin/slacklogger ', '/bin/sh ')), 'exec_mismatch'),
            ('extra_argument', enc(GOOD_TEXT.replace(EXEC + '\n', EXEC + ' --retry-blocked\n')), 'exec_mismatch'),
            ('plan_outside_dir', enc(GOOD_TEXT.replace(PUBLIC + '/public-collection-plan-',
                                                       '/tmp/public-collection-plan-')), 'exec_mismatch'),
            ('plan_traversal', enc(GOOD_TEXT.replace(PUBLIC + '/public-collection-plan-',
                                                     PUBLIC + '/../public/public-collection-plan-')),
             'exec_mismatch'),
            ('plan_without_label', enc(GOOD_TEXT.replace('public-collection-plan-' + LABEL,
                                                         'public-collection-plan-v4')), 'exec_mismatch'),
            ('short_sha', enc(GOOD_TEXT.replace('--plan-sha256 ' + PLAN_SHA, '--plan-sha256 ' + 'a' * 63)),
             'exec_mismatch'),
            ('upper_sha', enc(GOOD_TEXT.replace(WIN_SHA, WIN_SHA.upper())), 'exec_mismatch'),
            ('dollar_expansion', enc(GOOD_TEXT.replace('--plan ' + PUBLIC, '--plan $HOME' + PUBLIC[len('/home/slackdev'):])),
             'exec_mismatch'),
            ('percent_specifier', enc(GOOD_TEXT.replace(WIN_SHA, WIN_SHA + ' %n')), 'exec_mismatch'),
        ]
        for name, data, code in cases:
            with self.subTest(name):
                with self.assertRaises(P.Refuse) as caught:
                    P.check_dropin(data, GEN)
                self.assertEqual(caught.exception.code, code)

    def test_refuses_a_label_of_another_generation(self):
        with self.assertRaises(P.Refuse) as caught:
            P.check_dropin(GOOD, '0008')
        self.assertEqual(caught.exception.code, 'exec_mismatch')

    def test_refuses_an_oversized_drop_in(self):
        big = enc('#' + 'x' * (P.MAX_BYTES + 10) + '\n')
        with self.assertRaises(P.Refuse) as caught:
            P.check_dropin(big, GEN)
        self.assertEqual(caught.exception.code, 'size')


class GenerationTests(unittest.TestCase):
    def test_accepts_four_digits_from_0001_to_9999(self):
        self.assertEqual(P.parse_generation('0001'), '0001')
        self.assertEqual(P.parse_generation('9999'), '9999')

    def test_refuses_anything_else(self):
        for text in ('0000', '1', '001', '00001', '-001', '+001', ' 001', '0001 ', '0001\n', 'abcd',
                     '١٢٣٤', ''):
            with self.subTest(text):
                with self.assertRaises(P.Refuse) as caught:
                    P.parse_generation(text)
                self.assertEqual(caught.exception.code, 'generation_invalid')


class InputPathTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(os.path.realpath(tempfile.mkdtemp()))

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_only_the_fixed_location_is_read(self):
        for path in ('/tmp/dropin.tmp', P.INPUT_PATH + ' ', P.INPUT_PATH + '/x', '/etc/shadow',
                     P.INPUT_PATH.replace('/run/', '/run/../run/'), P.INPUT_PATH.replace('dropin.tmp', 'lock')):
            with self.subTest(path):
                with self.assertRaises(P.Refuse) as caught:
                    P.read_input(path)
                self.assertEqual(caught.exception.code, 'input_path')

    def test_a_symbolic_link_is_refused(self):
        target = self.tmp / 'real.conf'
        target.write_bytes(GOOD)
        link = self.tmp / 'link.conf'
        os.symlink(target, link)
        with self.assertRaises(P.Refuse) as caught:
            P.read_regular(str(link))
        self.assertEqual(caught.exception.code, 'input_open')

    def test_a_directory_and_a_hard_link_are_refused(self):
        with self.assertRaises(P.Refuse) as caught:
            P.read_regular(str(self.tmp))
        self.assertEqual(caught.exception.code, 'input_not_regular')
        first = self.tmp / 'a.conf'
        first.write_bytes(GOOD)
        os.link(first, self.tmp / 'b.conf')
        with self.assertRaises(P.Refuse) as caught:
            P.read_regular(str(first))
        self.assertEqual(caught.exception.code, 'input_not_regular')

    def test_an_oversized_file_is_refused_and_a_regular_one_is_read_once(self):
        big = self.tmp / 'big.conf'
        big.write_bytes(b'#' * (P.MAX_BYTES + 1))
        with self.assertRaises(P.Refuse) as caught:
            P.read_regular(str(big))
        self.assertEqual(caught.exception.code, 'size')
        ok = self.tmp / 'ok.conf'
        ok.write_bytes(GOOD)
        self.assertEqual(P.read_regular(str(ok)), GOOD)


class PlacementTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(os.path.realpath(tempfile.mkdtemp()))
        self.dropins = self.tmp / 'dropins'
        self.dropins.mkdir(mode=0o755)
        self.uid = os.getuid()
        self.reloads = []

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def reload_ok(self):
        self.reloads.append('ok')
        return 0

    def reload_fail(self):
        self.reloads.append('fail')
        return 1

    def dest(self, gen=GEN):
        return self.dropins / ('60-auto-gen-%s.conf' % gen)

    def test_install_places_the_checked_bytes_and_reloads_once(self):
        digest = P.install_dropin(str(self.dropins), GEN, GOOD, self.reload_ok, owner_uid=self.uid)
        self.assertEqual(digest, hashlib.sha256(GOOD).hexdigest())
        self.assertEqual(self.dest().read_bytes(), GOOD)
        self.assertEqual(self.reloads, ['ok'])
        self.assertEqual(sorted(p.name for p in self.dropins.iterdir()), ['60-auto-gen-0007.conf'])

    def test_install_refuses_an_existing_drop_in_and_keeps_it(self):
        self.dest().write_bytes(b'old\n')
        with self.assertRaises(P.Refuse) as caught:
            P.install_dropin(str(self.dropins), GEN, GOOD, self.reload_ok, owner_uid=self.uid)
        self.assertEqual(caught.exception.code, 'dropin_exists')
        self.assertEqual(self.dest().read_bytes(), b'old\n')
        self.assertEqual(self.reloads, [])

    def test_install_refuses_unchecked_bytes_before_writing_anything(self):
        bad = GOOD.replace(b'[Service]\n', b'[Service]\nEnvironment=X=1\n')
        with self.assertRaises(P.Refuse) as caught:
            P.install_dropin(str(self.dropins), GEN, bad, self.reload_ok, owner_uid=self.uid)
        self.assertEqual(caught.exception.code, 'unexpected_directive')
        self.assertEqual(list(self.dropins.iterdir()), [])
        self.assertEqual(self.reloads, [])

    def test_a_failed_reload_removes_the_placed_drop_in(self):
        with self.assertRaises(P.Refuse) as caught:
            P.install_dropin(str(self.dropins), GEN, GOOD, self.reload_fail, owner_uid=self.uid)
        self.assertEqual(caught.exception.code, 'daemon_reload_failed')
        self.assertFalse(self.dest().exists())
        self.assertEqual(self.reloads, ['fail', 'fail'])

    def test_a_stale_temporary_file_is_replaced(self):
        (self.dropins / '.60-auto-gen-0007.conf.tmp').write_bytes(b'stale\n')
        P.install_dropin(str(self.dropins), GEN, GOOD, self.reload_ok, owner_uid=self.uid)
        self.assertEqual(self.dest().read_bytes(), GOOD)
        self.assertFalse((self.dropins / '.60-auto-gen-0007.conf.tmp').exists())

    def test_the_directory_must_be_a_real_directory_owned_by_root_and_not_writable_by_others(self):
        link = self.tmp / 'link'
        os.symlink(self.dropins, link)
        with self.assertRaises(P.Refuse) as caught:
            P.install_dropin(str(link), GEN, GOOD, self.reload_ok, owner_uid=self.uid)
        self.assertEqual(caught.exception.code, 'dropin_dir_unsafe')
        os.chmod(self.dropins, 0o775)
        with self.assertRaises(P.Refuse) as caught:
            P.install_dropin(str(self.dropins), GEN, GOOD, self.reload_ok, owner_uid=self.uid)
        self.assertEqual(caught.exception.code, 'dropin_dir_unsafe')
        os.chmod(self.dropins, 0o755)
        with self.assertRaises(P.Refuse) as caught:
            P.install_dropin(str(self.dropins), GEN, GOOD, self.reload_ok, owner_uid=self.uid + 1)
        self.assertEqual(caught.exception.code, 'dropin_dir_unsafe')
        with self.assertRaises(P.Refuse) as caught:
            P.install_dropin(str(self.tmp / 'missing'), GEN, GOOD, self.reload_ok, owner_uid=self.uid)
        self.assertEqual(caught.exception.code, 'dropin_dir_missing')

    def test_remove_deletes_only_the_named_drop_in_and_reloads(self):
        self.dest().write_bytes(GOOD)
        other = self.dropins / '60-auto-gen-0008.conf'
        other.write_bytes(GOOD)
        P.remove_dropin(str(self.dropins), GEN, self.reload_ok, owner_uid=self.uid)
        self.assertFalse(self.dest().exists())
        self.assertTrue(other.exists())
        self.assertEqual(self.reloads, ['ok'])

    def test_remove_is_idempotent_when_the_drop_in_is_absent(self):
        P.remove_dropin(str(self.dropins), GEN, self.reload_ok, owner_uid=self.uid)
        self.assertEqual(self.reloads, ['ok'])

    def test_remove_refuses_a_symbolic_link_and_leaves_its_target(self):
        target = self.tmp / 'target.conf'
        target.write_bytes(GOOD)
        os.symlink(target, self.dest())
        with self.assertRaises(P.Refuse) as caught:
            P.remove_dropin(str(self.dropins), GEN, self.reload_ok, owner_uid=self.uid)
        self.assertEqual(caught.exception.code, 'dropin_not_regular')
        self.assertTrue(target.exists())
        self.assertEqual(self.reloads, [])

    def test_remove_reports_a_failed_reload(self):
        with self.assertRaises(P.Refuse) as caught:
            P.remove_dropin(str(self.dropins), GEN, self.reload_fail, owner_uid=self.uid)
        self.assertEqual(caught.exception.code, 'daemon_reload_failed')


class DispatchTests(unittest.TestCase):
    """引数の検査。入力や配置に届く前に拒否されることを確かめる（システムへは触れない）。"""

    def setUp(self):
        self.tmp = Path(os.path.realpath(tempfile.mkdtemp()))

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def refused(self, args, code):
        with self.assertRaises(P.Refuse) as caught:
            P.dispatch(args, reload_fn=lambda: 0, dropin_dir=str(self.tmp), owner_uid=os.getuid())
        self.assertEqual(caught.exception.code, code)

    def test_unknown_or_malformed_commands_are_usage_errors(self):
        self.refused([], 'usage')
        self.refused(['shell'], 'usage')
        self.refused(['collector-stop', 'extra'], 'usage')
        self.refused(['collector-start', 'extra'], 'usage')
        self.refused(['dropin-install', '0007'], 'usage')
        self.refused(['dropin-remove'], 'usage')
        self.refused(['dropin-remove', '0007', 'extra'], 'usage')
        self.refused(['systemctl', 'stop', 'x'], 'usage')

    def test_generation_is_checked_before_anything_else(self):
        self.refused(['dropin-remove', '7'], 'generation_invalid')
        self.refused(['dropin-install', '0000', P.INPUT_PATH], 'generation_invalid')
        self.refused(['dropin-check', '../0007', P.INPUT_PATH], 'generation_invalid')

    def test_input_path_is_pinned(self):
        self.refused(['dropin-install', '0007', '/etc/shadow'], 'input_path')
        self.refused(['dropin-check', '0007', '/tmp/dropin.tmp'], 'input_path')

    def test_check_places_nothing_and_install_places_the_checked_file(self):
        source = self.tmp / 'dropin.tmp'
        source.write_bytes(GOOD)
        with mock.patch.object(P, 'INPUT_PATH', str(source)):
            message = P.dispatch(['dropin-check', GEN, str(source)], reload_fn=lambda: 0,
                                 dropin_dir=str(self.tmp), owner_uid=os.getuid())
            self.assertEqual(message, 'ok ' + hashlib.sha256(GOOD).hexdigest()[:12])
            self.assertFalse((self.tmp / '60-auto-gen-0007.conf').exists())
            message = P.dispatch(['dropin-install', GEN, str(source)], reload_fn=lambda: 0,
                                 dropin_dir=str(self.tmp), owner_uid=os.getuid())
            self.assertEqual(message, 'installed ' + hashlib.sha256(GOOD).hexdigest()[:12])
            self.assertEqual((self.tmp / '60-auto-gen-0007.conf').read_bytes(), GOOD)

    def test_systemctl_is_not_run_when_it_is_missing(self):
        with mock.patch.object(P, 'SYSTEMCTL', str(self.tmp / 'no-such-systemctl')):
            with self.assertRaises(P.Refuse) as caught:
                P.dispatch(['collector-stop'])
        self.assertEqual(caught.exception.code, 'systemctl_failed')

    def test_main_refuses_when_not_root(self):
        if os.geteuid() == 0:
            self.skipTest('the root check is only observable for a non-root caller')
        self.assertEqual(P.main(['auto-register-priv', 'collector-stop']), 1)


class PythonSideTests(unittest.TestCase):
    """本体（scripts/auto_register_new_channels.py）と補助の固定値と、補助へ渡す引数の形が合っていること。"""

    def test_constants_agree_with_the_helper(self):
        self.assertEqual(AR.PRIV_HELPER, '/usr/local/libexec/slacklogger/auto-register-priv')
        self.assertEqual(AR.PRIV, ['sudo', '-n', AR.PRIV_HELPER])
        self.assertEqual(P.UNIT, AR.COLLECTOR_UNIT)
        self.assertEqual(P.DROPIN_DIR, AR.COLLECTOR_DROPIN_DIR)
        self.assertTrue(P.INPUT_PATH.endswith('/' + AR.PRIV_INPUT_NAME))
        self.assertEqual(P.dropin_name(GEN), AR.DROPIN_NAME % int(GEN))

    def test_priv_generation_accepts_only_the_collector_drop_in_name_and_place(self):
        dest = os.path.join(AR.COLLECTOR_DROPIN_DIR, AR.DROPIN_NAME % 7)
        self.assertEqual(AR.priv_generation(dest), '0007')
        for bad in (os.path.join('/tmp', AR.DROPIN_NAME % 7), os.path.join(AR.COLLECTOR_DROPIN_DIR, '49-x.conf'),
                    os.path.join(AR.COLLECTOR_DROPIN_DIR, '60-auto-gen-0000.conf'),
                    os.path.join(AR.COLLECTOR_DROPIN_DIR, '..', AR.DROPIN_NAME % 7)):
            with self.subTest(bad):
                with self.assertRaises(AR.Stop) as caught:
                    AR.priv_generation(bad)
                self.assertEqual(caught.exception.code, 'dropin_dest_unexpected')


if __name__ == '__main__':
    unittest.main()
