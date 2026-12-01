#!/usr/bin/env python3
"""新しく参加した収集対象チャンネル（公開・非公開）を、承認なしで収集対象へ登録する。

timer が定期的に実行する（周期は導入時に決める。既定の案は10分）。標準ライブラリのみ。
既存の部品を、パスを指定して読み込む（判定・Slack 読み取り・所有者 psql・生成ツール）。

流れ:
  1. 読み取り: conversations.list（公開と非公開、アーカイブ除外）と、登録済み ID（DB の SELECT）を比べる。
     判定は detect_new_channels.classify（参加済み・未登録・未アーカイブ・共有なし・一般以外）。
  2. 候補が無ければ終了する。--dry-run は事実確認まで行い、件数だけ出して終了する（DB・収集には触れない）。
  3. 前回の登録から MIN_INTERVAL_SECONDS 未満なら終了する（候補は次回に持ち越す）。
  4. 事実確認（conversations.info。読み取りのみ、3秒間隔）。異常な候補は今回の登録から外す（次回も確認する）。
  5. 生成（オフライン）: 対応証跡の割当（allocate）と新しい計画・窓・設定（forward）。
  6. 収集を止める（特権）→ 予定表の書き出し → forward → 所有者 dry-run（ROLLBACK）
     → 退避（DB の6表を全列で CSV。所有者の接続で行う。収集の接続は列・表の権限が足りない）
     → 所有者 apply（COMMIT）→ 計画・窓・drop-in の配置と収集の起動（特権）→ 事後確認
     → directory と membership の設定を配置して再起動（user。利用者を分けた配置では特権）→ 世代の保存。
失敗時:
  - 止めた後・apply より前: DB は変えず、止めた収集を起動する（aborted_restarted）。
  - apply の後: backward で DB を戻し、追加した drop-in を外して収集を起動する（rolled_back）。
    戻せなければ needs_operator で止める。収集は止めたままにする。

対応証跡（mapping_evidence_hash）は evidence_hash の式で自動的に作る（所有者の確認は未済。docs 参照）。
秘密・チャンネル名・ID・本文は出力・記録しない（件数・区分・時刻・SHA の接頭辞のみ）。

使い方:
  python3 -I -B auto_register_new_channels.py init --manifest <json>   # 初回だけ。現行の配置を世代0として記録する
  python3 -I -B auto_register_new_channels.py run --dry-run            # 読み取りと事実確認まで（DB・収集は変えない）
  python3 -I -B auto_register_new_channels.py run                      # 本番経路（導入後のみ。timer が実行する）
試験専用の引数（--env, --slack-api, --owner-psql, --reader-psql, --priv）は timer では指定しない。
"""

import argparse
import datetime as dt
import fcntl
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

HERE = Path(__file__).resolve().parent


def _load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


ADMISSION = _load('admission_auto_renew', HERE / 'admission_auto_renew.py')
DETECT = _load('detect_new_channels', HERE / 'detect_new_channels.py')
TG = _load('generate_target_addition_migration', HERE / 'generate_target_addition_migration.py')
gpm = TG.gpm
planlib = TG.planlib
owner = TG.owner
TG_PATH = str(HERE / 'generate_target_addition_migration.py')

# ---- 固定値 ----------------------------------------------------------------------------------
# 利用者の常設の承認（原文）。対応証跡の式に SHA-256 として入れる。
STANDING_APPROVAL = ('承認していいですし、botの正体はこの後も来るのでいちいち私に承認を求めないで'
                     '新しいチャネルは認識したらすぐに取得をするようにと言ったよね')
EVIDENCE_TAG = 'auto-register-v1'
BASE_DIR = '~/auto-register'
ENV_PATH = ADMISSION.ENV_PATH
OWNER_PSQL = ADMISSION.OWNER_PSQL
SLACK_API = ADMISSION.SLACK_API
COLLECTOR_UNIT = 'slacklogger-k22-public-collector.service'
DIRECTORY_UNIT = 'slacklogger-team-directory.service'
MEMBERSHIP_UNIT = 'slacklogger-team-membership.service'
UNIT_BY_KIND = {'directory': DIRECTORY_UNIT, 'membership': MEMBERSHIP_UNIT}
# 特権は固定の補助だけ（deploy/linux/auto-register/auto-register-priv.py）。引数の検査は補助の中で行う。
PRIV_HELPER = '/usr/local/libexec/slacklogger/auto-register-priv'
PRIV = ['sudo', '-n', PRIV_HELPER]
COLLECTOR_DROPIN_DIR = '/etc/systemd/system/slacklogger-k22-public-collector.service.d'
# 利用者を分けた配置の目印（docs/ops/os-users.md）。あると、directory・membership は system unit で、
# サービスの置き場への写し・drop-in・再起動は補助が行う。この道具が書く置き場は、slackdev の写しになる。
LAYOUT_PATH = '/etc/slacklogger/auto-register.json'
SYSTEMD_DIR = '/etc/systemd/system'
SERVICE_ROOT = '/var/lib/slacklogger'
# 状態の部品の名前と、補助の KIND の対応
COPY_KINDS = (('plan', 'collector-plan'), ('windows', 'collector-windows'),
              ('directory', 'directory'), ('membership', 'membership'))
PRIV_INPUT_NAME = os.path.join('run', 'dropin.tmp')
MIN_INTERVAL_SECONDS = 3600
PACE_SECONDS = 3.0
MAX_BATCH = 32
FRESH_DAYS = 6
# 既存の追加（10-24 / 11-05）と同じ窓。起点は 2026-09-20 16:00 JST（観測の起点）。
WINDOW_BOOTSTRAP = '1710918000.000000'
WINDOW_OBSERVATION = '1789887600.000000'
DROPIN_NAME = '60-auto-gen-%04d.conf'
COLLECTOR_TOKENS = ('PLAN_PATH', 'PLAN_SHA256', 'WINDOWS_PATH', 'WINDOWS_SHA256')
SETTINGS_TOKENS = ('SETTINGS_PATH', 'SETTINGS_SHA256')
BACKUP_TABLES = ('public_collection_target_admissions', 'collection_targets', 'channels',
                 'workspace_directory_targets', 'public_collector_schedule', 'private_channel_policies')
# 退避の SQL（表名は上の固定の組だけ。値は含まない）。出力先は cwd（退避先）の相対名。
BACKUP_SQL_NAME = 'backup-%s.sql'
BACKUP_COPY_SQL = "\\copy (SELECT * FROM %s) TO '%s.csv' WITH (FORMAT csv, HEADER true)\n"
EXIT_OK = 0
EXIT_FAILED = 1
PLACEHOLDER = re.compile(r'\{([A-Z0-9_]+)\}')
REGISTERED_SQL = ("SELECT channel_kind || '|' || slack_channel_id"
                  " FROM public_collection_target_admissions ORDER BY 1;\n")
SUMMARY_SQL = (
    "BEGIN READ ONLY;\n"
    "SELECT 'S|' || (SELECT count(*) FROM public_collection_target_admissions) || '|' || "
    "(SELECT count(*) FROM collection_targets WHERE workspace_id = '__WS__' AND enabled) || '|' || "
    "COALESCE((SELECT schedule_sha256 FROM public_collector_schedule WHERE workspace_id = '__WS__'), '');\n"
    "COMMIT;\n")
EXPORT_SQL = (
    "SELECT json_build_object('schedule_sha256', schedule_sha256, 'source_team_id', source_team_id,"
    " 'state_json', state_json, 'state_md5', md5(state_json::text))::text"
    " FROM public_collector_schedule WHERE workspace_id = '__WS__';\n")


class Stop(Exception):
    """想定内の中止。code は短い区分名、fields は件数や終了コードだけを入れる。"""

    def __init__(self, code, **fields):
        super().__init__(code)
        self.code = code
        self.fields = fields


# ---- 小さな部品 ------------------------------------------------------------------------------

def utc_now():
    return dt.datetime.now(dt.timezone.utc).replace(microsecond=0)


def fmt_utc(ts):
    return ts.strftime('%Y-%m-%dT%H:%M:%SZ')


def parse_utc(text):
    try:
        return dt.datetime.strptime(text, '%Y-%m-%dT%H:%M:%SZ').replace(tzinfo=dt.timezone.utc)
    except (TypeError, ValueError):
        raise Stop('time_invalid')


def slack_ts(now):
    return '%d.000000' % int(now.timestamp())


def sha_bytes(data):
    return hashlib.sha256(data).hexdigest()


def sha_file(path):
    with open(path, 'rb') as handle:
        return sha_bytes(handle.read())


def read_file(path):
    with open(path, 'rb') as handle:
        return handle.read()


def ensure_private_dir(path):
    os.makedirs(path, mode=0o700, exist_ok=True)
    os.chmod(path, 0o700)


def write_private(path, data):
    tmp = str(path) + '.tmp'
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, 'wb') as handle:
        handle.write(data)
    os.replace(tmp, str(path))


def json_bytes(doc):
    return (json.dumps(doc, sort_keys=True, ensure_ascii=False, indent=2) + '\n').encode('utf-8')


def evidence_hash(slack_id, kind):
    """対応証跡（mapping_evidence_hash）。承認文の SHA-256、区分、ID から作る自動の式（所有者の確認は未済）。"""
    approval = sha_bytes(STANDING_APPROVAL.encode('utf-8'))
    text = '\n'.join([EVIDENCE_TAG, 'no_historical_mapping', kind, approval, slack_id])
    return sha_bytes(text.encode('utf-8'))


def window_for_additions():
    return {'bootstrap_start': WINDOW_BOOTSTRAP, 'observation_start': WINDOW_OBSERVATION,
            'backfill': {'oldest': WINDOW_BOOTSTRAP, 'latest': WINDOW_OBSERVATION}}


def render(template, values):
    """テンプレートの {NAME} を値で置き換える。各名前はちょうど1回だけ現れること（でなければ中止）。"""
    found = PLACEHOLDER.findall(template)
    if sorted(found) != sorted(values) or len(set(found)) != len(found):
        raise Stop('template_placeholders')
    text = template
    for name, value in values.items():
        if not isinstance(value, str) or not value or re.search(r'[\s"\'\\{}]', value):
            raise Stop('template_value_invalid')
        text = text.replace('{%s}' % name, value)
    return text


def additions_input(pairs):
    return {'channels': [{'slack_channel_id': sid, 'channel_kind': kind,
                          'mapping_evidence_hash': evidence_hash(sid, kind)} for sid, kind in pairs]}


def additions_metadata(pairs, rows):
    channels = []
    for sid, kind in pairs:
        row = rows[sid]
        channels.append({'id': sid, 'name': str(row.get('name') or ''), 'kind': kind,
                         'archived': False, 'shared': False, 'bot_member': True})
    return {'version': 1, 'channels': sorted(channels, key=lambda entry: entry['id'])}


def facts_doc(plan_sha, checked, slack_ids):
    return {'version': 1, 'collection_plan_sha256': plan_sha, 'checked_at': fmt_utc(checked),
            'fresh_until': fmt_utc(checked + dt.timedelta(days=FRESH_DAYS)),
            'channels': {sid: {'ordinary_public': True, 'collector_member': True} for sid in sorted(slack_ids)}}


def tool_argv(mode, pairs):
    argv = [sys.executable, '-I', '-B', TG_PATH, mode]
    for name, value in pairs:
        argv += ['--' + name, str(value)]
    return argv


def priv_generation(dest):
    """補助へ渡す世代番号（4桁）。配置先が収集の drop-in の固定の場所・名前でなければ止める。"""
    match = re.fullmatch(r'60-auto-gen-([0-9]{4})\.conf', os.path.basename(dest))
    if match is None or match.group(1) == '0000' or os.path.dirname(dest) != COLLECTOR_DROPIN_DIR:
        raise Stop('dropin_dest_unexpected')
    return match.group(1)


def settings_generation(kind, dest):
    """利用者を分けた配置の directory・membership の drop-in の世代番号。置き場と名前が固定の形でなければ止める。"""
    match = re.fullmatch(r'60-auto-gen-([0-9]{4})\.conf', os.path.basename(dest))
    directory = os.path.join(SYSTEMD_DIR, UNIT_BY_KIND[kind] + '.d')
    if match is None or match.group(1) == '0000' or os.path.dirname(dest) != directory:
        raise Stop('dropin_dest_unexpected')
    return match.group(1)


def throttled(state, now):
    """前回の適用または試行（失敗を含む）から MIN_INTERVAL_SECONDS 未満か。失敗が続いても収集を止める頻度を抑える。"""
    for key in ('last_apply_utc', 'last_attempt_utc'):
        last = state.get(key)
        if last and (now - parse_utc(last)).total_seconds() < MIN_INTERVAL_SECONDS:
            return True
    return False


# ---- 状態（世代）-----------------------------------------------------------------------------

def load_state(base):
    path = base / 'state' / 'state.json'
    if not path.exists():
        raise Stop('not_initialized')
    state = json.loads(read_file(path).decode('utf-8'))
    if state.get('version') != 1:
        raise Stop('state_version')
    return state


def save_state(base, state):
    write_private(base / 'state' / 'state.json', json_bytes(state))


def gen_dir(base, gen):
    return base / 'gen' / ('%04d' % gen)


def check_pins(base, state):
    """配置済みの計画・窓・設定が、状態に記録した SHA-256 のままか確かめる（違えば変更しない）。"""
    current = gen_dir(base, state['generation'])
    for name, path_key, file_name in (('plan', 'path', 'plan.json'), ('windows', 'path', 'windows.json'),
                                      ('directory', 'path', 'directory.json'),
                                      ('membership', 'path', 'membership.json')):
        if sha_file(current / file_name) != state[name]['sha256']:
            raise Stop('generation_copy_mismatch', part=name)
        if sha_file_or_none(state[name][path_key]) != state[name]['sha256']:
            raise Stop('live_pin_mismatch', part=name)


def sha_file_or_none(path):
    return sha_file(path) if os.path.exists(path) else None


# ---- 初回の登録（世代0） -----------------------------------------------------------------------

def init_baseline(base, manifest_path):
    if (base / 'state' / 'state.json').exists():
        raise Stop('already_initialized')
    manifest = json.loads(read_file(manifest_path).decode('utf-8'))
    now_micros = gpm.parse_ts_micros(slack_ts(utc_now()))
    parts = {}
    for key in ('plan', 'windows', 'metadata', 'directory', 'membership'):
        entry = manifest[key]
        data = read_file(entry['path'])
        if sha_bytes(data) != entry['sha256']:
            raise Stop('baseline_sha_mismatch', part=key)
        parts[key] = data
    plan = owner.parse_json(parts['plan'])
    planlib.validate_plan_document(plan)
    plan_sha = sha_bytes(parts['plan'])
    windows = owner.parse_json(parts['windows'])
    planlib.validate_windows_document(windows, plan, plan_sha, now_micros)
    kinds = {t['slack_channel_id']: TG.target_kind(t) for t in plan['targets']}
    meta = owner.parse_json(parts['metadata'])
    if type(meta) is not dict or type(meta.get('channels')) is not list:
        raise Stop('metadata_shape')
    meta_kinds = {e['id']: e.get('kind') for e in meta['channels'] if isinstance(e, dict)}
    if meta_kinds != kinds:
        raise Stop('metadata_plan_mismatch')
    old_ids = {t['channel_id'] for t in plan['targets']}
    TG.extend_settings(parts['directory'], 'targets', plan, {}, old_ids, 'directory')
    TG.extend_settings(parts['membership'], 'directory_scopes', plan, {}, old_ids, 'membership')
    templates = {}
    for key, token_names in (('collector_template', COLLECTOR_TOKENS), ('directory_template', SETTINGS_TOKENS),
                             ('membership_template', SETTINGS_TOKENS)):
        text = read_file(manifest[key]).decode('utf-8')
        render(text, {name: 'x' for name in token_names})
        templates[key] = text.encode('utf-8')
    gdir = gen_dir(base, 0)
    ensure_private_dir(gdir)
    write_private(gdir / 'plan.json', parts['plan'])
    write_private(gdir / 'windows.json', parts['windows'])
    write_private(gdir / 'metadata.json', parts['metadata'])
    write_private(gdir / 'directory.json', parts['directory'])
    write_private(gdir / 'membership.json', parts['membership'])
    templates_dir = base / 'templates'
    ensure_private_dir(templates_dir)
    live = {'collector_dropin_dir': manifest['collector_dropin_dir'],
            'directory_dropin_dir': manifest['directory_dropin_dir'],
            'membership_dropin_dir': manifest['membership_dropin_dir']}
    for key, data in templates.items():
        write_private(templates_dir / (key + '.tmpl'), data)
        live[key] = str(templates_dir / (key + '.tmpl'))
    state = {
        'version': 1, 'generation': 0,
        'plan': {'path': manifest['plan']['path'], 'sha256': sha_bytes(parts['plan']),
                 'targets': len(plan['targets'])},
        'windows': {'path': manifest['windows']['path'], 'sha256': sha_bytes(parts['windows'])},
        'metadata': {'sha256': sha_bytes(parts['metadata'])},
        'directory': {'path': manifest['directory']['path'], 'sha256': sha_bytes(parts['directory'])},
        'membership': {'path': manifest['membership']['path'], 'sha256': sha_bytes(parts['membership'])},
        'identity': gpm.schedule_identity(plan, windows),
        'workspace_id': plan['workspace_id'], 'slack_team_id': plan['slack_team_id'],
        'live': live, 'last_apply_utc': None,
    }
    save_state(base, state)
    return {'targets': len(plan['targets'])}


# ---- Slack・DB・特権操作（本番の実装）---------------------------------------------------------

class RealEnv:
    """外部との接続。秘密（トークン・接続文字列）は出力・例外文に含めない。"""

    def __init__(self, base, env_path, api, owner_cmd):
        self.base = base
        self.env_path = os.path.expanduser(env_path)
        self.api = api
        self.owner_cmd = os.path.expanduser(owner_cmd)
        self._db = None
        self._token = None
        self.system = os.path.exists(LAYOUT_PATH)

    def _database(self):
        if self._db is None:
            try:
                url = ADMISSION.env_value(self.env_path, 'DATABASE_URL')
            except OSError:
                raise Stop('env_file_unavailable')
            if not url:
                raise Stop('database_url_missing')
            self._db = ADMISSION.Db([ADMISSION.READER_PSQL_BIN, url], [self.owner_cmd])
        return self._db

    def _slack_token(self):
        if self._token is None:
            try:
                self._token = ADMISSION.slack_token(self.env_path)
            except OSError:
                raise Stop('env_file_unavailable')
            except ADMISSION.Stop as exc:
                raise Stop(exc.code, **exc.fields)
        return self._token

    def _get(self, method, params):
        url = self.api.rstrip('/') + '/' + method + '?' + urllib.parse.urlencode(params)
        errors = 0
        for _ in range(12):
            req = urllib.request.Request(url, headers={'Authorization': 'Bearer ' + self._slack_token()})
            try:
                with urllib.request.urlopen(req, timeout=ADMISSION.CHECK_TIMEOUT) as resp:
                    status, body, headers = resp.status, resp.read(), resp.headers
            except urllib.error.HTTPError as exc:
                status, body, headers = exc.code, exc.read(), exc.headers
            except Exception:  # 通信エラー。内容は記録しない
                errors += 1
                if errors >= 4:
                    raise Stop('slack_unavailable')
                time.sleep(5 * errors)
                continue
            if status == 429:
                try:
                    wait = int(headers.get('Retry-After') or 10)
                except ValueError:
                    wait = 10
                time.sleep(min(wait, 120) + 1)
                continue
            if status >= 500:
                errors += 1
                if errors >= 4:
                    raise Stop('slack_unavailable')
                time.sleep(5 * errors)
                continue
            try:
                doc = json.loads(body)
            except ValueError:
                raise Stop('slack_bad_json')
            if not isinstance(doc, dict) or doc.get('ok') is not True:
                raise Stop('slack_not_ok')
            return doc
        raise Stop('slack_retry_exhausted')

    def slack_list(self):
        rows, cursor = [], ''
        for _ in range(50):
            params = {'types': 'public_channel,private_channel', 'exclude_archived': 'true', 'limit': '200'}
            if cursor:
                params['cursor'] = cursor
            doc = self._get('conversations.list', params)
            channels = doc.get('channels')
            if type(channels) is not list:
                raise Stop('slack_list_shape')
            rows += [c for c in channels if isinstance(c, dict)]
            cursor = (doc.get('response_metadata') or {}).get('next_cursor') or ''
            if not cursor:
                return rows
            time.sleep(PACE_SECONDS)
        raise Stop('slack_list_too_many_pages')

    def slack_info(self, slack_id, kind, team):
        """事実確認。戻り値は判定の区分名（ok など）だけ。"""
        try:
            status, body, _ = ADMISSION.fetch_info(self.api, self._slack_token(), slack_id)
        except ADMISSION.Stop as exc:
            raise Stop(exc.code, **exc.fields)
        if body is None:
            return 'no_response'
        try:
            doc = json.loads(body)
        except ValueError:
            return 'bad_json'
        return ADMISSION.judge(doc, slack_id, kind, team)

    def _read(self, sql):
        try:
            return self._database().read(sql)
        except ADMISSION.Stop as exc:
            raise Stop(exc.code, **exc.fields)

    def db_registered(self):
        pairs = []
        for line in self._read(REGISTERED_SQL).splitlines():
            if not line.strip():
                continue
            parts = line.split('|')
            if len(parts) != 2:
                raise Stop('registered_output_invalid')
            pairs.append((parts[0], parts[1]))
        return pairs

    def db_summary(self, workspace_id):
        text = self._read(SUMMARY_SQL.replace('__WS__', workspace_id))
        summary = None
        for line in text.splitlines():
            parts = line.split('|')
            if parts and parts[0] == 'S':
                if len(parts) != 4 or summary is not None:
                    raise Stop('summary_output_invalid')
                summary = {'rows': int(parts[1]), 'enabled': int(parts[2]), 'identity': parts[3]}
        if summary is None:
            raise Stop('summary_missing')
        return summary

    def db_export(self, workspace_id):
        return self._read(EXPORT_SQL.replace('__WS__', workspace_id)).strip().encode('utf-8')

    def db_backup(self, dest):
        """DB の6表を全列で CSV に退避する。所有者の接続で行う（収集の接続は表・列の権限が足りず、SELECT * が拒否される）。

        所有者 dry-run・apply と同じ経路（owner_sql）で、退避先を cwd にして、表ごとの SQL ファイル（\\copy ... TO
        の1行）を実行する。\\copy は psql が書き出すので、CSV は実行した利用者の権限（0700 の退避先の中）に作られる。
        """
        ensure_private_dir(dest)
        for table in BACKUP_TABLES:
            name = BACKUP_SQL_NAME % table
            write_private(dest / name, (BACKUP_COPY_SQL % (table, table)).encode('utf-8'))
            try:
                rc = self.owner_sql(name, dest, dest / (table + '-out.txt'), dest / (table + '-err.txt'))
            except Stop:
                raise Stop('backup_unavailable')
            if rc != 0:
                raise Stop('backup_failed', rc=rc)
            csv_path = dest / (table + '.csv')
            if not csv_path.is_file():
                raise Stop('backup_output_missing')
            os.chmod(csv_path, 0o600)

    def owner_sql(self, name, cwd, out_path, err_path):
        try:
            return self._database().owner_file(name, str(cwd), str(out_path), str(err_path))
        except ADMISSION.Stop as exc:
            raise Stop(exc.code, **exc.fields)

    def tool(self, argv, err_path):
        with ADMISSION.open_private(str(err_path)) as err:
            try:
                proc = subprocess.run(argv, stdout=subprocess.PIPE, stderr=err, timeout=900)
            except (OSError, subprocess.SubprocessError):
                return 127, b''
        return proc.returncode, proc.stdout

    def svc(self, argv):
        try:
            return subprocess.run(argv, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                  timeout=900).returncode
        except (OSError, subprocess.SubprocessError):
            return 127

    def active(self, unit, user=False):
        argv = ['systemctl'] + (['--user'] if user else []) + ['is-active', '--quiet', unit]
        try:
            return subprocess.run(argv, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                  timeout=60).returncode == 0
        except (OSError, subprocess.SubprocessError):
            return False

    def dropin_write(self, dest, text, priv):
        data = text.encode('utf-8')
        if priv:
            # 補助が固定の入力（run/dropin.tmp）を読み、雛形と完全一致するかを検査してから置く。daemon-reload も補助が行う。
            gen = priv_generation(dest)
            tmp = self.base / PRIV_INPUT_NAME
            write_private(tmp, data)
            try:
                if self.svc(PRIV + ['dropin-install', gen, str(tmp)]) != 0:
                    raise Stop('dropin_install_failed')
            finally:
                if os.path.lexists(tmp):
                    os.remove(tmp)
        else:
            os.makedirs(os.path.dirname(dest), mode=0o700, exist_ok=True)
            tmp = dest + '.tmp'
            fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o644)
            with os.fdopen(fd, 'wb') as handle:
                handle.write(data)
            os.replace(tmp, dest)

    def dropin_remove(self, dest, priv):
        if priv:
            if self.svc(PRIV + ['dropin-remove', priv_generation(dest)]) != 0:
                raise Stop('dropin_remove_failed')
        elif os.path.exists(dest):
            os.remove(dest)

    def live_write(self, path, data):
        write_private(path, data)

    # ---- directory・membership の unit と、サービスの置き場 ----

    def publish(self, kind, name):
        """利用者を分けた配置では、書いたファイルをサービスの置き場へ写す。"""
        if self.system and self.svc(PRIV + ['publish', kind, name]) != 0:
            raise Stop('publish_failed', part=kind)

    def verify_copy(self, kind, name, digest):
        if self.system and self.svc(PRIV + ['check-copy', kind, name, digest]) != 0:
            raise Stop('service_copy_mismatch', part=kind)

    def settings_dropin_write(self, kind, dest, text):
        if not self.system:
            self.dropin_write(dest, text, priv=False)
            return
        gen = settings_generation(kind, dest)
        tmp = self.base / PRIV_INPUT_NAME
        write_private(tmp, text.encode('utf-8'))
        try:
            if self.svc(PRIV + ['settings-dropin-install', kind, gen, str(tmp)]) != 0:
                raise Stop('dropin_install_failed')
        finally:
            if os.path.lexists(tmp):
                os.remove(tmp)

    def settings_dropin_remove(self, kind, dest):
        if not self.system:
            self.dropin_remove(dest, False)
        elif self.svc(PRIV + ['settings-dropin-remove', kind, settings_generation(kind, dest)]) != 0:
            raise Stop('dropin_remove_failed')

    def settings_reload(self):
        """user unit の定義の読み直し。system unit は補助が drop-in の配置と削除で読み直す。"""
        return self.system or self.svc(['systemctl', '--user', 'daemon-reload']) == 0

    def settings_restart(self, kind):
        unit = UNIT_BY_KIND[kind]
        if self.system:
            return self.svc(PRIV + ['settings-restart', kind]) == 0 and self.active(unit)
        return self.svc(['systemctl', '--user', 'restart', unit]) == 0 and self.active(unit, user=True)

    def file_sha(self, path):
        return sha_file(path) if os.path.exists(path) else None

    def sleep(self, seconds):
        time.sleep(seconds)


# ---- 中核の手順 -------------------------------------------------------------------------------

def verify_facts(env, pairs, team, log):
    """事実確認（読み取りのみ）。ok の候補と、外した候補の区分ごとの件数を返す。"""
    ok, excluded = [], {}
    for index, (slack_id, kind) in enumerate(pairs):
        if index:
            env.sleep(PACE_SECONDS)
        verdict = env.slack_info(slack_id, kind, team)
        if verdict == 'ok':
            ok.append((slack_id, kind))
        else:
            key = '%s_%s' % (kind, verdict)
            excluded[key] = excluded.get(key, 0) + 1
    log('facts', checked=len(pairs), ok=len(ok), **excluded)
    return ok, excluded


def pipeline(base, env, log, dry_run, run_id, now=utc_now):
    """1回分の実行。戻り値は (結果の区分, 件数などの項目, 終了コード)。"""
    state = load_state(base)
    check_pins(base, state)
    if not dry_run:
        # 読み取りだけの timer は sudo を使えないので、サービスの置き場は確かめない。
        for part, kind in COPY_KINDS:
            env.verify_copy(kind, os.path.basename(state[part]['path']), state[part]['sha256'])
    current = gen_dir(base, state['generation'])
    old_plan = owner.parse_json(read_file(current / 'plan.json'))
    planlib.validate_plan_document(old_plan)
    team, workspace = old_plan['slack_team_id'], old_plan['workspace_id']
    plan_kinds = {t['slack_channel_id']: TG.target_kind(t) for t in old_plan['targets']}
    registered_pairs = env.db_registered()
    registered = {'public': [], 'private': []}
    for kind, slack_id in registered_pairs:
        if kind not in registered:
            raise Stop('registered_kind_invalid')
        registered[kind].append(slack_id)
    if len(registered_pairs) != len(plan_kinds) or {sid: kind for kind, sid in registered_pairs} != plan_kinds:
        raise Stop('registered_plan_mismatch', registered=len(registered_pairs), plan=len(plan_kinds))

    rows = env.slack_list()
    rows_by_id = {r['id']: r for r in rows if isinstance(r.get('id'), str)}
    counts, candidates = DETECT.classify(rows, registered)
    log('detected', **counts)
    if not candidates:
        return 'no_candidates', {}, EXIT_OK
    batch = sorted(candidates)[:MAX_BATCH]
    pending = len(candidates)

    if dry_run:
        ok, excluded = verify_facts(env, batch, team, log)
        return 'dry_run', {'candidates': pending, 'facts_ok': len(ok), 'excluded': sum(excluded.values())}, EXIT_OK
    if throttled(state, now()):
        return 'throttled', {'pending': pending}, EXIT_OK

    checked = now()
    ok, excluded = verify_facts(env, batch, team, log)
    if not ok:
        return 'facts_none_ok', {'candidates': len(batch), 'excluded': sum(excluded.values())}, EXIT_FAILED

    label = 'ag%04d-%s' % (state['generation'] + 1, secrets.token_hex(2))
    work = base / 'work' / run_id
    ensure_private_dir(work)
    alloc_dir = work / 'alloc'
    out = work / 'out'
    ensure_private_dir(alloc_dir)
    ensure_private_dir(out)

    # 対応証跡の割当（オフライン）。新しい計画の SHA は、生成ツールと同じ計算で先に求める。
    input_bytes = json_bytes(additions_input(ok))
    write_private(work / 'alloc-input.json', input_bytes)
    rc, _ = env.tool(tool_argv('allocate', [
        ('existing-plan', current / 'plan.json'), ('existing-plan-sha256', state['plan']['sha256']),
        ('input', work / 'alloc-input.json'), ('input-sha256', sha_bytes(input_bytes)),
        ('out-dir', alloc_dir)]), work / 'alloc-err.txt')
    if rc != 0:
        raise Stop('allocate_failed', rc=rc)
    additions = TG.parse_additions(owner.parse_json(read_file(alloc_dir / 'additions-map.json')))
    if set(additions) != {sid for sid, _ in ok}:
        raise Stop('allocate_scope_mismatch')
    new_plan = TG.build_plan(old_plan, additions)
    new_plan_bytes = planlib.encode_document(new_plan)
    new_plan_sha = sha_bytes(new_plan_bytes)
    write_private(work / 'facts.json', json_bytes(facts_doc(new_plan_sha, checked, [s for s, _ in ok])))
    write_private(work / 'additions-metadata.json', json_bytes(additions_metadata(ok, rows_by_id)))

    names = TG.label_names(label)
    live = state['live']
    live_paths = {
        'plan': os.path.join(os.path.dirname(state['plan']['path']), names['plan']),
        'windows': os.path.join(os.path.dirname(state['windows']['path']), names['windows']),
        'directory': os.path.join(os.path.dirname(state['directory']['path']), names['directory']),
        'membership': os.path.join(os.path.dirname(state['membership']['path']), names['membership']),
    }
    dropin_dests = {
        'collector': os.path.join(live['collector_dropin_dir'], DROPIN_NAME % (state['generation'] + 1)),
        'directory': os.path.join(live['directory_dropin_dir'], DROPIN_NAME % (state['generation'] + 1)),
        'membership': os.path.join(live['membership_dropin_dir'], DROPIN_NAME % (state['generation'] + 1)),
    }
    for path in list(live_paths.values()) + list(dropin_dests.values()):
        if env.file_sha(path) is not None:
            raise Stop('live_name_taken')

    ctx = {
        'env': env, 'log': log, 'base': base, 'state': state, 'work': work, 'out': out, 'label': label,
        'ws': workspace, 'current': current, 'checked_text': fmt_utc(checked), 'now': now,
        'new_plan_sha': new_plan_sha, 'new_plan_bytes': new_plan_bytes, 'names': names,
        'live_paths': live_paths, 'dropin_dests': dropin_dests, 'live': live,
        'old_plan': old_plan, 'old_windows': owner.parse_json(read_file(current / 'windows.json')),
        'additions_count': len(additions), 'counts': {'public': 0, 'private': 0},
        'progress': {'was_active': False, 'stopped': False, 'applied': False, 'installed': []},
    }
    for sid, kind in ok:
        ctx['counts'][kind] += 1
    ctx['old_identity'] = gpm.schedule_identity(ctx['old_plan'], ctx['old_windows'])
    ctx['facts_path'] = work / 'facts.json'
    ctx['additions_map'] = alloc_dir / 'additions-map.json'
    ctx['additions_meta'] = work / 'additions-metadata.json'
    ctx['facts_sha'] = sha_file(ctx['facts_path'])
    ctx['additions_map_sha'] = sha_file(ctx['additions_map'])
    ctx['additions_meta_sha'] = sha_file(ctx['additions_meta'])
    ctx['excluded'] = sum(excluded.values())
    state['last_attempt_utc'] = fmt_utc(checked)
    save_state(base, state)
    try:
        fields = cutover(ctx)
    except Stop as stop:
        code, extra = recover(ctx, stop)
        return code, dict(stop=stop.code, **stop.fields, **extra), EXIT_FAILED
    except Exception as exc:  # 想定外。例外の文面は出さず、型名だけ残す
        code, extra = recover(ctx, Stop('unexpected_error', kind=type(exc).__name__))
        return code, dict(stop='unexpected_error', kind=type(exc).__name__, **extra), EXIT_FAILED
    return 'registered', fields, EXIT_OK


def forward_pairs(ctx, now_t, export_path, export_sha):
    st = ctx['state']
    return [
        ('out-dir', ctx['out']), ('label', ctx['label']),
        ('old-plan', ctx['current'] / 'plan.json'), ('old-plan-sha256', st['plan']['sha256']),
        ('old-windows', ctx['current'] / 'windows.json'), ('old-windows-sha256', st['windows']['sha256']),
        ('old-schedule-export', export_path), ('old-schedule-export-sha256', export_sha),
        ('old-metadata', ctx['current'] / 'metadata.json'), ('old-metadata-sha256', st['metadata']['sha256']),
        ('additions-map', ctx['additions_map']), ('additions-map-sha256', ctx['additions_map_sha']),
        ('additions-metadata', ctx['additions_meta']), ('additions-metadata-sha256', ctx['additions_meta_sha']),
        ('additions-bootstrap-start', WINDOW_BOOTSTRAP), ('additions-observation-start', WINDOW_OBSERVATION),
        ('additions-backfill-oldest', WINDOW_BOOTSTRAP), ('additions-backfill-latest', WINDOW_OBSERVATION),
        ('additions-enabled', 'true'),
        ('now', fmt_utc(now_t)), ('now-ts', slack_ts(now_t)),
        ('checked-at', ctx['checked_text']),
        ('admission-facts', ctx['facts_path']), ('admission-facts-sha256', ctx['facts_sha']),
        ('directory-settings', ctx['current'] / 'directory.json'), ('directory-settings-sha256', st['directory']['sha256']),
        ('membership-settings', ctx['current'] / 'membership.json'),
        ('membership-settings-sha256', st['membership']['sha256']),
        ('policy-mode', 'keep'),
    ]


def read_receipt(path):
    try:
        doc = json.loads(read_file(path).decode('utf-8'))
    except (OSError, ValueError):
        raise Stop('receipt_invalid')
    if type(doc) is not dict or type(doc.get('facts')) is not dict or type(doc.get('counts')) is not dict:
        raise Stop('receipt_invalid')
    return doc


def cutover(ctx):
    """収集を止めてから、生成・dry-run・退避・apply・配置・起動・事後確認までを行う。"""
    env, p, state, work, out = ctx['env'], ctx['progress'], ctx['state'], ctx['work'], ctx['out']
    if not env.active(COLLECTOR_UNIT):
        raise Stop('collector_not_active')
    p['was_active'] = True
    if env.svc(PRIV + ['collector-stop']) != 0 or env.active(COLLECTOR_UNIT):
        raise Stop('collector_stop_failed')
    p['stopped'] = True
    ctx['log']('stopped')

    export = env.db_export(ctx['ws'])
    write_private(work / 'export.json', export + b'\n')
    now_t = ctx['now']()
    rc, _ = env.tool(tool_argv('forward', forward_pairs(ctx, now_t, work / 'export.json',
                                                         sha_bytes(export + b'\n'))),
                     work / 'forward-err.txt')
    if rc != 0:
        raise Stop('forward_failed', rc=rc)
    receipt = read_receipt(out / TG.NAMES['receipt'])
    facts = receipt['facts']
    counts = receipt['counts']
    total_before = state['plan']['targets']
    if (facts.get('plan_sha256') != ctx['new_plan_sha'] or facts.get('additions_enabled') is not True
            or counts.get('added_targets') != ctx['additions_count']
            or counts.get('new_targets') != total_before + ctx['additions_count']):
        raise Stop('receipt_mismatch')
    new_identity = facts.get('new_identity_sha256')
    if not (isinstance(new_identity, str) and len(new_identity) == 64):
        raise Stop('receipt_mismatch')
    ctx['new_identity'] = new_identity
    needed = [ctx['names']['plan'], ctx['names']['windows'], ctx['names']['directory'],
              ctx['names']['membership'], TG.NAMES['metadata'], 'cutover-dry.sql', 'cutover-apply.sql']
    if any(not (out / name).is_file() for name in needed):
        raise Stop('forward_outputs_missing')
    if sha_file(out / ctx['names']['plan']) != ctx['new_plan_sha']:
        raise Stop('forward_plan_mismatch')
    ctx['log']('forwarded', added=ctx['additions_count'], public=ctx['counts']['public'],
               private=ctx['counts']['private'])

    if env.owner_sql('cutover-dry.sql', out, work / 'dry-out.txt', work / 'dry-err.txt') != 0:
        raise Stop('dry_failed')
    ctx['log']('dry_ok')

    env.db_backup(work / 'backup')
    ctx['log']('backup_ok')

    rc = env.owner_sql('cutover-apply.sql', out, work / 'apply-out.txt', work / 'apply-err.txt')
    if rc == 0:
        p['applied'] = True
    else:
        # 応答だけ失敗して適用後の状態になっていれば、戻す側（rollback）に入れる。そうでなければ適用前のまま。
        if env.db_summary(ctx['ws'])['identity'] != new_identity:
            raise Stop('apply_failed', rc=rc)
        p['applied'] = True
    ctx['log']('applied')

    bring_up(ctx)
    return commit_generation(ctx)


def service_paths(env, live_paths):
    """unit が読むパス。利用者を分けた配置では、サービスの置き場の同じ名前になる。"""
    if not env.system:
        return dict(live_paths)
    directories = {'plan': 'collector', 'windows': 'collector', 'directory': 'directory',
                   'membership': 'membership'}
    return {key: os.path.join(SERVICE_ROOT, directories[key], os.path.basename(path))
            for key, path in live_paths.items()}


def bring_up(ctx):
    env, p, state, out, names = ctx['env'], ctx['progress'], ctx['state'], ctx['out'], ctx['names']
    live_paths, live = ctx['live_paths'], ctx['live']
    plan_bytes = read_file(out / names['plan'])
    windows_bytes = read_file(out / names['windows'])
    windows_sha = sha_bytes(windows_bytes)
    env.live_write(live_paths['plan'], plan_bytes)
    env.live_write(live_paths['windows'], windows_bytes)
    env.publish('collector-plan', names['plan'])
    env.publish('collector-windows', names['windows'])
    service = service_paths(env, live_paths)
    text = render(read_file(live['collector_template']).decode('utf-8'), {
        'PLAN_PATH': service['plan'], 'PLAN_SHA256': ctx['new_plan_sha'],
        'WINDOWS_PATH': service['windows'], 'WINDOWS_SHA256': windows_sha})
    env.dropin_write(ctx['dropin_dests']['collector'], text, priv=True)
    p['installed'].append(('collector', ctx['dropin_dests']['collector']))
    if env.svc(PRIV + ['collector-start']) != 0 or not env.active(COLLECTOR_UNIT):
        raise Stop('collector_start_failed')
    ctx['log']('started')

    summary = env.db_summary(ctx['ws'])
    if (summary['rows'] != state['plan']['targets'] + ctx['additions_count']
            or summary['enabled'] != summary['rows'] or summary['identity'] != ctx['new_identity']):
        raise Stop('post_check_failed')
    ctx['log']('post_ok', rows=summary['rows'], enabled=summary['enabled'])

    for kind, name in (('directory', 'directory'), ('membership', 'membership')):
        settings = read_file(out / names[name])
        env.live_write(live_paths[name], settings)
        env.publish(name, names[name])
        tokens = {'SETTINGS_PATH': service[name], 'SETTINGS_SHA256': sha_bytes(settings)}
        text = render(read_file(live[kind + '_template']).decode('utf-8'), tokens)
        env.settings_dropin_write(kind, ctx['dropin_dests'][kind], text)
        p['installed'].append((kind, ctx['dropin_dests'][kind]))
        if not env.settings_reload():
            raise Stop(kind + '_reload_failed')
        if not env.settings_restart(kind):
            raise Stop(kind + '_restart_failed')
        ctx['log'](kind + '_restarted')


def commit_generation(ctx):
    base, state, out, names = ctx['base'], ctx['state'], ctx['out'], ctx['names']
    new_gen = state['generation'] + 1
    gdir = gen_dir(base, new_gen)
    ensure_private_dir(gdir)
    plan_bytes = read_file(out / names['plan'])
    windows_bytes = read_file(out / names['windows'])
    metadata_bytes = read_file(out / TG.NAMES['metadata'])
    directory_bytes = read_file(out / names['directory'])
    membership_bytes = read_file(out / names['membership'])
    write_private(gdir / 'plan.json', plan_bytes)
    write_private(gdir / 'windows.json', windows_bytes)
    write_private(gdir / 'metadata.json', metadata_bytes)
    write_private(gdir / 'directory.json', directory_bytes)
    write_private(gdir / 'membership.json', membership_bytes)
    state.update({
        'generation': new_gen,
        'plan': {'path': ctx['live_paths']['plan'], 'sha256': sha_bytes(plan_bytes),
                 'targets': state['plan']['targets'] + ctx['additions_count']},
        'windows': {'path': ctx['live_paths']['windows'], 'sha256': sha_bytes(windows_bytes)},
        'metadata': {'sha256': sha_bytes(metadata_bytes)},
        'directory': {'path': ctx['live_paths']['directory'], 'sha256': sha_bytes(directory_bytes)},
        'membership': {'path': ctx['live_paths']['membership'], 'sha256': sha_bytes(membership_bytes)},
        'identity': ctx['new_identity'],
        'last_apply_utc': fmt_utc(ctx['now']()),
    })
    save_state(base, state)
    return {'added': ctx['additions_count'], 'public': ctx['counts']['public'],
            'private': ctx['counts']['private'], 'excluded': ctx['excluded'], 'generation': new_gen}


def recover(ctx, stop):
    """失敗時の後始末。戻り値は (結果の区分, 補足)。"""
    env, p = ctx['env'], ctx['progress']
    if not p['stopped']:
        return 'aborted_no_change', {}
    if not p['applied']:
        started = env.svc(PRIV + ['collector-start']) == 0 and env.active(COLLECTOR_UNIT)
        return ('aborted_restarted' if started else 'needs_operator'), {}
    try:
        rollback(ctx)
        return 'rolled_back', {}
    except Stop as inner:
        return 'needs_operator', {'rollback_stop': inner.code}
    except Exception as exc:  # 想定外。型名だけ残す
        return 'needs_operator', {'rollback_error': type(exc).__name__}


def rollback(ctx):
    env, p, work, state = ctx['env'], ctx['progress'], ctx['work'], ctx['state']
    if env.active(COLLECTOR_UNIT):
        if env.svc(PRIV + ['collector-stop']) != 0 or env.active(COLLECTOR_UNIT):
            raise Stop('rollback_stop_failed')
    export = env.db_export(ctx['ws'])
    write_private(work / 'rollback-export.json', export + b'\n')
    rb = work / 'rollback'
    ensure_private_dir(rb)
    out, names = ctx['out'], ctx['names']
    rc, _ = env.tool(tool_argv('backward', [
        ('out-dir', rb),
        ('current-plan', out / names['plan']), ('current-plan-sha256', ctx['new_plan_sha']),
        ('current-windows', out / names['windows']), ('current-windows-sha256', sha_file(out / names['windows'])),
        ('current-schedule-export', work / 'rollback-export.json'),
        ('current-schedule-export-sha256', sha_bytes(export + b'\n')),
        ('target-plan', ctx['current'] / 'plan.json'), ('target-plan-sha256', state['plan']['sha256']),
        ('target-windows', ctx['current'] / 'windows.json'), ('target-windows-sha256', state['windows']['sha256']),
        ('now-ts', slack_ts(ctx['now']()))]), work / 'backward-err.txt')
    if rc != 0:
        raise Stop('backward_failed', rc=rc)
    if env.owner_sql('rollback-dry.sql', rb, work / 'rb-dry-out.txt', work / 'rb-dry-err.txt') != 0:
        raise Stop('rollback_dry_failed')
    if env.owner_sql('rollback-apply.sql', rb, work / 'rb-apply-out.txt', work / 'rb-apply-err.txt') != 0:
        raise Stop('rollback_apply_failed')
    if env.db_summary(ctx['ws'])['identity'] != ctx['old_identity']:
        raise Stop('rollback_identity_mismatch')
    ctx['log']('rollback_db_ok')

    kinds = []
    for kind, dest in reversed(p['installed']):
        if kind == 'collector':
            env.dropin_remove(dest, True)  # 収集の drop-in の削除と daemon-reload は補助が行う
        else:
            env.settings_dropin_remove(kind, dest)
            kinds.append(kind)
    if kinds:
        if not env.settings_reload():
            raise Stop('user_reload_failed')
        for kind in kinds:
            if not env.settings_restart(kind):
                raise Stop('user_restart_failed')
    if p['was_active']:
        if env.svc(PRIV + ['collector-start']) != 0 or not env.active(COLLECTOR_UNIT):
            raise Stop('rollback_start_failed')
    ctx['log']('rolled_back')


# ---- 実行の入口 -------------------------------------------------------------------------------

class Logger:
    """1行のログ。値は数・短い区分名・時刻だけを使う（safe() で記号を落とす）。"""

    def __init__(self, path, run_id):
        self.path = path
        self.run_id = run_id

    @staticmethod
    def _safe(value):
        return re.sub(r'[^A-Za-z0-9_.:+/\-]', '_', str(value))[:80]

    def __call__(self, event, **fields):
        stamp = dt.datetime.now(ADMISSION.JST).strftime('%Y-%m-%dT%H:%M:%S%z')
        parts = [stamp, 'auto-register', 'run=' + self._safe(self.run_id), 'event=' + self._safe(event)]
        parts += ['%s=%s' % (self._safe(k), self._safe(v)) for k, v in fields.items()]
        line = ' '.join(parts)
        print(line, flush=True)
        fd = os.open(self.path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        with os.fdopen(fd, 'a', encoding='utf-8') as handle:
            handle.write(line + '\n')


def build_parser():
    parser = argparse.ArgumentParser(description='新しく参加した収集対象チャンネルを、承認なしで登録する。')
    parser.add_argument('--base', default=BASE_DIR, help='作業ディレクトリ（既定: ~/auto-register）')
    sub = parser.add_subparsers(dest='command', required=True)
    init = sub.add_parser('init', help='現行の配置を世代0として記録する（初回だけ）')
    init.add_argument('--manifest', required=True, help='配置の JSON（パスと SHA-256）')
    run = sub.add_parser('run', help='検出と登録を1回行う')
    run.add_argument('--dry-run', action='store_true', help='読み取りと事実確認まで。DB・収集は変えない')
    for target in (init, run):
        # 以下は試験専用。timer では指定しない。
        target.add_argument('--env', default=ENV_PATH, help='試験専用: 収集の環境ファイル')
        target.add_argument('--slack-api', default=SLACK_API, help='試験専用: Slack API の基底URL')
        target.add_argument('--owner-psql', default=OWNER_PSQL, help='試験専用: 所有者 psql のラッパー')
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    base = Path(os.path.abspath(os.path.expanduser(args.base)))
    for sub in ('', 'logs', 'status', 'run', 'work', 'gen', 'templates', 'state'):
        ensure_private_dir(base / sub if sub else base)
    lock_fd = os.open(str(base / 'run' / 'lock'), os.O_RDWR | os.O_CREAT, 0o600)
    run_id = dt.datetime.now(ADMISSION.JST).strftime('%Y%m%dT%H%M%S') + '-%d' % os.getpid()
    log = Logger(str(base / 'logs' / 'auto-register.log'), run_id)
    try:
        fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        log('busy')
        return EXIT_OK
    env = RealEnv(base, args.env, args.slack_api, args.owner_psql)
    if args.command == 'init':
        status_name = 'init.json'
    else:
        status_name = 'last-dry-run.json' if args.dry_run else 'last.json'
    try:
        if args.command == 'init':
            fields = init_baseline(base, Path(os.path.abspath(os.path.expanduser(args.manifest))))
            code, exit_code = 'initialized', EXIT_OK
        else:
            code, fields, exit_code = pipeline(base, env, log, args.dry_run, run_id)
    except Stop as stop:
        code, fields, exit_code = stop.code, stop.fields, EXIT_FAILED
    except Exception as exc:  # 想定外。例外の文面は出さず、型名だけ残す
        code, fields, exit_code = 'unexpected_error', {'kind': type(exc).__name__}, EXIT_FAILED
    log(code, **fields)
    status = {'run_id': run_id, 'result': code, 'exit': exit_code,
              'finished_at': fmt_utc(utc_now()), 'fields': fields}
    write_private(base / 'status' / status_name, json_bytes(status))
    return exit_code


if __name__ == '__main__':
    sys.exit(main())
