#!/usr/bin/python3 -I
"""SlackLogger 新しく参加したチャンネルの自動登録の特権補助（WSL の root で動く固定の補助）。

配置先: /usr/local/libexec/slacklogger/auto-register-priv（root:root 0755。親ディレクトリも root 所有）。
sudoers（deploy/linux/auto-register/sudoers-slacklogger-auto-register）は slackdev にこのパスだけを
NOPASSWD で許す。引数の検査はこの補助の中で行う。

利用者を分けた配置（docs/ops/os-users.md）では、root だけが書ける /etc/slacklogger/auto-register.json がある。
このファイルがあると、収集の drop-in の実行ファイルと計画・窓の場所はサービス用の配置になり、下の
「利用者を分けた配置だけの操作」も使える。ファイルが無いと、これまでの5つの操作だけを受ける。

どちらの配置でも使う操作:

  collector-stop            収集サービスを止める
  collector-start           収集サービスを起動する
  dropin-check NNNN INPUT   drop-in の内容を検査する（配置しない。読み取りだけ）
  dropin-install NNNN INPUT 検査に通った drop-in を 60-auto-gen-NNNN.conf として置き、daemon-reload する
  dropin-remove NNNN        60-auto-gen-NNNN.conf を削除し、daemon-reload する

利用者を分けた配置だけの操作（KIND は collector-plan・collector-windows・directory・membership）:

  publish KIND NAME               slackdev の置き場の NAME を、サービスの置き場へ写す。上書きしない
  check-copy KIND NAME SHA256     サービスの置き場の NAME の SHA-256 が一致するかを確かめる
  settings-dropin-install UNIT NNNN INPUT  directory・membership の system の drop-in を置く
  settings-dropin-remove UNIT NNNN         同じ drop-in を削除する
  settings-restart UNIT                    directory・membership の unit を再起動し、active を確かめる

NNNN は 0001〜9999 の4桁。INPUT は固定の場所（~slackdev/auto-register/run/dropin.tmp）だけを受ける。
入力は一度だけ開いて読み、その同じバイト列を検査してから置く（検査のあとで差し替えられない）。
drop-in は雛形と完全一致するものだけを受ける。[Service] の前はコメント行（# で始まり、バックスラッシュを
含まない）だけ。[Service] の後は ExecStart= の空行リセットと、固定バンドル・固定ディレクトリの計画と窓を指す
ExecStart の1行だけ。計画と窓のファイル名は世代番号と同じラベル（agNNNN-xxxx）を持つこと。

終了コード: 0 は成功、1 は拒否または失敗（理由の区分だけを標準エラーへ出す）。
"""
import hashlib
import json
import os
import pwd
import re
import stat
import subprocess
import sys

HOME = '/home/slackdev'
UNIT = 'slacklogger-k22-public-collector.service'
SYSTEMCTL = '/usr/bin/systemctl'
DROPIN_DIR = '/etc/systemd/system/slacklogger-k22-public-collector.service.d'
INPUT_PATH = HOME + '/auto-register/run/dropin.tmp'
BUNDLE_BIN = HOME + '/slacklogger-collector-runtime-a0774f0f77bb/bin/slacklogger'
PUBLIC_DIR = HOME + '/.config/slacklogger/public'
MAX_BYTES = 4096
SYSTEMCTL_ENV = {'PATH': '/usr/sbin:/usr/bin:/sbin:/bin'}

# ---- 利用者を分けた配置 ----------------------------------------------------------------------
LAYOUT_PATH = '/etc/slacklogger/auto-register.json'
SYSTEMD_DIR = '/etc/systemd/system'
SERVICE_ROOT = '/var/lib/slacklogger'
MIRROR_ROOT = HOME + '/.config/slacklogger'
MIRROR_OWNER = 'slackdev'
BUNDLES = '/opt/slacklogger/bundles'
LAYOUT_BINS = {'collector_bin': 'slacklogger', 'directory_bin': 'slacklogger-directory',
               'membership_bin': 'slacklogger-membership'}
SETTINGS_UNITS = {'directory': 'slacklogger-team-directory.service',
                  'membership': 'slacklogger-team-membership.service'}
MAX_DOCUMENT_BYTES = 4 * 1024 * 1024
AG_LABEL = 'ag[0-9]{4}-[0-9a-f]{4}'
# KIND: (slackdev の置き場, サービス名, 写せる名前の形)
KINDS = {
    'collector-plan': ('public', 'collector', r'public-collection-plan-%s\.json' % AG_LABEL),
    'collector-windows': ('public', 'collector', r'public-collector-windows-%s\.json' % AG_LABEL),
    'directory': ('team-directory', 'directory', r'team-directory-settings-%s\.json' % AG_LABEL),
    'membership': ('team-membership', 'membership', r'team-membership-settings-%s\.json' % AG_LABEL),
}
# check-copy は、世代 0 の名前（番号の無いもの）も確かめる。
PLAIN_NAME = re.compile(r'[A-Za-z0-9_][A-Za-z0-9._-]{0,120}\.json')


class Refuse(Exception):
    def __init__(self, code):
        Exception.__init__(self, code)
        self.code = code


def parse_generation(text):
    if not re.fullmatch(r'[0-9]{4}', text) or text == '0000':
        raise Refuse('generation_invalid')
    return text


def dropin_name(gen):
    return '60-auto-gen-%s.conf' % gen


def exec_pattern(gen, layout=None):
    """雛形の ExecStart の1行（世代 gen のラベル付きの計画と窓だけを許す）。"""
    label = 'ag%s-[0-9a-f]{4}' % gen
    binary = BUNDLE_BIN if layout is None else layout['collector_bin']
    public = PUBLIC_DIR if layout is None else SERVICE_ROOT + '/collector'
    return re.compile(
        'ExecStart=' + re.escape(binary) + ' slack-collect-public'
        ' --plan ' + re.escape(public) + '/public-collection-plan-' + label + r'\.json'
        ' --plan-sha256 [0-9a-f]{64}'
        ' --windows ' + re.escape(public) + '/public-collector-windows-' + label + r'\.json'
        ' --windows-sha256 [0-9a-f]{64}')


def settings_exec_pattern(unit_kind, gen, layout):
    """directory・membership の drop-in の ExecStart の1行。"""
    label = 'ag%s-[0-9a-f]{4}' % gen
    path = '%s/%s/team-%s-settings-' % (SERVICE_ROOT, unit_kind, unit_kind)
    return re.compile(
        'ExecStart=/usr/bin/env -i PATH=/usr/bin:/bin HOME=/nonexistent '
        + re.escape(layout[unit_kind + '_bin']) + ' --config ' + re.escape(path) + label + r'\.json run')


def check_dropin(data, gen, layout=None, pattern=None):
    """drop-in の内容を検査する。通れば内容の SHA-256（16進）を返す。"""
    if not data or len(data) > MAX_BYTES:
        raise Refuse('size')
    if not data.endswith(b'\n'):
        raise Refuse('no_final_newline')
    if any(byte in data for byte in (b'\r', b'\t', b'\\', b'\x00')):
        raise Refuse('forbidden_byte')
    try:
        text = data.decode('utf-8')
    except UnicodeDecodeError:
        raise Refuse('encoding')
    lines = text[:-1].split('\n')
    if any(ch < ' ' or ch == '\x7f' for line in lines for ch in line):
        raise Refuse('forbidden_char')
    if '[Service]' not in lines:
        raise Refuse('no_service_section')
    at = lines.index('[Service]')
    head, body = lines[:at], lines[at + 1:]
    if any(not line.startswith('#') for line in head):
        raise Refuse('unexpected_line')
    if len(body) != 2 or body[0] != 'ExecStart=':
        raise Refuse('unexpected_directive')
    if (pattern or exec_pattern(gen, layout)).fullmatch(body[1]) is None:
        raise Refuse('exec_mismatch')
    return hashlib.sha256(data).hexdigest()


def read_regular(path, limit=MAX_BYTES, owner_uid=None):
    """通常ファイルを一度だけ開いて読む。シンボリックリンク（最後の要素）・別名・大きすぎるものは拒否する。"""
    try:
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    except OSError:
        raise Refuse('input_open')
    try:
        st = os.fstat(fd)
        if not stat.S_ISREG(st.st_mode) or st.st_nlink != 1:
            raise Refuse('input_not_regular')
        if owner_uid is not None and st.st_uid != owner_uid:
            raise Refuse('input_owner')
        if st.st_size > limit:
            raise Refuse('size')
        chunks, total = [], 0
        while True:
            chunk = os.read(fd, 65536)
            if not chunk:
                break
            total += len(chunk)
            if total > limit:
                raise Refuse('size')
            chunks.append(chunk)
    finally:
        os.close(fd)
    return b''.join(chunks)


def read_input(path):
    if path != INPUT_PATH:
        raise Refuse('input_path')
    if os.path.realpath(os.path.dirname(path)) != os.path.dirname(path):
        raise Refuse('input_path_link')
    return read_regular(path)


def check_dir(path, owner_uid):
    try:
        st = os.lstat(path)
    except OSError:
        raise Refuse('dropin_dir_missing')
    if not stat.S_ISDIR(st.st_mode) or st.st_uid != owner_uid or st.st_mode & (stat.S_IWGRP | stat.S_IWOTH):
        raise Refuse('dropin_dir_unsafe')


def install_dropin(dropin_dir, gen, data, reload_fn, owner_uid=0, layout=None, pattern=None):
    check_dir(dropin_dir, owner_uid)
    digest = check_dropin(data, gen, layout, pattern)
    dest = os.path.join(dropin_dir, dropin_name(gen))
    tmp = os.path.join(dropin_dir, '.' + dropin_name(gen) + '.tmp')
    if os.path.lexists(dest):
        raise Refuse('dropin_exists')
    if os.path.lexists(tmp):
        os.unlink(tmp)
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, 0o644)
    try:
        with os.fdopen(fd, 'wb') as handle:
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        os.rename(tmp, dest)
    except BaseException:
        if os.path.lexists(tmp):
            os.unlink(tmp)
        raise
    if reload_fn() != 0:
        os.unlink(dest)
        reload_fn()
        raise Refuse('daemon_reload_failed')
    return digest


def remove_dropin(dropin_dir, gen, reload_fn, owner_uid=0):
    check_dir(dropin_dir, owner_uid)
    dest = os.path.join(dropin_dir, dropin_name(gen))
    if os.path.lexists(dest):
        if not stat.S_ISREG(os.lstat(dest).st_mode):
            raise Refuse('dropin_not_regular')
        os.unlink(dest)
    if reload_fn() != 0:
        raise Refuse('daemon_reload_failed')


def systemctl(*args):
    if not os.path.isfile(SYSTEMCTL):
        return 127
    try:
        return subprocess.run([SYSTEMCTL] + list(args), stdin=subprocess.DEVNULL,
                              stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                              env=SYSTEMCTL_ENV, timeout=300).returncode
    except (OSError, subprocess.SubprocessError):
        return 127


def load_layout(path=LAYOUT_PATH, owner_uid=0):
    """利用者を分けた配置の設定。無ければ None。root の持ち物で、他者が書けないものだけを使う。"""
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        return None
    if not stat.S_ISREG(st.st_mode) or st.st_uid != owner_uid or st.st_mode & (stat.S_IWGRP | stat.S_IWOTH):
        raise Refuse('layout_unsafe')
    try:
        doc = json.loads(read_regular(path))
    except ValueError:
        raise Refuse('layout_invalid')
    if not isinstance(doc, dict) or set(doc) != {'version'} | set(LAYOUT_BINS) or doc['version'] != 1:
        raise Refuse('layout_invalid')
    for key, name in LAYOUT_BINS.items():
        value = doc[key]
        pattern = re.escape(BUNDLES) + r'/[A-Za-z0-9_][A-Za-z0-9._-]*/bin/' + re.escape(name)
        if not isinstance(value, str) or re.fullmatch(pattern, value) is None:
            raise Refuse('layout_invalid')
    return doc


def lookup_owner(name):
    try:
        entry = pwd.getpwnam(name)
    except KeyError:
        raise Refuse('owner_unknown')
    return entry.pw_uid, entry.pw_gid


def check_kind(kind, name, publishing):
    if kind not in KINDS:
        raise Refuse('kind_invalid')
    pattern = re.compile(KINDS[kind][2]) if publishing else PLAIN_NAME
    if pattern.fullmatch(name) is None:
        raise Refuse('name_invalid')
    return KINDS[kind]


def check_settings(data, service):
    """設定の中の絶対パスは、そのサービスの置き場の決まった2つだけを許す。"""
    try:
        doc = json.loads(data.decode('utf-8'))
    except (UnicodeDecodeError, ValueError):
        raise Refuse('settings_invalid')
    fixed = {'database_url_file': '%s/%s/database-url' % (SERVICE_ROOT, service),
             'slack_token_file': '%s/%s/slack-bot-token' % (SERVICE_ROOT, service)}
    seen = set()

    def walk(value, key):
        if isinstance(value, dict):
            for child_key, child in value.items():
                walk(child, child_key)
        elif isinstance(value, list):
            for child in value:
                walk(child, key)
        elif isinstance(value, str) and (value.startswith('/') or key in fixed):
            if fixed.get(key) != value:
                raise Refuse('settings_path')
            seen.add(key)

    walk(doc, None)
    if seen != set(fixed):
        raise Refuse('settings_path')


class ServiceDir:
    """サービスの置き場。持ち主はサービスの利用者なので、開いたディレクトリからの相対でだけ扱う。"""

    def __init__(self, service, service_root, ids):
        self.uid, self.gid = ids
        try:
            self.fd = os.open(os.path.join(service_root, service),
                              os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW | os.O_CLOEXEC)
        except OSError:
            raise Refuse('service_dir_missing')
        st = os.fstat(self.fd)
        if st.st_uid != self.uid or stat.S_IMODE(st.st_mode) != 0o700:
            os.close(self.fd)
            raise Refuse('service_dir_unsafe')

    def close(self):
        os.close(self.fd)

    def read(self, name):
        """無ければ None。"""
        try:
            fd = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC, dir_fd=self.fd)
        except FileNotFoundError:
            return None
        except OSError:
            raise Refuse('copy_unsafe')
        with os.fdopen(fd, 'rb') as handle:
            st = os.fstat(handle.fileno())
            if (not stat.S_ISREG(st.st_mode) or st.st_nlink != 1 or st.st_uid != self.uid
                    or stat.S_IMODE(st.st_mode) != 0o600 or st.st_size > MAX_DOCUMENT_BYTES):
                raise Refuse('copy_unsafe')
            return handle.read(MAX_DOCUMENT_BYTES + 1)

    def create(self, name, data):
        tmp = '.%s.tmp' % name
        try:
            os.unlink(tmp, dir_fd=self.fd)
        except FileNotFoundError:
            pass
        fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW | os.O_CLOEXEC, 0o600,
                     dir_fd=self.fd)
        try:
            with os.fdopen(fd, 'wb') as handle:
                os.fchown(handle.fileno(), self.uid, self.gid)
                os.fchmod(handle.fileno(), 0o600)
                handle.write(data)
                handle.flush()
                os.fsync(handle.fileno())
            # 既存の名前は置き換えない（link は既にあると失敗する）。
            os.link(tmp, name, src_dir_fd=self.fd, dst_dir_fd=self.fd, follow_symlinks=False)
        finally:
            os.unlink(tmp, dir_fd=self.fd)
        os.fsync(self.fd)


def publish(kind, name, mirror_root=MIRROR_ROOT, service_root=SERVICE_ROOT, mirror_uid=None, ids=None):
    mirror_sub, service, _ = check_kind(kind, name, publishing=True)
    source_dir = os.path.join(mirror_root, mirror_sub)
    if os.path.realpath(source_dir) != source_dir:
        raise Refuse('input_path_link')
    if mirror_uid is None:
        mirror_uid = lookup_owner(MIRROR_OWNER)[0]
    data = read_regular(os.path.join(source_dir, name), MAX_DOCUMENT_BYTES, mirror_uid)
    if kind in SETTINGS_UNITS:
        check_settings(data, service)
    target = ServiceDir(service, service_root, ids or lookup_owner('slacklogger_' + service))
    try:
        current = target.read(name)
        if current is None:
            target.create(name, data)
            return 'published'
        if current != data:
            raise Refuse('copy_differs')
        return 'already'
    finally:
        target.close()


def check_copy(kind, name, digest, service_root=SERVICE_ROOT, ids=None):
    _, service, _ = check_kind(kind, name, publishing=False)
    if re.fullmatch(r'[0-9a-f]{64}', digest) is None:
        raise Refuse('digest_invalid')
    target = ServiceDir(service, service_root, ids or lookup_owner('slacklogger_' + service))
    try:
        current = target.read(name)
    finally:
        target.close()
    if current is None or hashlib.sha256(current).hexdigest() != digest:
        raise Refuse('copy_mismatch')


def settings_unit(unit_kind):
    if unit_kind not in SETTINGS_UNITS:
        raise Refuse('unit_invalid')
    return SETTINGS_UNITS[unit_kind]


def dispatch_layout(cmd, rest, layout, reload_fn, systemd_dir, owner_uid):
    """利用者を分けた配置だけの操作。該当しなければ None。"""
    if cmd == 'publish' and len(rest) == 2:
        return publish(rest[0], rest[1])
    if cmd == 'check-copy' and len(rest) == 3:
        check_copy(rest[0], rest[1], rest[2])
        return ''
    if cmd == 'settings-restart' and len(rest) == 1:
        unit = settings_unit(rest[0])
        if systemctl('restart', unit) != 0 or systemctl('is-active', '--quiet', unit) != 0:
            raise Refuse('systemctl_failed')
        return ''
    if cmd == 'settings-dropin-install' and len(rest) == 3:
        unit = settings_unit(rest[0])
        gen = parse_generation(rest[1])
        data = read_input(rest[2])
        directory = os.path.join(systemd_dir, unit + '.d')
        pattern = settings_exec_pattern(rest[0], gen, layout)
        return 'installed ' + install_dropin(directory, gen, data, reload_fn, owner_uid, pattern=pattern)[:12]
    if cmd == 'settings-dropin-remove' and len(rest) == 2:
        unit = settings_unit(rest[0])
        remove_dropin(os.path.join(systemd_dir, unit + '.d'), parse_generation(rest[1]), reload_fn, owner_uid)
        return ''
    return None


def dispatch(args, reload_fn=None, dropin_dir=DROPIN_DIR, owner_uid=0, layout=None, systemd_dir=SYSTEMD_DIR):
    """引数を検査して1つの固定の操作を行う。成功時は表示する短い文字列（無ければ空）を返す。"""
    if reload_fn is None:
        reload_fn = lambda: systemctl('daemon-reload')
    if not args:
        raise Refuse('usage')
    cmd, rest = args[0], args[1:]
    if layout is not None:
        message = dispatch_layout(cmd, rest, layout, reload_fn, systemd_dir, owner_uid)
        if message is not None:
            return message
    if cmd in ('collector-stop', 'collector-start') and not rest:
        verb = 'stop' if cmd == 'collector-stop' else 'start'
        if systemctl(verb, UNIT) != 0:
            raise Refuse('systemctl_failed')
        return ''
    if cmd == 'dropin-remove' and len(rest) == 1:
        remove_dropin(dropin_dir, parse_generation(rest[0]), reload_fn, owner_uid)
        return ''
    if cmd in ('dropin-check', 'dropin-install') and len(rest) == 2:
        gen = parse_generation(rest[0])
        data = read_input(rest[1])
        if cmd == 'dropin-check':
            return 'ok ' + check_dropin(data, gen, layout)[:12]
        return 'installed ' + install_dropin(dropin_dir, gen, data, reload_fn, owner_uid, layout)[:12]
    raise Refuse('usage')


def main(argv):
    try:
        if os.geteuid() != 0:
            raise Refuse('not_root')
        message = dispatch(argv[1:], layout=load_layout())
    except Refuse as exc:
        sys.stderr.write('refused: %s\n' % exc.code)
        return 1
    except OSError:
        sys.stderr.write('refused: os_error\n')
        return 1
    if message:
        print(message)
    return 0


if __name__ == '__main__':
    sys.exit(main(sys.argv))
