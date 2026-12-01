#!/usr/bin/env python3
"""`k22_file_archive.py` が ssh の標準入力で渡す、対象の機械で動く側。直接は実行しない。

呼び出し元が先頭に `CONFIG = {...}` の行を足す。キーは profile、mode（list・pack・hash）、skip_sha256、exclude。
skip_sha256 は、NixOS に同じ内容の写しがあるファイルの指紋。どの mode も一覧を出す。
exclude は、キーの名前を確かめて書庫から外すと決めたファイルの絶対パス。pc07-config だけで使う。
- list: ファイルを開かず、名前と大きさだけで区分して、件数を標準エラーに出す。
- pack: 標準出力は gzip の tar。最後の項目が一覧（MANIFEST_NAME）。ファイルは 1 回読み、読んだ内容を書庫と指紋の両方に使う。
- hash: 標準出力は今の一覧（JSON）。内容は書き出さない。

対象の機械にはファイルを作らない。標準エラーは件数と区分だけ（パスは一覧の中だけに入る）。
"""
import fnmatch
import glob
import hashlib
import io
import json
import os
import re
import socket
import stat
import sys
import tarfile

MANIFEST_NAME = '__k22_manifest__.json'
HOME = '/home/slackdev'

# ---------------------------------------------------------------- 範囲

# 07PC：本番の unit・設定。秘密と判定したものは入れない。
PC07_ROOTS = [
    {'base': '/etc/systemd/system', 'names': ['slacklogger*']},
    {'base': '/etc/systemd/system', 'names': ['*.wants', '*.requires'], 'child': ['slacklogger*']},
    {'base': HOME + '/.config/systemd/user', 'names': ['slacklogger*']},
    {'base': HOME + '/.config/systemd/user', 'names': ['*.wants', '*.requires'], 'child': ['slacklogger*']},
    {'base': '/usr/local/libexec', 'names': ['slacklogger*']},
    {'base': HOME + '/.config/slacklogger'},
    {'base': '/srv/slacklogger/k22/config'},
    {'base': '/srv/slacklogger/k22/pgdata',
     'files': ['pg_hba.conf', 'pg_ident.conf', 'postgresql.conf', 'postgresql.auto.conf']},
    {'base': '/srv/slacklogger/k22/bin', 'names': ['*.py']},
    {'base': HOME + '/auto-register', 'skip_dirs': ['logs', 'run', 'work']},
    {'base': HOME + '/admission-auto', 'skip_dirs': ['logs', 'run', 'work']},
    {'base': HOME + '/resource-log', 'names': ['*.sh']},
    {'base': HOME + '/plan-migration-2026-10-24/tools'},
    {'base': HOME, 'names': ['slacklogger-*-runtime-*'], 'files_in_match': ['source.manifest', 'binaries.sha256']},
    {'base': '/mnt/c/Users/*/slacklogger-ops', 'names': ['*.ps1', '*.xml', '*.md']},
]

# 06PC：データにあたるものを含む作業ディレクトリ。中の、秘密と実行ファイル以外を全部入れる。
# データの置き場では target・.git・node_modules・__pycache__ も中を読む。読まないものか除くものがあれば、書庫を作らない。
PC06_DATA_DIRS = [
    'expand140-*', 'expand10-*', 'pilot-originals-*', 'pilot-native-*', 'admission-*', 'auto-register',
    'window-*', 'period4h-backup-*', 'period4h-rollback-backup-*', 'period4h-cutover-*', 'target-add-*',
    'plan-migration-*', 'private-*', 'enable-private-*', 'cutover-*', 'collector-interval-*',
    'collector-stage2-*', 'stage1-*', 'stage3-*', 'cap-analysis-*', 'membership-48h-*', 'evidence-archive-*',
    'archived-*', 'attachment-*', 'maintenance-*', 'user-resolution-*', 'lane-*',
]
# ここから下は、片付けで消すがデータの置き場ではない場所。データ・圧縮・ダンプの形のファイルだけを入れる。
PC06_VERIFICATION_DIRS = [
    'slacklogger-auth-verification-*', 'slacklogger-prototype-*', 'slacklogger-positive-*',
    'slacklogger-sqlfix-*', 'slacklogger-test-pg17-*', 'slacklogger-fd*', 'slacklogger-admission-input-*',
    'slacklogger-collector-http-input-*', 'slacklogger-step2-logs', 'slacklogger-sync', 'slacklogger-verify-*',
]
PC06_OTHER_HOME_DIRS = [
    'slacklogger-*-runtime-*', 'slacklogger-web-query-*', 'src', 'projects', 'collector-*-evidence',
    'period4h-candidate-*', 'period4h-verify-*', 'aisession-*', 'attach-verify-*', 'build-logs-*',
    'resource-log', 'unit-backup-*', 'ui-deploy-*', 'git-inventory-*', 'integ-verify-2026-11-27-evidence',
]
SRV = '/srv/slacklogger'
# 06PC に残すソース。消さないので書庫の範囲に入れない。
PC06_KEPT_SOURCES = [
    HOME + '/projects/slacklogger/' + name for name in (
        'verification-tls-collector-26aa0f53ae17', 'verification-tls-directory-c3fa4c7e5c4f',
        'verification-tls-membership-971e40a8a9a8', 'verification-tls-web-94642c74e04b',
        'verification-attach-baa9d5f', 'verification-period4h-101364b6b6a8', 'verification-revisit-2274e6894b98',
        'verification-period4h-ca0932e35ce1', 'verification-period4h-4b759bd7fbe0')
]
# 秘密が入る場所。書庫に入れずに消すので、中に入らない。
PC06_CLOSED_DIRS = [SRV + '/lab/private', SRV + '/lab/object-secrets']
# 範囲の外を指す symlink のうち、参照先がここなら消えないか、書庫に入れないと決まっているので数えない。
PC06_KEPT_TARGETS = PC06_KEPT_SOURCES + PC06_CLOSED_DIRS + [
    HOME + '/' + name for name in (
        'ab-revisit-evidence', 'tls-hotfix-2026-11-27-evidence', 'rust-cache-pins-20261127',
        'rust-cache-pins-cache-b-20261127', 'rust-cache-pins-cache-b-20261127-integ', '.rustup', '.cargo',
        'period4h-101364b6b6a8-evidence', 'rust-cache-pins-cache-b-20261127-p4h1013',
        'ab-revisit-2274e6894b98-evidence', 'rust-cache-pins-cache-b-20261127-ab2274',
        'period4h-ca0932e35ce1-evidence', 'rust-cache-pins-cache-b-20261127-p4hca09',
        'period4h-4b759bd7fbe0-evidence', 'rust-cache-pins-cache-b-20261128-p4h4b75')
] + [SRV + '/ledger-test/rust-cache'] + [SRV + '/lab/' + n for n in
                                        ('postgres17', 'bin', 'build', 'downloads', 'gnupg')]
PC06_ROOTS = [
    {'base': HOME, 'names': PC06_DATA_DIRS},
    {'base': SRV + '/k22/originals'},
    {'base': HOME, 'names': PC06_VERIFICATION_DIRS, 'select': 'data'},
    {'base': HOME, 'names': PC06_OTHER_HOME_DIRS, 'select': 'data'},
    {'base': SRV + '/k22', 'select': 'data',
     'names': ['evidence', 'membership-refresh-state', 'membership-refresh-failure-tests', 'state']},
    {'base': SRV + '/lab', 'select': 'data', 'not_names': ['postgres17', 'bin', 'build', 'downloads', 'gnupg']},
    {'base': SRV + '/ledger-test', 'select': 'data',
     'not_names': ['rust-cache', 'slacklogger-auth-build.lock']},
    {'base': SRV + '/dev', 'select': 'data'},
]

# エクスポートの置き場。名前も内容も秘密の判定をしないのは、この中だけ。
# 展開した場所は、エクスポートの名前の JSON。原本の置き場は、名前が日付の形でないので全部。
# 原本のファイルの URL には、Slack の token の形の取得用の値が付いている。
EXPORT_DIRS = re.compile(r'^/home/slackdev/(?:expand140-|expand10-|pilot-originals-)[^/]*/')
ORIGINALS_DIR = '/srv/slacklogger/k22/originals/'

PROFILES = {
    # every_value：代入の形は、値の長さに関係なく除く。
    'pc07-config': {'host': 'SEISAKUHP-07', 'roots': PC07_ROOTS, 'every_value': True},
    # list_skipped：中を読まないディレクトリのパス・数・指紋を一覧に残し、削除の直前に比べる。
    # data_exempt：データの形のファイルは本文が入るので、代入の形では除かない。
    'pc06-data': {'host': 'SEISAKUHP-06', 'roots': PC06_ROOTS, 'list_skipped': True, 'data_exempt': True,
                  'export_dirs': EXPORT_DIRS, 'originals_dir': ORIGINALS_DIR, 'exclude_dirs': PC06_KEPT_SOURCES, 'kept_targets': PC06_KEPT_TARGETS,
                  'link_areas': [HOME + '/', SRV + '/'], 'closed_dirs': PC06_CLOSED_DIRS},
}

# ---------------------------------------------------------------- 区分

# データの置き場の外では、中を読まずに数と指紋だけを残す。
BUILD_DIRS = {'target', 'node_modules', '.git', '__pycache__'}
SECRET_DIRS = {'secrets', 'private', 'trial-admin', 'bao-data', 'recovery-keys', 'object-secrets', 'gnupg'}
# 名前で秘密とみなすもの。開かずに除く。
ALWAYS_SECRET_NAMES = ['*.env', '.env*', '*.private.*', '*pgpass*']
SECRET_NAMES = [
    '*database-url*', '*database_url*', '*password*', '*token*', '*.key', '*.agekey', 'identity*',
    'bao-init*', '*unseal*', '*oidc-client*', '*roles.json', '*secret*', '*credential*', '*.cred',
    'id_ed25519*', 'id_rsa*', '*.pem',
]
# プログラムと unit の定義は、名前に token などがあっても秘密ではないことが多いので、内容で判定する。
CODE_SUFFIXES = ('.py', '.sh', '.service', '.timer', '.socket', '.conf', '.hcl', '.ps1', '.xml')

SECRET_CONTENT = [re.compile(p) for p in (
    rb'xox[abeposr]-[0-9A-Za-z-]{20,}',
    rb'xapp-[0-9]-[0-9A-Za-z-]{20,}',
    rb'eyJ[A-Za-z0-9_-]{80,}',
    rb'postgres(?:ql)?://[^\s:/@"\'`]+:[^\s/@"\'`$<{%][^\s/@"\'`]*@',
    rb'AGE-SECRET-KEY-1[0-9A-Z]{20,}',
    rb'-----BEGIN [A-Z ]*PRIVATE KEY-----',
    rb'"client_secret"\s*:\s*"[^"$<{]{8,}"',
    rb'"(?:root_token|unseal_keys_b64|unseal_keys_hex|keys_base64)"\s*:',
    rb'(?<![A-Za-z0-9_.])(?:hvs|s)\.(?=[A-Za-z0-9]*[0-9])(?=[A-Za-z0-9]*[A-Z])[A-Za-z0-9]{24,}',
    rb'(?:PGPASSWORD|CURSOR_SIGNING_KEY)=["\']?[A-Za-z0-9+/_-]{8,}',
)]

# 「名前=値」「名前: 値」の形。判定は 2 つある。
# pc07-config（secret_by_assignment）：秘密を入れない書庫なので、値の長さと先頭の文字では落とさず、
# 変数の参照とファイルのパスの形だけを除く。形だけを見るので、判定を通った秘密が残ることはある。
# pc06-data（secret_by_long_assignment）：データを残す書庫で、除いた分は書庫に残らない。6 文字以上の値だけを見る。
LONG_KEY = (rb'(?:password|passwd|passphrase|secret|token|api[_-]?key'
            rb'|(?:signing|access|private|encryption)[_-]?key)')
LONG_QUOTED = rb'(?:"(?![$<{%/])[^"\r\n]{6,}"|\'(?![$<{%/])[^\'\r\n]{6,}\')'
LONG_BARE = rb'(?![$<{%/"\'\s(\[])[^\s"\'(){}\[\];,#<>$]{6,}(?=[\s;,#"\']|\Z)'
LONG_ASSIGN_QUOTED = re.compile(rb'(?i)' + LONG_KEY + rb'["\']?[ \t]*[:=][ \t]*' + LONG_QUOTED)
LONG_ASSIGN_BARE = re.compile(rb'(?i)' + LONG_KEY + rb'["\']?[ \t]*[:=][ \t]*' + LONG_BARE)
LONG_ASSIGN_SHELL = re.compile(rb'(?i)' + LONG_KEY + rb'=' + LONG_BARE)
# key は、CURSOR_KEY・auth_key のように key で終わる名前の全部に当たる。pass・pw・session も同じで、
# bypass などの英単語で終わる名前は除く。
ASSIGN = re.compile(rb'(?i)(?P<name>password|passwd|passphrase|pwd|secret|token|cookie|credential|bearer|key|pw|session'
                    rb'|webhook(?:[_-]?url)?|auth|salt'
                    rb'|(?<!by)(?<!com)(?<!sur)(?<!tres)(?<!under)(?<!over)pass)'
                    rb'["\']?(?P<before>[ \t]*)(?P<sep>:=|=>|=(?!=)|:(?!:))(?P<after>[ \t]*)')
# 認証のヘッダー。値の前に区切りの記号が無い。
AUTHORIZATION = re.compile(rb'(?i)authorization["\']?[ \t]*[:=,][ \t]*["\']?(?:bearer|basic|token|bot|apikey)[ \t]+'
                           rb'(?=[^\s"\'`])')
# 変数と置き場所の記号。値の全体がこれ（の連なりか、この下のパス）のときだけ除く。
REFERENCE_FORMS = rb'|'.join((
    rb'\$\{[A-Za-z_]\w*(?::?\?[^}]*|:?-(?:\$\{?[A-Za-z_]\w*\}?)?)?\}',  # ${A}・${A:?理由}・${A:-$B}
    rb'\$\{#?[A-Za-z_]\w*(?:\[[^\]{}]*\])?(?:[#%/][^{}]*)?\}',          # ${#a}・${a[@]}・${a%%=*}
    rb'\$\{\{[^{}]*\}\}',
    rb'\$\(.*',                                                        # コマンドの出力
    rb'\$(?:env:)?[A-Za-z_]\w*(?:\.[A-Za-z_]\w*)*',                    # $A・$env:A・$a.Value
    rb'\$[0-9@*#?!]',
    rb'%[A-Za-z_]\w*%',                                                # Windows
    rb'%[A-Za-z](?=[/\\]|$)',                                          # systemd の %h・%d
    rb'<[^<>]*>',
    rb'\{\{?[ \t]*[A-Za-z_][\w.:!-]*[ \t]*\}?\}',                      # {name}・{{ name }}
))
REFERENCE = re.compile(rb'(?:' + REFERENCE_FORMS + rb')+(?=$|[\s;,)\]}"\'&|#`/\\])')
REFERENCE_ONLY = re.compile(rb'(?:' + REFERENCE_FORMS + rb')+')
# URL の中の認証（スキーム://利用者:値@）。
URL_CREDENTIAL = re.compile(rb'(?i)(?<![a-z0-9+.-])[a-z][a-z0-9+.-]*://[^\s:/@"\'`]*:(?P<value>[^\s/@"\'`]+)@')
# ここから 4 つは、名前と値の間に区切りの記号が無い形。
# 行の最初の語がこの名前で、値が 1 つだけの行。コメントの中は、英文で使わない名前だけを見る。
BARE_LINE = re.compile(rb'(?im)^[ \t]*(?P<comment>[#;][ \t]*)?'
                       rb'(?P<name>requirepass|masterauth|password|passwd|passphrase|secret|token)[ \t]+'
                       rb'(?P<value>"[^"\r\n]*"|\'[^\'\r\n]*\'|[^\s"\'=:]\S*)[ \t]*(?:#[^\r\n]*)?\r?$')
COMMENTED_NAMES = (b'requirepass', b'masterauth')
# netrc の 1 行の形。
NETRC_LINE = re.compile(rb'(?im)^[ \t]*(?:machine|default|login|account)[ \t][^\r\n]*?(?<![a-z0-9_-])password[ \t]+'
                        rb'(?P<value>\S+)')
# SQL の PASSWORD '値' など、行の途中の引用符のある値。
QUOTED_AFTER_NAME = re.compile(rb'(?i)(?<![a-z0-9_-])(?:requirepass|masterauth|password|passwd)[ \t]+'
                               rb'(?P<value>\'(?!\s)[^\'\r\n]+\'|"(?!\s)[^"\r\n]+")')
# `-Token 値`・`--password 値`。`>` や引用符の直後の指定も見る。次の指定や式の始まりは値にしない。
FLAG_VALUE = re.compile(rb'(?i)(?<![a-z0-9_-])--?(?P<flag>[a-z0-9_-]*?(?:password|passwd|passphrase|pwd|secret|token'
                        rb'|api[-_]?key|requirepass|webhook(?:[-_]?url)?)'
                        rb'|(?:[a-z0-9]+[-_])*(?:pass|pw|auth))[ \t]+(?:&quot;|&apos;)?'
                        rb'(?P<value>"(?!\s)[^"\r\n]*"|\'(?!\s)[^\'\r\n]*\'|<[^<>\r\n]*>'
                        rb'|[^\s"\'`<>|&;()#\\-][^\s"\'`<>|&;]*)')
# auth の値のうち、認証の方式の名前と入り切りは秘密でない。`initdb --auth=trust` など。
AUTH_METHOD = re.compile(rb'(?i)(?:trust|peer|ident|md5|scram-sha-256|password|reject|cert|gss|sspi|ldap|radius|pam|bsd'
                         rb'|basic|bearer|digest|ntlm|negotiate|any|yes|no|on|off|required|optional|enabled|disabled)'
                         rb'(?=$|[\s;,)\]}"\'#])')
# Slack の webhook の URL は、それだけで投稿できる。名前に関係なく除く。
SLACK_WEBHOOK = re.compile(rb'(?i)hooks\.slack(?:-gov)?\.com/(?:services|triggers|workflows)/[a-z0-9_]+/[a-z0-9_/-]{8,}')
# `curl -u 利用者:値` と `mysql -p値`。（コマンド名, その後ろの指定）。
# 行末の `\` で続く行はつないでから、行ごとにコマンド名の後ろだけを調べる。
CURL_USER = (re.compile(rb'(?i)\bcurl(?:\.exe)?\b'),
             re.compile(rb'(?i)(?<=[ \t"\'])(?:-[a-z]*u|--user|--proxy-user)(?:[ \t]*|=)["\']?'
                        rb'[^\s:"\'=+-][^\s:"\']*:(?P<value>[^\s"\']+)'))
# 大文字の -P はポートなので、大文字と小文字を分ける。値は -p に続けて書く。
MYSQL_PASSWORD = (re.compile(rb'\b(?:mysql|mysqldump|mysqladmin|mysqlimport|mariadb|mariadb-dump|mariadb-admin)(?:\.exe)?\b'),
                  re.compile(rb'(?<=[ \t])-p(?P<value>"[^"\r\n]+"|\'[^\'\r\n]+\'|[^\s"\'-][^\s"\']*)'))
LINE_CONTINUATION = re.compile(rb'\\\r?\n')
TRIPLE_QUOTE = re.compile(rb'[rRbBuUfF]{0,2}("""|\'\'\')')
# パスは、相対の目印か、よくある最上位のディレクトリで始まるもの。`/` で始まるだけの値は除かない。
PATH_FORM = re.compile(rb'(?:~|\.\.?)[/\\]|/(?:etc|run|var|home|srv|usr|opt|tmp|dev|proc|sys|mnt|root)/|[A-Za-z]:[/\\]')
NO_VALUE = re.compile(rb'(?i)(?:null|none|nil|true|false)(?=$|[\s;,)\]}"\'#])')
# 中身を持つ入れ物の始まり。中の名前は、それぞれで調べる。
CONTAINER = re.compile(rb'(?:\{(?=[ \t]*(?:$|["}]))|\[(?=[ \t]*(?:$|[\]{]))|\((?=[ \t]*(?:$|\))))')
YAML_BLOCK = re.compile(rb'(?:[|>][+-]?[0-9]?(?:[ \t]+#.*)?|#.*)?$')  # 値がこの行に無い形
MAPPING_LINE = re.compile(rb'(?:"[^"]*"|\'[^\']*\'|[^\s"\':#][^:#]*):(?:\s|$)')
# プログラムの `token = read_token()` のような行に反応しないように、引用符のある値だけを見る。
PROGRAM_SUFFIXES = ('.py', '.rs', '.js', '.ts', '.cjs', '.mjs')
# PowerShell は `-Token 値` を引用符なしで書くので、その形だけは引用符のない値も見る。
QUOTED_ONLY_SUFFIXES = PROGRAM_SUFFIXES + ('.ps1',)
# 台本の `key` だけの名前は、辞書や並べ替えの変数。CURSOR_KEY・auth_key のように前に語がある名前は数える。
BARE_KEY_IS_VARIABLE = QUOTED_ONLY_SUFFIXES + ('.sh',)
WORD_BEFORE = re.compile(rb'[A-Za-z0-9_-]')
# 台本の控えの接尾辞。外した名前で、台本かどうかを決める。
BACKUP_SUFFIX = re.compile(r'(?:\.(?:bak|orig|prev[0-9]*|new|pre)(?:-[a-z0-9_.-]+)?|\.[0-9a-f]{8})$')

# 中身が NixOS に残る区分。
ARCHIVED = ('include', 'verified_elsewhere')

EXPORT_DAY = re.compile(r'^\d{4}-\d{2}-\d{2}\.json$')
EXPORT_META = {
    'channels.json', 'users.json', 'groups.json', 'dms.json', 'mpims.json', 'integration_logs.json',
    'canvases.json', 'huddle_transcripts.json', 'lists.json', 'file_conversations.json', 'org_users.json',
}
DATA_SUFFIXES = ('.json', '.jsonl', '.ndjson', '.csv', '.tsv', '.sql')
# 中を判定できない圧縮・ダンプも、データとして書庫に入れる。
PACKED_SUFFIXES = ('.gz', '.tgz', '.zip', '.zst', '.xz', '.bz2', '.7z', '.tar', '.dump', '.pgdump', '.bak',
                   '.db', '.sqlite', '.sqlite3', '.parquet', '.xlsx', '.age')
# 読まないディレクトリの中で、数を知らせる形。cargo の .json に埋もれないように .json は数えない。
DATA_LIKE_SUFFIXES = ('.jsonl', '.ndjson', '.csv', '.tsv', '.sql', '.dump', '.pgdump')


def is_export_json(name):
    return bool(EXPORT_DAY.match(name)) or name in EXPORT_META


def secret_by_name(name):
    lower = name.lower()
    if any(fnmatch.fnmatchcase(lower, pattern) for pattern in ALWAYS_SECRET_NAMES):
        return True
    if lower.endswith(CODE_SUFFIXES):
        return False
    return any(fnmatch.fnmatchcase(lower, pattern) for pattern in SECRET_NAMES)


def secret_by_backup_name(name):
    """控えの接尾辞を外した名前でも判定する。接尾辞が重なっていれば、全部を外すまで。"""
    lower = name.lower()
    while True:
        if secret_by_name(lower):
            return True
        shorter = BACKUP_SUFFIX.sub('', lower)
        if shorter == lower:
            return False
        lower = shorter


def as_utf8(data):
    """BOM の付いた UTF-16（Windows のタスクの XML など）は、そのままでは判定できないので UTF-8 にする。"""
    if data[:2] in (b'\xff\xfe', b'\xfe\xff'):
        return data.decode('utf-16', 'replace').encode('utf-8', 'replace')
    return data


def secret_by_content(data):
    return any(pattern.search(data) for pattern in SECRET_CONTENT)


def is_secret_value(text, quoted):
    """値の始まりから行末までが、秘密になりうる値か。quoted のときは引用符の中身。"""
    if not text:
        return False
    if REFERENCE.match(text) or PATH_FORM.match(text):
        return False
    return quoted or not (NO_VALUE.match(text) or CONTAINER.match(text))


def split_value(rest):
    """(引用符の値か, 調べる文字列)。"""
    if rest[:1] in (b'"', b"'"):
        end = rest.find(rest[:1], 1)
        return True, rest[1:end] if end >= 0 else rest[1:]
    return False, rest


def line_at(data, start):
    end = data.find(b'\n', start)
    end = len(data) if end < 0 else end
    return data[start:end].rstrip(b'\r'), end


def next_line_value(data, position, indent):
    """YAML と JSON の、次の行に書いた値。入れ子の項目なら None。"""
    while position < len(data):
        line, end = line_at(data, position)
        stripped = line.lstrip(b' \t')
        position = end + 1
        if not stripped or stripped.startswith(b'#'):
            continue
        if len(line) - len(stripped) <= indent and not stripped.startswith((b'"', b"'")):
            return None
        if stripped.startswith(b'- '):
            stripped = stripped[2:].lstrip()
        return None if MAPPING_LINE.match(stripped) else stripped
    return None


def triple_quoted_secret(data, start):
    """3 つ重ねた引用符の値。そこから始まらなければ None。中身は行ごとに調べる。"""
    opening = TRIPLE_QUOTE.match(data, start)
    if opening is None:
        return None
    end = data.find(opening.group(1), opening.end())
    body = data[opening.end():end if end >= 0 else len(data)]
    return any(is_secret_value(line.strip(), True) for line in body.split(b'\n') if line.strip())


def values_after_commands(data):
    """コマンドの行の、認証を渡す指定の値。"""
    for line in LINE_CONTINUATION.sub(b' ', data).split(b'\n'):
        for command, option in (CURL_USER, MYSQL_PASSWORD):
            found = command.search(line)
            if found:
                for match in option.finditer(line, found.end()):
                    yield match.group('value')


def secret_without_separator(lower, data):
    """URL の中の認証と、名前と値の間に区切りの記号が無い形。"""
    for match in URL_CREDENTIAL.finditer(data):
        if not REFERENCE_ONLY.fullmatch(match.group('value')):
            return True
    found = [m for m in BARE_LINE.finditer(data)
             if not m.group('comment') or m.group('name').lower() in COMMENTED_NAMES]
    if lower.endswith(QUOTED_ONLY_SUFFIXES):
        found = [m for m in found if m.group('value')[:1] in (b'"', b"'")]
    for match in found + list(NETRC_LINE.finditer(data)) + list(QUOTED_AFTER_NAME.finditer(data)):
        quoted, value = split_value(match.group('value'))
        if is_secret_value(value, quoted):
            return True
    for match in FLAG_VALUE.finditer(data):
        quoted, value = split_value(match.group('value'))
        if match.group('flag').lower().endswith(b'auth') and AUTH_METHOD.match(value):
            continue
        if (quoted or not lower.endswith(PROGRAM_SUFFIXES)) and is_secret_value(value, quoted):
            return True
    if SLACK_WEBHOOK.search(data):
        return True
    return any(is_secret_value(split_value(value)[1], True) for value in values_after_commands(data))


def secret_by_assignment(name, data):
    lower = BACKUP_SUFFIX.sub('', name.lower())
    quoted_only = lower.endswith(QUOTED_ONLY_SUFFIXES)
    shell = lower.endswith('.sh')
    if secret_without_separator(lower, data):
        return True
    for match in AUTHORIZATION.finditer(data):
        if is_secret_value(line_at(data, match.end())[0], False):
            return True
    for match in ASSIGN.finditer(data):
        if lower.endswith(BARE_KEY_IS_VARIABLE) and data[match.start():match.start() + 3].lower() == b'key' \
                and not WORD_BEFORE.match(data[max(match.start() - 1, 0):match.start()]):
            continue
        line_start = data.rfind(b'\n', 0, match.start()) + 1
        head = data[line_start:match.start()]
        # この 2 つの値は、名前とパスだけ。値を直接書くのは SetCredential。
        if line_at(data, line_start)[0].lstrip().startswith((b'LoadCredential=', b'ImportCredential=')):
            continue
        triple = triple_quoted_secret(data, match.end())
        if triple is not None:
            if triple:
                return True
            continue
        rest, line_end = line_at(data, match.end())
        # 区切りの後の空白の後の # は、コメント。
        if match.group('sep') == b':' and not shell and YAML_BLOCK.match(rest) \
                and not (rest.startswith(b'#') and not match.group('after')):
            following = next_line_value(data, line_end + 1, len(head) - len(head.lstrip(b' \t')))
            if following is None:
                continue
            rest = following
        elif rest.startswith(b'#') and match.group('after'):
            continue
        quoted, value = split_value(rest)
        if match.group('name').lower() == b'auth' and AUTH_METHOD.match(value):
            continue
        if not quoted:
            if quoted_only:
                continue
            # シェルは、`名前=値` の形だけが代入。
            if shell and (match.group('sep') != b'=' or match.group('before') or match.group('after')):
                continue
        if is_secret_value(value, quoted):
            return True
    return False


def secret_by_long_assignment(name, data):
    lower = name.lower()
    if LONG_ASSIGN_QUOTED.search(data):
        return True
    if lower.endswith(QUOTED_ONLY_SUFFIXES):
        return False
    if lower.endswith('.sh'):
        return bool(LONG_ASSIGN_SHELL.search(data))
    return bool(LONG_ASSIGN_BARE.search(data))


def fingerprint(relative, size, mtime_ns, kind):
    value = '%s\0%d\0%d\0%s' % (relative, size, mtime_ns, kind)
    return hashlib.sha256(value.encode('utf-8', 'surrogateescape')).hexdigest()[:16]


def is_pgdata(path):
    return os.path.isfile(os.path.join(path, 'PG_VERSION')) and os.path.isdir(os.path.join(path, 'base'))


# ---------------------------------------------------------------- 走査

class Walker:
    def __init__(self, prefix, profile):
        self.prefix = prefix
        self.profile = profile
        self.seen = set()
        self.notes = {}  # 数だけを残す区分 → 件数
        self.skipped = {}  # 読まないディレクトリ → 一覧の項目
        self.unreadable = set()
        self.walked = set()
        self.exclude = frozenset()

    def note(self, key, n=1):
        self.notes[key] = self.notes.get(key, 0) + n

    def logical(self, real):
        return real[len(self.prefix):] if self.prefix else real

    def scandir(self, path):
        try:
            with os.scandir(path) as it:
                return sorted(it, key=lambda e: e.name)
        except OSError:
            self.unreadable.add(path)
            return []

    def is_data_place(self, select):
        return select == 'work' and bool(self.profile.get('data_exempt'))

    def skip(self, path, why, data_place=False):
        """中を読まないディレクトリ。ファイルは開かず、数と指紋だけを残す。"""
        if not self.profile.get('list_skipped'):
            self.note('skipped_' + why)
            return
        if path in self.skipped:
            return
        self.note('skipped_' + why)
        entry = {'p': self.logical(path), 'why': why, 'files': 0, 'bytes': 0, 'data_like': 0,
                 'unreadable': 0, 'fps': []}
        if data_place:
            entry['d'] = 1
        stack = [path]
        while stack:
            current = stack.pop()
            try:
                with os.scandir(current) as it:
                    children = list(it)
            except OSError:
                entry['unreadable'] += 1
                continue
            for child in children:
                if child.is_dir(follow_symlinks=False):
                    stack.append(child.path)
                    continue
                try:
                    st = child.stat(follow_symlinks=False)
                except OSError:
                    entry['unreadable'] += 1
                    continue
                link = stat.S_ISLNK(st.st_mode)
                entry['files'] += 1
                entry['bytes'] += 0 if link else st.st_size
                lower = child.name.lower()
                if lower.endswith(DATA_LIKE_SUFFIXES) or EXPORT_DAY.match(child.name):
                    entry['data_like'] += 1
                entry['fps'].append(fingerprint(os.path.relpath(child.path, path), 0 if link else st.st_size,
                                                st.st_mtime_ns, 'l' if link else 'f'))
        entry['fps'].sort()
        self.skipped[path] = entry

    def skip_reason(self, name, path, skip_dirs, select):
        if self.logical(path) in self.profile.get('exclude_dirs', ()):
            self.note('kept_dir')
            return True
        # 秘密が入る場所。中の名前も調べない。
        if self.logical(path) in self.profile.get('closed_dirs', ()):
            self.note('closed_secret_dir')
            return True
        data_place = self.is_data_place(select)
        if name in BUILD_DIRS and not data_place:
            self.skip(path, 'build_dir')
        elif name in skip_dirs:
            self.skip(path, 'work_dir', data_place)
        elif is_pgdata(path):
            self.skip(path, 'pgdata_dir', data_place)
        else:
            return False
        return True

    def walk(self, directory, select, skip_dirs):
        """(実パス, 秘密のディレクトリの中か, select) を返す。"""
        stack = [(directory, False)]
        while stack:
            current, in_secret = stack.pop()
            self.walked.add(current)
            for entry in self.scandir(current):
                if entry.is_dir(follow_symlinks=False):
                    if not self.skip_reason(entry.name, entry.path, skip_dirs, select):
                        stack.append((entry.path, in_secret or entry.name in SECRET_DIRS))
                else:
                    yield entry.path, in_secret, select

    def candidates(self, roots):
        for root in roots:
            pattern = self.prefix + root['base']
            bases = sorted(glob.glob(pattern)) if '*' in root['base'] else [pattern]
            if not any(os.path.isdir(b) for b in bases):
                self.note('missing_root')
                continue
            select = root.get('select', 'work')
            skip_dirs = set(root.get('skip_dirs', ()))
            for base in bases:
                if not os.path.isdir(base):
                    continue
                if root.get('names') is None and 'not_names' not in root and 'files' not in root:
                    self.walked.add(base)
                base_secret = os.path.basename(base) in SECRET_DIRS
                if 'files' in root:
                    for name in root['files']:
                        path = os.path.join(base, name)
                        if os.path.lexists(path):
                            yield path, base_secret, select
                    continue
                for entry in self.scandir(base):
                    names = root.get('names')
                    if names is not None and not any(fnmatch.fnmatchcase(entry.name, p) for p in names):
                        continue
                    if entry.name in root.get('not_names', ()):
                        continue
                    is_dir = entry.is_dir(follow_symlinks=False)
                    if 'child' in root:
                        if is_dir:
                            for child in self.scandir(entry.path):
                                if any(fnmatch.fnmatchcase(child.name, p) for p in root['child']) \
                                        and not child.is_dir(follow_symlinks=False):
                                    yield child.path, False, select
                    elif 'files_in_match' in root:
                        if is_dir:
                            for name in root['files_in_match']:
                                path = os.path.join(entry.path, name)
                                if os.path.lexists(path):
                                    yield path, False, select
                    elif is_dir:
                        if not self.skip_reason(entry.name, entry.path, skip_dirs, select):
                            for path, in_secret, sel in self.walk(entry.path, select, skip_dirs):
                                yield path, in_secret or base_secret or entry.name in SECRET_DIRS, sel
                    else:
                        yield entry.path, base_secret, select

    def archived(self, final, statuses):
        """参照先の中身が、全部、書庫か NixOS の写しにあるか。statuses は {実パス: 区分}。"""
        if final in statuses:
            return statuses[final] in ARCHIVED
        if final not in self.walked:
            return False
        below = final + os.sep
        if any(p == final or p.startswith(below) for p in list(self.skipped) + list(self.unreadable)):
            return False
        return all(status in ARCHIVED for p, status in statuses.items() if p.startswith(below))

    def outside_target(self, path, data_place, statuses):
        """symlink の参照先が、消す側の場所にあって書庫の範囲の外なら、その論理パスを返す。

        データの置き場からのリンクは、参照先の中身が書庫に入らなければ数える。
        """
        raw = os.readlink(path)
        joined = self.prefix + raw if os.path.isabs(raw) else os.path.join(os.path.dirname(path), raw)
        final = os.path.realpath(joined)
        if not os.path.lexists(final):
            return None
        if not data_place and (final in self.seen or final in self.walked):
            return None
        target = self.logical(final) if final.startswith(self.prefix) else final
        if not any((target + '/').startswith(area) for area in self.profile.get('link_areas', ())):
            return None
        if any(target == k or target.startswith(k + '/') for k in self.profile.get('kept_targets', ())):
            return None
        if data_place and self.archived(final, statuses):
            return None
        return target


def examine(walker, path, in_secret, select, mode, skip):
    """1 ファイルの区分を決める。戻り値は (一覧の項目, 書庫に入れる内容。入れないときは None)。"""
    logical = walker.logical(path)
    name = os.path.basename(path)
    lower = name.lower()
    try:
        st = os.lstat(path)
    except OSError:
        return {'p': logical, 's': 'unreadable', 'n': 0}, None
    item = {'p': logical, 't': 'f', 'n': st.st_size, 'm': '%o' % stat.S_IMODE(st.st_mode), 'mn': st.st_mtime_ns}
    # キーの名前を確かめて外したもの。開かない。
    if logical in walker.exclude:
        item['s'] = 'excluded_by_review'
        return item, None
    export_dirs = walker.profile.get('export_dirs')
    originals = walker.profile.get('originals_dir')
    exported = bool(export_dirs and is_export_json(name) and export_dirs.match(logical)) \
        or bool(originals and logical.startswith(originals))
    # 控えの名前の判定は pc07-config だけ。データの書庫の区分は変えない。
    by_name = secret_by_backup_name if walker.profile.get('every_value') else secret_by_name
    if stat.S_ISLNK(st.st_mode):
        item.update(t='l', n=0, l=os.readlink(path))
        item['s'] = 'excluded_secret_name' if (in_secret or (not exported and by_name(name))) else 'include'
        return item, None
    if not stat.S_ISREG(st.st_mode):
        item['s'] = 'special'
        return item, None
    if in_secret:
        item['s'] = 'excluded_secret_dir'
        return item, None
    if not exported and by_name(name):
        item['s'] = 'excluded_secret_name'
        return item, None
    data_file = lower.endswith(DATA_SUFFIXES) or lower.endswith(PACKED_SUFFIXES)
    if select == 'data' and not data_file:
        item['s'] = 'skipped_not_data'
        return item, None
    if mode == 'list':
        item['s'] = 'include'
        return item, None
    try:
        with open(path, 'rb') as fh:
            data = fh.read()
        after = os.lstat(path)
    except OSError:
        item['s'] = 'unreadable'
        return item, None
    if after.st_size != st.st_size or after.st_mtime_ns != st.st_mtime_ns or len(data) != st.st_size:
        item['s'] = 'changed_while_reading'
        return item, None
    digest = hashlib.sha256(data).hexdigest()
    # 空のファイルは、どこかに同じ内容があっても写しとみなさない。
    if data and digest in skip:
        item.update(s='verified_elsewhere', h=digest)
        return item, None
    if data[:4] == b'\x7fELF':
        item['s'] = 'excluded_binary'
        return item, None
    # エクスポートの置き場の JSON はメッセージの本文なので、内容の判定をしない。
    if not exported:
        every_value = walker.profile.get('every_value')
        text = as_utf8(data) if every_value else data
        if secret_by_content(text):
            item['s'] = 'excluded_secret_content'
            return item, None
        assigned = secret_by_assignment if every_value else secret_by_long_assignment
        if not (walker.profile.get('data_exempt') and data_file) and assigned(name, text):
            item['s'] = 'excluded_secret_assignment'
            return item, None
    item.update(s='include', h=digest)
    item['mtime'] = int(st.st_mtime)
    return item, data


def summarize(items, notes):
    totals = {}
    for item in items:
        count, size = totals.get(item['s'], (0, 0))
        totals[item['s']] = (count + 1, size + item.get('n', 0))
    for key, (count, size) in sorted(totals.items()):
        print('CNT|%s|%d|%d' % (key, count, size), file=sys.stderr)
    for key, count in sorted(notes.items()):
        print('NOTE|%s|%d' % (key, count), file=sys.stderr)


def main(config):
    profile = PROFILES.get(config.get('profile'))
    mode = config.get('mode')
    if profile is None or mode not in ('list', 'pack', 'hash'):
        print('ERR|bad_config', file=sys.stderr)
        return 2
    prefix = os.environ.get('K22_ARCHIVE_PREFIX', '')
    # ホスト名の置き換えは試験だけ。PREFIX が無ければ読まない。
    host = (os.environ.get('K22_ARCHIVE_HOSTNAME') if prefix else None) or socket.gethostname()
    if host.upper() != profile['host']:
        print('ERR|host_mismatch', file=sys.stderr)
        return 3
    skip = frozenset(config.get('skip_sha256') or ())
    walker = Walker(prefix, profile)
    # データの書庫では、この指定でデータを落とせないようにする。
    if profile.get('every_value'):
        walker.exclude = frozenset(config.get('exclude') or ())
    items, links, statuses = [], [], {}
    archive = tarfile.open(fileobj=sys.stdout.buffer, mode='w|gz', format=tarfile.PAX_FORMAT) \
        if mode == 'pack' else None
    for path, in_secret, select in walker.candidates(profile['roots']):
        if path in walker.seen:
            continue
        walker.seen.add(path)
        item, data = examine(walker, path, in_secret, select, mode, skip)
        # データの置き場で除いたものは、呼び出し元が別に数える。
        if walker.is_data_place(select):
            item['d'] = 1
        items.append(item)
        statuses[path] = item['s']
        if item.get('t') == 'l':
            links.append((path, item))
        if archive is None or item['s'] != 'include':
            continue
        info = tarfile.TarInfo(item['p'].lstrip('/'))
        if item['t'] == 'l':
            info.type = tarfile.SYMTYPE
            info.linkname = item['l']
            archive.addfile(info)
        else:
            info.size = len(data)
            info.mode = int(item['m'], 8)
            info.mtime = item['mtime']
            archive.addfile(info, io.BytesIO(data))
    # 全部を歩いた後で、範囲の外を指すリンクを調べる。
    for path, item in links:
        target = walker.outside_target(path, bool(item.get('d')), statuses)
        if target is not None:
            item['outside'] = target
            walker.note('link_outside_scope')
    for path in sorted(walker.unreadable):
        items.append({'p': walker.logical(path), 't': 'd', 's': 'unreadable', 'n': 0})
    manifest = {'schema': 'k22-file-archive/2', 'profile': config['profile'], 'items': items,
                'skipped': [walker.skipped[k] for k in sorted(walker.skipped)], 'notes': walker.notes}
    payload = json.dumps(manifest, ensure_ascii=True, sort_keys=True).encode()
    if archive is not None:
        info = tarfile.TarInfo(MANIFEST_NAME)
        info.size = len(payload)
        info.mode = 0o600
        archive.addfile(info, io.BytesIO(payload))
        archive.close()
    else:
        sys.stdout.buffer.write(payload)
    sys.stdout.buffer.flush()
    summarize(items, walker.notes)
    print('DONE|%d' % len(items), file=sys.stderr)
    return 0


if __name__ == '__main__':
    sys.exit(main(globals().get('CONFIG') or {}))
