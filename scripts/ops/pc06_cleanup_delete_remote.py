"""`pc06_cleanup_delete.py` が ssh の標準入力で渡す、06PC で動く側。直接は実行しない。

呼び出し元が `CONFIG` を足す。mode は check・delete・cluster-check・cluster-export・cluster-drop。
消してよいかはこのファイルの定義だけで決める。出すのは行番号・区分・件数・指紋だけで、パスは出さない。
cluster-export は標準出力にデータの tar を流すので、行は標準エラーに出す。
"""
import datetime
import fnmatch
import hashlib
import json
import os
import pwd
import re
import socket
import stat
import subprocess
import sys

HOST = 'SEISAKUHP-06'
HOME = '/home/slackdev'
SRV = '/srv/slacklogger'
JST = datetime.timezone(datetime.timedelta(hours=9))
# これ以降にできたホームの項目は、進行中の作業のものかもしれないので止める。
RECENT_FROM = datetime.datetime(2026, 11, 27, tzinfo=JST).timestamp()

# ---------------------------------------------------------------- 残すもの

# --release でも外れない。同じ・親・子のどれも消さない。
KEEP_ALWAYS = [HOME + '/' + n for n in (
    '.ssh', '.vscode-server', '.cache', '.dotnet', '.rustup', '.cargo', '.config/ice_master_updater',
    'rust-cache-pins-20261127', 'rust-cache-pins-cache-b-20261127', 'rust-cache-pins-cache-b-20261127-integ',
    'rust-cache-pins-cache-b-20261127-p4h1013', 'rust-cache-pins-cache-b-20261127-ab2274',
    'rust-cache-pins-cache-b-20261127-p4hca09', 'rust-cache-pins-cache-b-20261128-p4h4b75',
    ':')] + [
    '/srv/ice-manager', '/etc/ssh', '/etc/postgresql', '/etc/apparmor.d/slack',
    SRV + '/ledger-test/rust-cache', SRV + '/ledger-test/slacklogger-auth-build.lock'] + [
    SRV + '/lab/' + n for n in ('postgres17', 'bin', 'build', 'downloads', 'gnupg')]
# 下の場所の直下にある、この形の名前。大文字と小文字は分けない。親（~/projects・~/src）も消せなくなる。
KEEP_ALWAYS_NAMES = ['ice_*', 'ice-manager*', 'ice_master*', 'verify_ice*', 'fix_ice*', 'rust-cache-pins-*']
KEEP_NAME_BASES = [HOME, HOME + '/projects', HOME + '/projects/slacklogger', HOME + '/src']
# 時期が来るまで残す。--release にそのパスそのものを指定したときだけ外れる。
KEEP_UNTIL_RELEASED = [HOME + '/ab-revisit-evidence', HOME + '/tls-hotfix-2026-11-27-evidence'] + [
    HOME + '/projects/slacklogger/' + n for n in (
        'verification-tls-collector-26aa0f53ae17', 'verification-tls-directory-c3fa4c7e5c4f',
        'verification-tls-membership-971e40a8a9a8', 'verification-tls-web-94642c74e04b',
        'verification-attach-baa9d5f')] + [
    # 4 時間の版。4 時間の配置が終わるまで。配らない版の分も残す。
    HOME + '/period4h-101364b6b6a8-evidence', HOME + '/slacklogger-auth-verification-p4h-1013',
    HOME + '/projects/slacklogger/verification-period4h-101364b6b6a8',
    HOME + '/period4h-ca0932e35ce1-evidence', HOME + '/slacklogger-auth-verification-p4h-ca09',
    HOME + '/projects/slacklogger/verification-period4h-ca0932e35ce1',
    HOME + '/period4h-4b759bd7fbe0-evidence', HOME + '/slacklogger-auth-verification-p4h-4b75',
    HOME + '/projects/slacklogger/verification-period4h-4b759bd7fbe0'] + [
    # A・B の版。配置が終わり、戻しの見込みが無くなるまで。
    HOME + '/ab-revisit-2274e6894b98-evidence', HOME + '/slacklogger-auth-verification-ab2274-1127',
    HOME + '/projects/slacklogger/verification-revisit-2274e6894b98']
# ほかの担当の作業が終わるまで残すもの（場所, 名前の形）。外し方は上と同じ。
KEEP_FOR_OTHERS = [
    # 添付の担当：添付の本番の反映が済むまで。
    (HOME, 'slacklogger-auth-verification-att-*'),
    (HOME, 'attach-verify-2026-11-27-evidence'),
    (HOME + '/projects/slacklogger', 'verification-attach-baa9d5f-testfix*'),
]

# ---------------------------------------------------------------- 消してよい範囲（計画の区切り）

# 11-27 にできた TLS の試験と調査の作業ディレクトリ。名前を列挙したものだけを V1 に入れる。
TLS_DIRS = ['slacklogger-auth-verification-%s-%s' % (kind, part)
            for kind in ('tls', 'diag', 'diag-testfix', 'diag-testfix2')
            for part in ('collector', 'directory', 'membership', 'web')]
# 11-27 にできていても、名前を指定して消してよいもの（TLS のほか）。ブランチの整理の試験は main に取り込み済み。
INTEG_SOURCE = 'verification-integrate-e2335d074243'
INTEG_DIRS = ['slacklogger-auth-verification-integ-1127', 'integ-verify-2026-11-27-evidence']
DATA_DIRS = [
    'expand140-*', 'expand10-*', 'pilot-originals-*', 'pilot-native-*', 'admission-*', 'auto-register',
    'window-*', 'period4h-backup-*', 'period4h-rollback-backup-*', 'period4h-cutover-*', 'target-add-*',
    'plan-migration-*', 'private-*', 'enable-private-*', 'cutover-*', 'collector-interval-*',
    'collector-stage2-*', 'stage1-*', 'stage3-*', 'cap-analysis-*', 'membership-48h-*', 'evidence-archive-*',
    'archived-*', 'attachment-*', 'maintenance-*', 'user-resolution-*', 'lane-*',
]
VERIFICATION_DIRS = [
    'slacklogger-auth-verification-*', 'slacklogger-prototype-*', 'slacklogger-positive-*',
    'slacklogger-sqlfix-*', 'slacklogger-test-pg17-*', 'slacklogger-fd*', 'slacklogger-admission-input-*',
    'slacklogger-collector-http-input-*', 'slacklogger-step2-logs', 'slacklogger-sync', 'slacklogger-verify-*',
]
USER_AREAS = [
    ('G1', HOME + '/.config/systemd/user', ['slacklogger-*']),
    ('G1', HOME + '/.local/lib', ['slacklogger']),
    ('G2', SRV + '/k22', ['secrets', 'private', 'config', 'evidence']),
    ('G2', HOME + '/.config', ['slacklogger']),
    ('G3', SRV + '/k22', ['pgdata', 'bao-data', 'bin', 'membership-refresh-state',
                          'membership-refresh-failure-tests', 'state', 'socket']),
    ('D', SRV + '/k22', ['originals']),
    ('D', HOME, DATA_DIRS),
    ('V1', HOME, VERIFICATION_DIRS),
    ('V2', HOME, ['slacklogger-*-runtime-*', 'slacklogger-web-query-*']),
    ('V3', HOME, ['src', 'collector-*-evidence', 'period4h-candidate-*', 'period4h-verify-*', 'aisession-*',
                  'attach-verify-*', 'build-logs-*', 'integ-verify-2026-11-27-evidence']),
    ('V3', HOME + '/projects', ['*']),
    ('V3', HOME + '/projects/slacklogger', ['*']),
    ('V4', SRV + '/lab', ['artifacts', 'bao-data', 'bao.hcl', 'copies', 'pgdata', 'private', 'object-secrets',
                          'objects', 'socket']),
    ('V5', SRV + '/ledger-test', ['cargo-home', 'compiler-tmp-k22', 'evidence', 'helpers', 'src', 'src-*',
                                  'tde17-k22-*']),
    ('V7', HOME, ['resource-log', 'unit-backup-*', 'ui-deploy-*', 'git-inventory-*']),
    ('evidence', HOME, ['ab-revisit-evidence', 'tls-hotfix-2026-11-27-evidence']),
]
DEV_LOG = 'postgresql-16-slacklogger_dev.log'
ROOT_AREAS = [
    ('G1', '/etc/systemd/system', ['slacklogger-k22-*', 'slacklogger-api-dev.service',
                                   'slacklogger-embedding-dev.service']),
    ('G1', '/usr/local/libexec', ['slacklogger', 'slacklogger-k22-capacity.py']),
    ('G1', '/etc/sudoers.d', ['slacklogger-auto-register']),
    ('V6', SRV, ['dev']),
    ('V6', '/var/log/postgresql', [DEV_LOG, DEV_LOG + '.[0-9]', DEV_LOG + '.[0-9].gz', DEV_LOG + '.[0-9][0-9].gz']),
    # root が持ち主の記録があり、slackdev では消せない。
    ('D', HOME, ['maintenance-20261031']),
]

DEV_CLUSTER = ('16', 'slacklogger_dev', SRV + '/dev/pgdata')
# pg_dropcluster は、データと一緒に設定のディレクトリも消すので、両方を写す。
DEV_CONFIG = '/etc/postgresql/16/slacklogger_dev'
# (理由の頭, 場所)。書庫の中の最上位の名前は、場所の最後の名前。
DEV_TREES = (('datadir', DEV_CLUSTER[2]), ('config', DEV_CONFIG))
ICE_CLUSTER = ('17', 'ice_manager', '/srv/ice-manager/postgresql/17/ice_manager')


class Env:
    def __init__(self):
        # 試験のための置き換え。PREFIX が無ければ、ほかの置き換えは読まない。
        self.prefix = os.environ.get('PC06_DELETE_PREFIX', '')
        test = os.environ if self.prefix else {}
        self.host = test.get('PC06_DELETE_HOSTNAME') or socket.gethostname()
        self.user = test.get('PC06_DELETE_USER') or pwd.getpwuid(os.geteuid()).pw_name
        self.uid = int(test.get('PC06_DELETE_UID') or os.geteuid())
        self.births = None
        if self.prefix:
            with open(test.get('PC06_DELETE_BIRTHS')) as fh:
                self.births = json.load(fh)

    def real(self, logical):
        return self.prefix + logical

    def logical(self, real):
        if self.prefix and real.startswith(self.prefix + '/'):
            return real[len(self.prefix):]
        return real

    def birth(self, logical):
        if self.births is not None:
            return self.births.get(logical, 1000000000)
        done = subprocess.run(['stat', '-c', '%W', '--', logical], capture_output=True, text=True)
        try:
            return int(done.stdout.strip())
        except ValueError:
            return 0


def related(a, b):
    return a == b or a.startswith(b + '/') or b.startswith(a + '/')


def resolved(env, logical):
    """残すものは、書いたパスと、symlink をたどった先の両方を守る。"""
    return {logical, env.logical(os.path.realpath(env.real(logical)))}


def kept_sets(env, extra):
    always = set()
    for path in KEEP_ALWAYS:
        always |= resolved(env, path)
    for base in KEEP_NAME_BASES:
        try:
            names = os.listdir(env.real(base))
        except FileNotFoundError:
            names = []
        for name in names:
            if any(fnmatch.fnmatchcase(name.lower(), p) for p in KEEP_ALWAYS_NAMES):
                always |= resolved(env, base + '/' + name)
    until = {path: resolved(env, path) for path in KEEP_UNTIL_RELEASED}
    for base, pattern in KEEP_FOR_OTHERS:
        try:
            names = os.listdir(env.real(base))
        except OSError:
            names = []
        found = [n for n in names if fnmatch.fnmatchcase(n, pattern)]
        # 形でない名前は、無くても守る（親を消せないように）。
        if not any(c in pattern for c in '*?['):
            found.append(pattern)
        for name in found:
            until[base + '/' + name] = resolved(env, base + '/' + name)
    in_progress = set()
    for path in extra:
        in_progress |= resolved(env, path)
    return always, until, in_progress


def category(path, areas):
    parent, name = os.path.split(path)
    for label, base, patterns in areas:
        if parent == base and any(fnmatch.fnmatchcase(name, p) for p in patterns):
            return label
    return None


def recent_applies(path):
    """11-27 以降にできたか書き換わったものを止める場所か。計画に名前のあるものは除く。"""
    parent, name = os.path.split(path)
    if parent not in (HOME, HOME + '/projects', HOME + '/projects/slacklogger', SRV + '/lab',
                      SRV + '/ledger-test'):
        return False
    if parent == HOME and name in TLS_DIRS + INTEG_DIRS:
        return False
    if parent == HOME + '/projects/slacklogger' and name == INTEG_SOURCE:
        return False
    return True


def birth_reason(env, path):
    born = env.birth(env.real(path) if env.births is None else path)
    if born <= 0:
        return 'birth_unknown'
    return 'recent' if born >= RECENT_FROM else None


def tree_reason(env, real, as_root):
    """(理由, ファイル数, 大きさ, 中のファイルの一番新しい更新時刻)。消している途中で権限やマウントで止まるものを、先に見つける。"""
    uid = env.uid
    if os.path.ismount(real):
        return 'mount_point', 0, 0, 0
    parent = os.path.dirname(real)
    if not as_root:
        if not os.access(parent, os.W_OK | os.X_OK):
            return 'not_deletable', 0, 0, 0
        parent_stat = os.stat(parent)
        if parent_stat.st_mode & stat.S_ISVTX and uid not in (parent_stat.st_uid, os.lstat(real).st_uid):
            return 'not_deletable', 0, 0, 0
    top = os.lstat(real)
    if not stat.S_ISDIR(top.st_mode):
        return None, 1, top.st_size, top.st_mtime
    files = size = newest = 0
    stack = [real]
    while stack:
        current = stack.pop()
        if not as_root:
            # 自分のディレクトリの書き込み禁止は、削除の直前に戻せる。
            if not os.access(current, os.R_OK | os.X_OK):
                return 'not_deletable', files, size, newest
            if not os.access(current, os.W_OK) and os.lstat(current).st_uid != uid:
                return 'not_deletable', files, size, newest
        try:
            with os.scandir(current) as it:
                children = list(it)
        except OSError:
            return 'not_deletable', files, size, newest
        for child in children:
            if child.is_dir(follow_symlinks=False):
                if os.path.ismount(child.path):
                    return 'mount_inside', files, size, newest
                stack.append(child.path)
            else:
                info = child.stat(follow_symlinks=False)
                files += 1
                size += info.st_size
                # ディレクトリの更新時刻は、中を消しただけでも変わるので見ない。
                newest = max(newest, info.st_mtime)
    return None, files, size, newest


def examine(env, path, config, kept):
    """(消せない理由か None, 区切り, ファイル数, 大きさ)。"""
    def no(reason, label='-'):
        return reason, label, 0, 0

    if not path.startswith('/'):
        return no('not_absolute')
    if path != path.strip() or any(c in path for c in '*?[') or not path.isprintable():
        return no('bad_characters')
    if os.path.normpath(path) != path or path.startswith('//'):
        return no('not_normalized')
    release = set(config.get('release') or ())
    always, until, in_progress = kept
    if any(related(path, k) for k in always):
        return no('protected')
    for owner, forms in until.items():
        if any(related(path, k) for k in forms) and not (path == owner and path in release):
            return no('kept_until_released')
    if any(related(path, k) for k in in_progress):
        return no('in_progress')
    label = category(path, ROOT_AREAS if config.get('root') else USER_AREAS)
    if label is None:
        return no('outside_plan')
    real = env.real(path)
    try:
        info = os.lstat(real)
    except FileNotFoundError:
        return no('missing', label)
    except OSError:
        return no('not_deletable', label)
    if stat.S_ISLNK(info.st_mode):
        return no('symlink', label)
    parent = os.path.dirname(real)
    if os.path.realpath(parent) != parent:
        return no('parent_is_symlink', label)
    # 開発用の DB のデータが残っている間は、置き場ごと消さない。写しを作ってから cluster-drop で消す。
    if path == SRV + '/dev' and os.path.lexists(env.real(DEV_CLUSTER[2])):
        return no('dev_cluster_not_dropped', label)
    watched = path not in release and recent_applies(path)
    if watched:
        reason = birth_reason(env, path)
        if reason:
            return no(reason, label)
    reason, files, size, newest = tree_reason(env, real, bool(config.get('root')))
    # 古いディレクトリの中に、進行中の作業が書き足したもの。
    if reason is None and watched and newest >= RECENT_FROM:
        reason = 'modified_recently'
    return reason, label, files, size


def emit(*parts, **options):
    print('|'.join(str(p) for p in parts), file=options.get('file') or sys.stdout, flush=True)


def check_entries(env, config):
    """一覧の全部を調べる。戻り値は拒んだ数。"""
    kept = kept_sets(env, config.get('keep') or ())
    entries = config['entries']
    paths = [path for _, path in entries]
    rejected = 0
    for number, path in entries:
        reason, label, files, size = examine(env, path, config, kept)
        if reason is None and paths.count(path) > 1:
            reason = 'duplicate'
        if reason is None and any(path != other and path.startswith(other + '/') for other in paths):
            reason = 'inside_another_entry'
        if reason:
            rejected += 1
            emit('REJECT', number, reason, label)
        else:
            emit('ENTRY', number, label, files, size)
    for path in config.get('release') or ():
        if path not in paths:
            rejected += 1
            emit('REJECT', 0, 'release_not_in_list', '-')
    # 書き間違いのパスは何も守らないので、拒む。区切りの欄は、何番目の --keep か。
    for index, path in enumerate(config.get('keep') or (), 1):
        reason = None
        if not path.startswith('/') or path.startswith('//') or os.path.normpath(path) != path:
            reason = 'keep_not_normalized'
        elif not os.path.lexists(env.real(path)):
            reason = 'keep_not_found'
        if reason:
            rejected += 1
            emit('REJECT', 0, reason, 'keep%d' % index)
    return rejected


def make_writable(real):
    """自分が持ち主の、書き込み禁止のディレクトリに書き込みを戻す。symlink はたどらない。"""
    stack = [real]
    while stack:
        current = stack.pop()
        info = os.lstat(current)
        if not stat.S_ISDIR(info.st_mode):
            continue
        if info.st_uid == os.geteuid() and not info.st_mode & stat.S_IWUSR:
            os.chmod(current, stat.S_IMODE(info.st_mode) | stat.S_IWUSR)
        with os.scandir(current) as it:
            stack.extend(child.path for child in it if child.is_dir(follow_symlinks=False))


def delete_entries(env, config):
    if check_entries(env, config):
        emit('DONE', 'rejected')
        return 3
    for number, path in config['entries']:
        # 直前にもう一度調べる。
        reason = examine(env, path, config, kept_sets(env, config.get('keep') or ()))[0]
        if reason:
            emit('FAIL', number, reason)
            emit('DONE', 'stopped')
            return 1
        real = env.real(path)
        if env.prefix and not real.startswith(env.prefix + '/'):
            emit('FAIL', number, 'outside_prefix')
            emit('DONE', 'stopped')
            return 1
        try:
            if not config.get('root'):
                make_writable(real)
            done = subprocess.run(['rm', '-rf', '--one-file-system', '--', real], capture_output=True)
            failed = done.returncode != 0 or os.path.lexists(real)
        except OSError:
            failed = True
        if failed:
            emit('FAIL', number, 'rm_failed')
            emit('DONE', 'stopped')
            return 1
        emit('DEL', number)
    emit('DONE', 'deleted')
    return 0


# ---------------------------------------------------------------- 開発用の DB のクラスタ

def clusters():
    done = subprocess.run(['pg_lsclusters', '-h'], capture_output=True, text=True)
    if done.returncode != 0:
        return None
    rows = []
    for line in done.stdout.splitlines():
        parts = line.split()
        if len(parts) < 6:
            return None
        rows.append({'ver': parts[0], 'name': parts[1], 'port': parts[2], 'status': parts[3], 'datadir': parts[5]})
    return rows


def judge_clusters(rows):
    """(理由か None, 消すクラスタ, ICE のクラスタ)。"""
    if rows is None:
        return 'lsclusters_failed', None, None
    target = [r for r in rows if (r['ver'], r['name']) == DEV_CLUSTER[:2]]
    ice = [r for r in rows if (r['ver'], r['name']) == ICE_CLUSTER[:2]]
    if len(target) != 1:
        return 'dev_cluster_not_found', None, None
    if len(ice) != 1 or ice[0]['datadir'] != ICE_CLUSTER[2] or ice[0]['status'] != 'online':
        return 'ice_cluster_unexpected', None, None
    if target[0]['datadir'] != DEV_CLUSTER[2]:
        return 'dev_cluster_datadir', None, None
    if target[0]['status'] != 'down':
        return 'dev_cluster_not_down', None, None
    if target[0]['port'] == ice[0]['port']:
        return 'same_port', None, None
    others = [r for r in rows if r is not target[0] and (r['datadir'] + '/').startswith(SRV + '/dev/')]
    if others:
        return 'another_cluster_under_dev', None, None
    return None, target[0], ice[0]


def datadir_state(real):
    """(ファイル数, 大きさ, 指紋)。中は読まず、名前・大きさ・更新時刻を使う。読めないものがあれば None。"""
    rows, files, size = [], 0, 0
    stack = [real]
    try:
        while stack:
            current = stack.pop()
            with os.scandir(current) as it:
                children = list(it)
            for child in children:
                info = child.stat(follow_symlinks=False)
                directory = child.is_dir(follow_symlinks=False)
                if directory:
                    stack.append(child.path)
                elif stat.S_ISREG(info.st_mode):
                    files += 1
                    size += info.st_size
                rows.append('%s\0%d\0%d\0%o' % (os.path.relpath(child.path, real), 0 if directory else info.st_size,
                                                 0 if directory else info.st_mtime_ns, info.st_mode))
    except OSError:
        return None
    joined = '\n'.join(sorted(rows)).encode('utf-8', 'surrogateescape')
    return files, size, hashlib.sha256(joined).hexdigest()


def real_directory(env, logical):
    """symlink でないディレクトリで、途中にも symlink が無い。"""
    real = env.real(logical)
    try:
        info = os.lstat(real)
    except OSError:
        return False
    return stat.S_ISDIR(info.st_mode) and os.path.realpath(real) == real


def link_leaves(real):
    """外を指す symlink があるか。tar は参照先を写さない。"""
    def fail(error):
        raise error

    for current, directories, files in os.walk(real, onerror=fail):
        for name in directories + files:
            path = os.path.join(current, name)
            if os.path.islink(path) and not (os.path.realpath(path) + os.sep).startswith(real + os.sep):
                return True
    return False


def judge(env):
    """(理由か None, 消すクラスタ, ICE のクラスタ)。"""
    reason, target, ice = judge_clusters(clusters())
    if reason:
        return reason, None, None
    for label, logical in DEV_TREES:
        if not real_directory(env, logical):
            return 'dev_%s_not_a_real_directory' % label, None, None
    return None, target, ice


def export_cluster(env, config):
    """停止中の開発用のクラスタのデータと設定を、tar にして標準出力に流す。行は標準エラーに出す。"""
    def say(*parts):
        emit(*parts, file=sys.stderr)

    reason = judge(env)[0]
    if reason:
        say('ERR', reason)
        return 3
    before, command = [], ['tar', '--numeric-owner', '-cf', '-']
    for label, logical in DEV_TREES:
        real = env.real(logical)
        state = datadir_state(real)
        if state is None:
            say('ERR', label + '_unreadable')
            return 3
        if link_leaves(real):
            say('ERR', label + '_link_outside')
            return 3
        before.append(state)
        command += ['-C', os.path.dirname(real), os.path.basename(real)]
    total = sum(state[1] for state in before)
    if total > config['max_bytes']:
        say('ERR', 'too_large_bytes_%d' % total)
        return 3
    process = subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
    digest, sent = hashlib.sha256(), 0
    for chunk in iter(lambda: process.stdout.read(1 << 20), b''):
        digest.update(chunk)
        sent += len(chunk)
        sys.stdout.buffer.write(chunk)
    sys.stdout.buffer.flush()
    process.stdout.close()
    if process.wait() != 0:
        say('ERR', 'tar_failed')
        return 1
    for (label, logical), state in zip(DEV_TREES, before):
        if datadir_state(env.real(logical)) != state:
            say('ERR', label + '_changed_while_reading')
            return 1
    for (label, logical), state in zip(DEV_TREES, before):
        say('TREE', os.path.basename(logical), state[0], state[1], state[2])
    say('STREAM', digest.hexdigest(), sent)
    say('DONE', 'exported')
    return 0


def cluster(env, config):
    reason, target, ice = judge(env)
    if reason:
        emit('ERR', reason)
        return 3
    value = hashlib.sha256(json.dumps([target, ice], sort_keys=True).encode()).hexdigest()[:16]
    emit('CLUSTER', value)
    if config['mode'] == 'cluster-check':
        emit('DONE', 'checked')
        return 0
    if config.get('expect') != value:
        emit('ERR', 'cluster_changed')
        return 3
    expected = config.get('expect_trees') or {}
    for label, logical in DEV_TREES:
        state = datadir_state(env.real(logical))
        # 写した後に変わっていたら、消さない。
        if state is None or state[2] != expected.get(os.path.basename(logical)):
            emit('ERR', label + '_changed_since_export')
            return 3
    done = subprocess.run(['pg_dropcluster', DEV_CLUSTER[0], DEV_CLUSTER[1]], capture_output=True)
    after = clusters()
    gone = after is not None and not [r for r in after if (r['ver'], r['name']) == DEV_CLUSTER[:2]]
    ice_same = after is not None and ice in after
    if done.returncode != 0 or not gone or not ice_same:
        emit('ERR', 'drop_failed_gone_%d_ice_same_%d' % (gone, ice_same))
        return 1
    emit('DONE', 'dropped')
    return 0


def main(config):
    env = Env()
    out = sys.stderr if config.get('mode') == 'cluster-export' else None
    if env.host.upper() != HOST:
        emit('ERR', 'host_mismatch', file=out)
        return 3
    if env.user != ('root' if config.get('root') else 'slackdev'):
        emit('ERR', 'user_mismatch', file=out)
        return 3
    mode = config.get('mode')
    if mode in ('cluster-check', 'cluster-export', 'cluster-drop'):
        if not config.get('root'):
            emit('ERR', 'root_required', file=sys.stderr if mode == 'cluster-export' else None)
            return 3
        return export_cluster(env, config) if mode == 'cluster-export' else cluster(env, config)
    if mode == 'check':
        rejected = check_entries(env, config)
        emit('DONE', 'rejected' if rejected else 'checked')
        return 3 if rejected else 0
    if mode == 'delete':
        return delete_entries(env, config)
    emit('ERR', 'bad_config')
    return 2


if __name__ == '__main__':
    sys.exit(main(globals().get('CONFIG') or {}))
