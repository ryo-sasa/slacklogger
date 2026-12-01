"""利用者を分けた配置（docs/ops/os-users.md）の自動登録の試験。合成データだけ。root も systemd も使わない。

Run: python3 -B -m unittest discover -s tests/plan-migration -p 'test_auto_register*.py' -v
"""
import hashlib
import json
import os
from pathlib import Path
import shutil
import tempfile
import unittest

import importlib.util

HERE = Path(__file__).resolve().parent


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


T = _load('test_auto_register_new_channels', HERE / 'test_auto_register_new_channels.py')
AR = T.AR
ROOT = T.ROOT
P = _load('auto_register_priv', ROOT / 'deploy' / 'linux' / 'auto-register' / 'auto-register-priv.py')
TEMPLATES = ROOT / 'deploy' / 'linux' / 'os-users' / 'auto-register'

LAYOUT = {'version': 1,
          'collector_bin': '/opt/slacklogger/bundles/slacklogger-collector-runtime-abc/bin/slacklogger',
          'directory_bin': '/opt/slacklogger/bundles/slacklogger-multi-runtime-def/bin/slacklogger-directory',
          'membership_bin': '/opt/slacklogger/bundles/slacklogger-multi-runtime-ghi/bin/slacklogger-membership'}
GEN = '0003'
LABEL = 'ag0003-c4d5'


def template(kind):
    text = (TEMPLATES / (kind + '-dropin.conf.tmpl')).read_text(encoding='utf-8')
    return text.replace('<%s_BIN>' % kind.upper(), LAYOUT[kind + '_bin'])


def priv(*args):
    return 'sudo -n ' + AR.PRIV_HELPER + ' ' + ' '.join(args)


class SystemEnv(T.FakeEnv):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, **kwargs)
        self.system = True
        self.texts = {}

    def svc(self, argv):
        # 補助が読む入力ファイルは実行の後に消えるので、ここで中身を控える。
        if 'dropin-install' in argv or 'settings-dropin-install' in argv:
            key = argv[-3] if 'settings-dropin-install' in argv else 'collector'
            self.texts[key] = Path(argv[-1]).read_text(encoding='utf-8')
        key = ' '.join(argv)
        result = super().svc(argv)
        if result == 0 and 'settings-restart' in argv:
            self.active_map[AR.UNIT_BY_KIND[argv[-1]]] = True
        return result


class SystemPipelineTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.mkdtemp()
        self.base = T.build_fixture(self.tmp)
        T.use_fixture_collector_dir(self, self.tmp)
        systemd = Path(self.tmp) / 'systemd'
        old = AR.SYSTEMD_DIR
        AR.SYSTEMD_DIR = str(systemd)
        self.addCleanup(setattr, AR, 'SYSTEMD_DIR', old)
        state = AR.load_state(self.base)
        for kind in ('directory', 'membership'):
            directory = systemd / (AR.UNIT_BY_KIND[kind] + '.d')
            directory.mkdir(parents=True)
            state['live'][kind + '_dropin_dir'] = str(directory)
        for kind in ('collector', 'directory', 'membership'):
            Path(state['live'][kind + '_template']).write_text(template(kind), encoding='utf-8')
        AR.save_state(self.base, state)
        self.rows = [T.candidate_row(sid, kind, 'registered') for kind, sid in
                     T.plan_pairs(AR.gen_dir(self.base, 0) / 'plan.json')]
        self.new = T.candidate_row('C500000001', 'public', 'new-public')

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def env(self, extra=()):
        return SystemEnv(self.base, self.rows + list(extra))

    def svc_calls(self, env):
        return [call[1] for call in env.calls if call[0] == 'svc']

    def test_registration_publishes_copies_and_restarts_system_units_through_the_helper(self):
        env = self.env([self.new])
        code, fields, exit_code, _ = T.run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('registered', 0))
        calls = self.svc_calls(env)
        self.assertFalse([c for c in calls if '--user' in c])
        checks = [c for c in calls if ' check-copy ' in c]
        self.assertEqual([c.split()[4] for c in checks],
                         ['collector-plan', 'collector-windows', 'directory', 'membership'])
        published = [c.split()[4] for c in calls if ' publish ' in c]
        self.assertEqual(published, ['collector-plan', 'collector-windows', 'directory', 'membership'])
        order = [next(i for i, c in enumerate(calls) if needle in c) for needle in (
            priv('publish', 'collector-windows'), ' dropin-install ', priv('collector-start'),
            priv('publish', 'directory'), priv('settings-dropin-install', 'directory'),
            priv('settings-restart', 'directory'), priv('publish', 'membership'),
            priv('settings-restart', 'membership'))]
        self.assertEqual(order, sorted(order))
        self.assertIn('--plan /var/lib/slacklogger/collector/public-collection-plan-ag0001-', env.texts['collector'])
        for kind in ('directory', 'membership'):
            self.assertIn('--config /var/lib/slacklogger/%s/team-%s-settings-ag0001-' % (kind, kind),
                          env.texts[kind])
        # 生成の出力先は slackdev の置き場のまま。状態はそのパスを記録する。
        state = AR.load_state(self.base)
        self.assertTrue(state['plan']['path'].startswith(self.tmp))

    def test_the_rendered_drop_ins_pass_the_root_helper_checks(self):
        env = self.env([self.new])
        T.run_pipeline(self.base, env)
        P.check_dropin(env.texts['collector'].encode('utf-8'), '0001', LAYOUT)
        for kind in ('directory', 'membership'):
            P.check_dropin(env.texts[kind].encode('utf-8'), '0001',
                           pattern=P.settings_exec_pattern(kind, '0001', LAYOUT))

    def test_a_service_copy_mismatch_stops_before_any_change(self):
        env = self.env([self.new])
        state = AR.load_state(self.base)
        key = priv('check-copy', 'directory', os.path.basename(state['directory']['path']),
                   state['directory']['sha256'])
        env.fail.add(key)
        with self.assertRaises(AR.Stop) as caught:
            T.run_pipeline(self.base, env)
        self.assertEqual(caught.exception.code, 'service_copy_mismatch')
        self.assertEqual(self.svc_calls(env)[-1], key)
        self.assertNotIn(priv('collector-stop'), self.svc_calls(env))

    def test_the_read_only_run_does_not_use_sudo(self):
        env = self.env([self.new])
        code, _, exit_code, _ = T.run_pipeline(self.base, env, dry_run=True)
        self.assertEqual((code, exit_code), ('dry_run', 0))
        self.assertEqual(self.svc_calls(env), [])

    def test_a_failed_membership_restart_rolls_back_through_the_helper(self):
        env = self.env([self.new])
        env.fail_once.add(priv('settings-restart', 'membership'))
        code, fields, exit_code, _ = T.run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('rolled_back', 1))
        self.assertEqual(fields['stop'], 'membership_restart_failed')
        calls = self.svc_calls(env)
        for kind in ('directory', 'membership'):
            self.assertIn(priv('settings-dropin-remove', kind, '0001'), calls)
        self.assertEqual(calls.count(priv('settings-restart', 'directory')), 2)
        self.assertFalse([c for c in calls if '--user' in c])
        self.assertEqual(AR.load_state(self.base)['generation'], 0)

    def test_a_failed_publish_after_apply_rolls_back(self):
        env = self.env([self.new])

        original = env.svc

        def svc(argv):
            if 'publish' in argv and argv[-2] == 'collector-plan':
                env.calls.append(('svc', ' '.join(argv)))
                return 1
            return original(argv)

        env.svc = svc
        code, fields, exit_code, _ = T.run_pipeline(self.base, env)
        self.assertEqual((code, exit_code), ('rolled_back', 1))
        self.assertEqual(fields['stop'], 'publish_failed')
        self.assertIn(('owner', 'rollback-apply.sql'), env.calls)

    def test_settings_drop_in_destination_is_fixed(self):
        good = os.path.join(AR.SYSTEMD_DIR, AR.DIRECTORY_UNIT + '.d', '60-auto-gen-0002.conf')
        self.assertEqual(AR.settings_generation('directory', good), '0002')
        for bad in (good.replace('directory', 'membership'), good.replace('0002', '0000'),
                    '/tmp/60-auto-gen-0002.conf'):
            with self.subTest(bad), self.assertRaises(AR.Stop):
                AR.settings_generation('directory', bad)


class HelperLayoutTests(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(os.path.realpath(tempfile.mkdtemp()))
        self.uid = os.getuid()
        self.ids = (os.getuid(), os.getgid())
        self.mirror = self.tmp / 'mirror'
        self.services = self.tmp / 'services'
        for sub in ('public', 'team-directory', 'team-membership'):
            (self.mirror / sub).mkdir(parents=True)
        for sub in ('collector', 'directory', 'membership'):
            (self.services / sub).mkdir(parents=True)
            (self.services / sub).chmod(0o700)

    def tearDown(self):
        shutil.rmtree(self.tmp, ignore_errors=True)

    def publish(self, kind, name):
        return P.publish(kind, name, str(self.mirror), str(self.services), self.uid, self.ids)

    def refused(self, code, function, *args, **kwargs):
        with self.assertRaises(P.Refuse) as caught:
            function(*args, **kwargs)
        self.assertEqual(caught.exception.code, code)

    def layout_file(self, doc, mode=0o644):
        path = self.tmp / 'auto-register.json'
        path.write_text(json.dumps(doc), encoding='utf-8')
        path.chmod(mode)
        return str(path)

    def test_layout_is_optional_and_validated(self):
        self.assertIsNone(P.load_layout(str(self.tmp / 'missing'), self.uid))
        self.assertEqual(P.load_layout(self.layout_file(LAYOUT), self.uid), LAYOUT)
        self.refused('layout_unsafe', P.load_layout, self.layout_file(LAYOUT, 0o664), self.uid)
        self.refused('layout_unsafe', P.load_layout, self.layout_file(LAYOUT), self.uid + 1)
        for key, value in (('collector_bin', '/home/slackdev/x/bin/slacklogger'),
                           ('collector_bin', '/opt/slacklogger/bundles/../../bin/slacklogger'),
                           ('directory_bin', LAYOUT['membership_bin']),
                           ('membership_bin', '/opt/slacklogger/bundles/a b/bin/slacklogger-membership'),
                           ('extra', 'x'), ('version', 2)):
            with self.subTest(key=key, value=value):
                self.refused('layout_invalid', P.load_layout,
                             self.layout_file(dict(LAYOUT, **{key: value})), self.uid)

    def test_new_commands_need_the_layout(self):
        for argv in (['publish', 'directory', 'x'], ['settings-restart', 'directory'],
                     ['check-copy', 'directory', 'x', 'a' * 64], ['settings-dropin-remove', 'directory', GEN]):
            with self.subTest(argv):
                self.refused('usage', P.dispatch, argv, lambda: 0)

    def test_the_collector_drop_in_check_follows_the_layout(self):
        label = '/var/lib/slacklogger/collector/public-collection-%s-' + LABEL + '.json'
        text = AR.render(template('collector'), {
            'PLAN_PATH': label % 'plan', 'PLAN_SHA256': 'a' * 64,
            'WINDOWS_PATH': (label % 'x').replace('public-collection-x', 'public-collector-windows'),
            'WINDOWS_SHA256': 'b' * 64}).encode('utf-8')
        P.check_dropin(text, GEN, LAYOUT)
        self.refused('exec_mismatch', P.check_dropin, text, GEN)
        self.refused('exec_mismatch', P.check_dropin, text, '0004', LAYOUT)

    def test_the_settings_drop_in_check_refuses_deviations(self):
        path = '/var/lib/slacklogger/directory/team-directory-settings-%s.json' % LABEL
        good = AR.render(template('directory'), {'SETTINGS_PATH': path, 'SETTINGS_SHA256': 'a' * 64})
        pattern = P.settings_exec_pattern('directory', GEN, LAYOUT)
        P.check_dropin(good.encode('utf-8'), GEN, pattern=pattern)
        cases = [good.replace('[Service]\n', '[Service]\nUser=root\n'),
                 good.replace(' run\n', ' run --extra\n'),
                 good.replace('HOME=/nonexistent', 'HOME=/root'),
                 good.replace(LAYOUT['directory_bin'], LAYOUT['membership_bin']),
                 good.replace('/var/lib/slacklogger/directory/', '/var/lib/slacklogger/membership/'),
                 good.replace(LABEL, 'ag0004-c4d5')]
        for text in cases:
            with self.subTest(text), self.assertRaises(P.Refuse):
                P.check_dropin(text.encode('utf-8'), GEN, pattern=pattern)

    def test_publish_copies_once_and_never_replaces(self):
        name = 'public-collection-plan-%s.json' % LABEL
        source = self.mirror / 'public' / name
        source.write_bytes(b'{"plan": 1}\n')
        self.assertEqual(self.publish('collector-plan', name), 'published')
        copy = self.services / 'collector' / name
        self.assertEqual(copy.read_bytes(), b'{"plan": 1}\n')
        self.assertEqual(copy.stat().st_mode & 0o7777, 0o600)
        self.assertEqual(copy.stat().st_nlink, 1)
        self.assertEqual(self.publish('collector-plan', name), 'already')
        source.write_bytes(b'{"plan": 2}\n')
        self.refused('copy_differs', self.publish, 'collector-plan', name)
        self.assertEqual(copy.read_bytes(), b'{"plan": 1}\n')
        self.assertEqual(sorted(p.name for p in copy.parent.iterdir()), [name])
        P.check_copy('collector-plan', name, hashlib.sha256(b'{"plan": 1}\n').hexdigest(),
                     str(self.services), self.ids)
        self.refused('copy_mismatch', P.check_copy, 'collector-plan', name, 'a' * 64,
                     str(self.services), self.ids)

    def test_check_copy_accepts_the_unlabelled_names_of_generation_zero(self):
        copy = self.services / 'directory' / 'settings-v7.json'
        copy.write_bytes(b'x')
        copy.chmod(0o600)
        P.check_copy('directory', 'settings-v7.json', hashlib.sha256(b'x').hexdigest(),
                     str(self.services), self.ids)
        for name in ('../collector/x.json', '.hidden.json', 'a/b.json', 'x.conf'):
            with self.subTest(name):
                self.refused('name_invalid', P.check_copy, 'directory', name, 'a' * 64,
                             str(self.services), self.ids)

    def test_publish_refuses_links_other_names_and_unsafe_directories(self):
        name = 'public-collection-plan-%s.json' % LABEL
        outside = self.tmp / 'secret'
        outside.write_bytes(b'secret')
        os.symlink(outside, self.mirror / 'public' / name)
        self.refused('input_open', self.publish, 'collector-plan', name)
        os.unlink(self.mirror / 'public' / name)
        os.link(outside, self.mirror / 'public' / name)
        self.refused('input_not_regular', self.publish, 'collector-plan', name)
        os.unlink(self.mirror / 'public' / name)
        (self.mirror / 'public' / name).write_bytes(b'{}')
        self.refused('input_owner', P.publish, 'collector-plan', name, str(self.mirror), str(self.services),
                     self.uid + 1, self.ids)
        self.refused('name_invalid', self.publish, 'collector-plan', 'public-collector.env')
        self.refused('name_invalid', self.publish, 'collector-plan', 'public-collection-plan-v4.json')
        self.refused('kind_invalid', self.publish, 'web', name)
        (self.services / 'collector').chmod(0o750)
        self.refused('service_dir_unsafe', self.publish, 'collector-plan', name)

    def test_publish_follows_no_link_inside_the_service_directory(self):
        name = 'public-collection-plan-%s.json' % LABEL
        (self.mirror / 'public' / name).write_bytes(b'{}')
        victim = self.tmp / 'victim'
        victim.write_bytes(b'keep')
        os.symlink(victim, self.services / 'collector' / name)
        self.refused('copy_unsafe', self.publish, 'collector-plan', name)
        os.unlink(self.services / 'collector' / name)
        os.symlink(victim, self.services / 'collector' / ('.%s.tmp' % name))
        self.assertEqual(self.publish('collector-plan', name), 'published')
        self.assertEqual(victim.read_bytes(), b'keep')

    def test_published_settings_may_only_name_the_two_service_files(self):
        name = 'team-directory-settings-%s.json' % LABEL
        good = {'version': 2, 'database_url_file': '/var/lib/slacklogger/directory/database-url',
                'slack_token_file': '/var/lib/slacklogger/directory/slack-bot-token', 'targets': []}
        cases = [dict(good, database_url_file='/home/slackdev/.config/slacklogger/x'),
                 dict(good, slack_token_file='/var/lib/slacklogger/membership/slack-bot-token'),
                 dict(good, extra='/etc/shadow'),
                 dict(good, targets=[{'path': '/etc/shadow'}]),
                 {k: v for k, v in good.items() if k != 'slack_token_file'},
                 dict(good, database_url_file='relative')]
        source = self.mirror / 'team-directory' / name
        for doc in cases:
            with self.subTest(doc=sorted(doc)):
                source.write_text(json.dumps(doc), encoding='utf-8')
                self.refused('settings_path', self.publish, 'directory', name)
        source.write_text(json.dumps(good), encoding='utf-8')
        self.assertEqual(self.publish('directory', name), 'published')

    def test_settings_drop_ins_go_only_to_the_two_units(self):
        for unit in ('web', 'collector', '../x'):
            with self.subTest(unit):
                self.refused('unit_invalid', P.dispatch, ['settings-restart', unit], lambda: 0,
                             layout=LAYOUT)


if __name__ == '__main__':
    unittest.main()
