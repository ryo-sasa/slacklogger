#!/usr/bin/env python3
"""公開チャンネル admission の自動延長。残りが4日以内になったときだけ、7日延長する。

対象と計画は固定せず、DB の現行の世代から読む（新しく登録された対象でも延長が止まらない）:
  1. 読み取りで期限・件数・承認行の計画SHA・予定表の識別を確認（期限が遠ければ何もせず終了）
  2. 計画を承認行の計画SHAで選び（SHA-256 が一致するファイル）、その計画と窓の組が予定表の識別に一致することを確かめる
  3. 計画の対象と件数が DB の承認行と一致することを確かめる（件数・区分・期限切れ0）
  4. conversations.info で現行の全対象の事実確認（3秒間隔。1件でも異常なら中止）
  5. renew_public_admission.py でオフライン生成（checked_at = 事実確認の開始時刻、fresh_until = 生成時刻+7日）
  6. 所有者 psql で renewal-dry.sql（ROLLBACK）
  7. 退避（checked_at / fresh_until を含む全列）→ renewal-apply.sql（COMMIT）
  8. 読み取りで事後確認

変更するのは checked_at と fresh_until だけ（生成 SQL の仕様）。対象・計画・binding は変えない。
異常時は DB を変更せず、終了コード 1 で止まる（systemd の失敗状態として残る）。
標準ライブラリのみ。秘密・チャンネル名・ID・本文は出力しない（件数と区分だけを記録する）。

使い方:
  python3 -I -B admission_auto_renew.py                  # timer が実行する本番経路
  python3 -I -B admission_auto_renew.py --dry-run        # DB を変えない。期限が遠ければ何もしない
  python3 -I -B admission_auto_renew.py --dry-run --ignore-window
                                                          # 期限に関係なく確認・生成・dry-run まで行う（DB は変えない）
試験専用の引数（--owner-psql, --reader-psql, --env, --slack-api, --pace, --plan-dir）は timer では使わない。
"""

import argparse
import datetime as dt
import fcntl
import glob
import hashlib
import http.client
import importlib.util
import json
import os
import re
import subprocess
import sys
import time
import urllib.parse

# ---- 固定値。ツールの版だけを SHA-256 で固定する（計画と対象は DB と計画ファイルから読む） ----
MAX_ROWS = 512
GENERATOR_SHA256 = '92f3ecf77be0929f9c280810b3f0eea3cb3f628450831f7dfd6b0acecb7acc99'
GENERATOR_HELPER_SHA256 = 'a198bf736b89f98dcc910754f043aaa44dfd259b9b0634cc15bcaab45646ebff'
# 予定表の識別（schedule_sha256）の計算に使う。計画と窓から識別を求め、DB の識別と照合する。
PLAN_TOOL_SHA256 = 'd24f70f47741f9ee9d5b97185dd29bce4c74b5a7a751a63e453fee6e6dd022e1'
PLANLIB_SHA256 = '9657a85881035a99a1d3217fd552ae0cb55d8bdb5eece27314f8f053eb3ac83f'
PLAN_DIR = '~/.config/slacklogger/public'
PLAN_GLOB = 'public-collection-plan*.json'
WINDOWS_GLOB = 'public-collector-windows*.json'
ENV_PATH = '~/.config/slacklogger/public/public-collector.env'
OWNER_PSQL = '~/plan-migration-2026-10-24/tools/owner-psql.sh'
READER_PSQL_BIN = '/srv/slacklogger/lab/postgres17/bin/psql'
BASE_DIR = '~/admission-auto'
SLACK_API = 'https://slack.com/api'
DUE_HOURS = 96.0      # 残りがこの時間以下（4日以内）なら延長する
PACE_SECONDS = 3.0    # conversations.info の最小間隔
CHECK_TIMEOUT = 45
CONNECT_TIMEOUT = 4.0  # TCP と TLS の確立。解決したアドレスごとの上限
CONNECT_ATTEMPTS = 3   # 確立に失敗した接続を別の接続に替える回数を含む
MIN_REMAINING_AFTER_HOURS = 160.0  # 延長後の残りが約7日あることを確認する下限
JST = dt.timezone(dt.timedelta(hours=9))

RECEIPT_TIME_RE = re.compile(r'^(\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2})(\.000000)?Z$')
SAFE_VALUE = re.compile(r'[^A-Za-z0-9_.:+/\-]')
SHA_RE = re.compile(r'[0-9a-f]{64}')

BINDING_DIGEST = (
    "COALESCE(md5(string_agg(concat_ws('|', workspace_id, channel_id, slack_team_id, slack_channel_id, "
    "mapping_evidence_hash, collection_plan_sha256, channel_kind, ordinary_public, collector_member), "
    "chr(10) ORDER BY workspace_id, channel_id)), '')"
)

STATE_SQL = (
    "BEGIN READ ONLY;\n"
    "SELECT 'S|' || count(*) || '|' || count(*) FILTER (WHERE ordinary_public AND collector_member)"
    " || '|' || count(*) FILTER (WHERE fresh_until <= clock_timestamp())"
    " || '|' || count(*) FILTER (WHERE channel_kind = 'private')"
    " || '|' || COALESCE(round((extract(epoch FROM (min(fresh_until) - clock_timestamp())) / 3600)::numeric, 2)::text, '')"
    " || '|' || " + BINDING_DIGEST +
    " || '|' || COALESCE(md5(string_agg(concat_ws('|', workspace_id, channel_id, checked_at, fresh_until),"
    " chr(10) ORDER BY workspace_id, channel_id)), '')"
    " FROM public_collection_target_admissions;\n"
    "SELECT 'P|' || collection_plan_sha256 || '|' || count(*)"
    " FROM public_collection_target_admissions GROUP BY collection_plan_sha256;\n"
    "SELECT 'H|' || count(*) || '|' || count(DISTINCT schedule_sha256) || '|' || COALESCE(min(schedule_sha256), '')"
    " FROM public_collector_schedule;\n"
    "SELECT 'M|' || slack_channel_id || '|' || channel_kind || '|' || slack_team_id"
    " FROM public_collection_target_admissions;\n"
    "COMMIT;\n"
)

POST_SQL = (
    "BEGIN READ ONLY;\n"
    "SELECT 'P|' || count(*) || '|' || count(*) FILTER (WHERE ordinary_public AND collector_member)"
    " || '|' || count(*) FILTER (WHERE fresh_until <= clock_timestamp())"
    " || '|' || count(*) FILTER (WHERE checked_at = '__CHK__'::timestamptz AND fresh_until = '__FRESH__'::timestamptz)"
    " || '|' || COALESCE(round((extract(epoch FROM (min(fresh_until) - clock_timestamp())) / 3600)::numeric, 2)::text, '')"
    " || '|' || " + BINDING_DIGEST +
    " FROM public_collection_target_admissions;\n"
    "COMMIT;\n"
)

BACKUP_COPY_SQL = (
    "\\copy (SELECT workspace_id, channel_id, slack_team_id, slack_channel_id, mapping_evidence_hash,"
    " collection_plan_sha256, ordinary_public, collector_member, checked_at, fresh_until, lock_guard,"
    " channel_kind FROM public_collection_target_admissions ORDER BY workspace_id, channel_id)"
    " TO 'pre-apply.csv' WITH (FORMAT csv, HEADER true)\n"
)

# 戻し用の SQL。手動で、backup ディレクトリで実行する。checked_at / fresh_until だけを退避時の値へ戻す。
RESTORE_SQL = r"""\set ON_ERROR_STOP on
-- 戻し（手動・承認後のみ）: この backup ディレクトリで実行する。binding は変えず、checked_at / fresh_until だけを戻す。
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '60s';
CREATE TEMP TABLE restore_src (
    workspace_id uuid NOT NULL,
    channel_id uuid NOT NULL,
    slack_team_id text NOT NULL,
    slack_channel_id text NOT NULL,
    mapping_evidence_hash text NOT NULL,
    collection_plan_sha256 text NOT NULL,
    ordinary_public boolean NOT NULL,
    collector_member boolean NOT NULL,
    checked_at timestamptz NOT NULL,
    fresh_until timestamptz NOT NULL,
    lock_guard boolean NOT NULL,
    channel_kind text NOT NULL
) ON COMMIT DROP;
\copy restore_src FROM 'pre-apply.csv' WITH (FORMAT csv, HEADER true)
DO $$
DECLARE
    n integer;
BEGIN
    IF (SELECT count(*) FROM restore_src) <> __ROWS__ THEN
        RAISE EXCEPTION 'restore_count_mismatch';
    END IF;
    IF (SELECT count(*) FROM public_collection_target_admissions) <> __ROWS__ THEN
        RAISE EXCEPTION 'restore_table_count_mismatch';
    END IF;
    SELECT count(*) INTO n
    FROM public_collection_target_admissions AS a
    JOIN restore_src AS s ON a.workspace_id = s.workspace_id AND a.channel_id = s.channel_id
    WHERE a.slack_team_id = s.slack_team_id
      AND a.slack_channel_id = s.slack_channel_id
      AND a.mapping_evidence_hash = s.mapping_evidence_hash
      AND a.collection_plan_sha256 = s.collection_plan_sha256
      AND a.channel_kind = s.channel_kind
      AND a.ordinary_public = s.ordinary_public
      AND a.collector_member = s.collector_member;
    IF n <> __ROWS__ THEN
        RAISE EXCEPTION 'restore_binding_mismatch';
    END IF;
END $$;
DO $$
DECLARE
    n integer;
BEGIN
    UPDATE public_collection_target_admissions AS a
    SET checked_at = s.checked_at, fresh_until = s.fresh_until
    FROM restore_src AS s
    WHERE a.workspace_id = s.workspace_id AND a.channel_id = s.channel_id;
    GET DIAGNOSTICS n = ROW_COUNT;
    IF n <> __ROWS__ THEN
        RAISE EXCEPTION 'restore_update_count_mismatch';
    END IF;
END $$;
COMMIT;
"""


class Stop(Exception):
    """想定内の異常による中止（終了コード1）。code はログに出す短い区分名だけを入れる。"""

    def __init__(self, code, **fields):
        super().__init__(code)
        self.code = code
        self.fields = fields


class Incomplete(Exception):
    pass


def safe(value):
    return SAFE_VALUE.sub('_', str(value))[:80]


def utc_now():
    return dt.datetime.now(dt.timezone.utc).replace(microsecond=0)


def fmt_utc(ts):
    return ts.strftime('%Y-%m-%dT%H:%M:%SZ')


def parse_receipt_time(text):
    """生成ツールの受領記録の時刻（秒、または .000000 付き）を UTC の日時にする。"""
    m = RECEIPT_TIME_RE.match(text) if isinstance(text, str) else None
    if not m:
        raise Stop('receipt_times_invalid')
    return dt.datetime.strptime(m.group(1), '%Y-%m-%dT%H:%M:%S').replace(tzinfo=dt.timezone.utc)


def sha256_file(path):
    h = hashlib.sha256()
    with open(path, 'rb') as f:
        for chunk in iter(lambda: f.read(65536), b''):
            h.update(chunk)
    return h.hexdigest()


def ensure_private_dir(path):
    os.makedirs(path, mode=0o700, exist_ok=True)
    os.chmod(path, 0o700)


def open_private(path):
    """0600 で新規作成して開く（既存は作り直す）。"""
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    return os.fdopen(fd, 'wb')


def write_private(path, data):
    tmp = path + '.tmp'
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, 'wb') as f:
        f.write(data)
    os.replace(tmp, path)


def env_value(path, key):
    found = None
    with open(path, encoding='utf-8') as f:
        for raw in f:
            line = raw.strip()
            if line.startswith('export '):
                line = line[7:].strip()
            if line.startswith(key + '='):
                found = line.split('=', 1)[1].strip().strip('"\'')
    return found


class Logger:
    """1行のログ。値は数・短い区分名・時刻だけを使う（safe() で記号を落とす）。"""

    def __init__(self, path, run_id):
        self.path = path
        self.run_id = run_id

    def __call__(self, event, **fields):
        stamp = dt.datetime.now(JST).strftime('%Y-%m-%dT%H:%M:%S%z')
        parts = [stamp, 'admission-auto', 'run=' + safe(self.run_id), 'event=' + safe(event)]
        parts += ['%s=%s' % (safe(k), safe(v)) for k, v in fields.items()]
        line = ' '.join(parts)
        print(line, flush=True)
        fd = os.open(self.path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        with os.fdopen(fd, 'a', encoding='utf-8') as f:
            f.write(line + '\n')


class Db:
    """読み取り（reader）と所有者（owner）の psql 呼び出し。接続文字列はログにも例外にも出さない。"""

    def __init__(self, reader_cmd, owner_cmd):
        self.reader_cmd = reader_cmd
        self.owner_cmd = owner_cmd

    def read(self, sql):
        args = self.reader_cmd + ['-w', '-X', '-q', '-A', '-t', '-F', '|', '-v', 'ON_ERROR_STOP=1']
        try:
            proc = subprocess.run(args, input=sql.encode('utf-8'), stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL, timeout=300)
        except (OSError, subprocess.SubprocessError):
            raise Stop('db_read_unavailable')
        if proc.returncode != 0:
            raise Stop('db_read_failed', rc=proc.returncode)
        return proc.stdout.decode('utf-8', 'replace')

    def copy_out(self, sql, cwd, err_path):
        args = self.reader_cmd + ['-w', '-X', '-q', '-v', 'ON_ERROR_STOP=1']
        try:
            with open_private(err_path) as err:
                proc = subprocess.run(args, input=sql.encode('utf-8'), stdout=subprocess.DEVNULL,
                                      stderr=err, cwd=cwd, timeout=300)
        except (OSError, subprocess.SubprocessError):
            raise Stop('backup_unavailable')
        if proc.returncode != 0:
            raise Stop('backup_failed', rc=proc.returncode)

    def owner_file(self, sql_file, cwd, out_path, err_path):
        args = self.owner_cmd + ['-w', '-q', '-v', 'ON_ERROR_STOP=1', '-f', sql_file]
        try:
            with open_private(out_path) as out, open_private(err_path) as err:
                proc = subprocess.run(args, cwd=cwd, stdout=out, stderr=err, timeout=900)
        except (OSError, subprocess.SubprocessError):
            raise Stop('owner_unavailable', sql=safe(sql_file))
        return proc.returncode


def judge(doc, cid, kind, team):
    """conversations.info の応答を判定する。戻り値は区分名だけ（ID・名前は返さない）。"""
    def req_bool(ch, key):
        v = ch.get(key)
        if type(v) is not bool:
            raise Incomplete(key)
        return v

    if not isinstance(doc, dict) or doc.get('ok') is not True:
        return 'not_ok'
    ch = doc.get('channel')
    if not isinstance(ch, dict):
        return 'incomplete'
    if ch.get('id') != cid or ch.get('context_team_id') != team:
        return 'identity_mismatch'
    try:
        flags = {k: req_bool(ch, k) for k in (
            'is_channel', 'is_group', 'is_private', 'is_archived', 'is_member',
            'is_im', 'is_mpim', 'is_shared', 'is_org_shared', 'is_ext_shared')}
    except Incomplete:
        return 'incomplete'
    if doc.get('warning') not in (None, ''):
        return 'incomplete'
    meta = doc.get('response_metadata')
    if isinstance(meta, dict) and 'warnings' in meta:
        w = meta.get('warnings')
        if not isinstance(w, list) or len(w) > 0:
            return 'incomplete'
    if ch.get('is_pending_ext_shared') not in (None, False):
        return 'prohibited'
    if flags['is_archived']:
        return 'archived'
    if not flags['is_member']:
        return 'not_member'
    if flags['is_im'] or flags['is_mpim'] or flags['is_shared'] or flags['is_org_shared'] or flags['is_ext_shared']:
        return 'prohibited'
    if kind == 'public':
        shape = flags['is_channel'] and not flags['is_group'] and not flags['is_private']
    else:
        # 承認内容: 非公開は is_channel=true / is_group=false / is_private=true
        shape = flags['is_channel'] and not flags['is_group'] and flags['is_private']
    return 'ok' if shape else 'shape'


class SlackConnection:
    """Slack への接続を 1 本持って使い回す。

    新しい接続の SYN に応答が無いことがあり、同じ接続の送り直しでは戻らないが、別の接続なら通る。
    確立は数秒で打ち切って別の接続でやり直す。やり直すのは要求を送る前だけで、送った後の失敗は呼び出し側へ返す。
    リダイレクトはたどらず、proxy の環境変数も使わない。
    """

    def __init__(self):
        self._conn = None
        self._origin = None
        self.opened = 0
        self.connect_failures = 0

    def close(self):
        if self._conn is not None:
            self._conn.close()
        self._conn = None

    def _connected(self, scheme, netloc):
        if self._origin != (scheme, netloc):
            self.close()
        if self._conn is not None and self._conn.sock is not None:
            return self._conn
        kind = {'https': http.client.HTTPSConnection, 'http': http.client.HTTPConnection}[scheme]
        for attempt in range(1, CONNECT_ATTEMPTS + 1):
            conn = kind(netloc, timeout=CONNECT_TIMEOUT)
            try:
                conn.connect()
            except OSError:
                conn.close()
                self.connect_failures += 1
                if attempt == CONNECT_ATTEMPTS:
                    raise
                time.sleep(0.25 * attempt)
                continue
            conn.sock.settimeout(CHECK_TIMEOUT)
            self._conn, self._origin = conn, (scheme, netloc)
            self.opened += 1
            return conn

    def get(self, url, token):
        """戻り値: (status, 本文, ヘッダー)。失敗した接続は捨てて例外を返す。"""
        parts = urllib.parse.urlsplit(url)
        conn = self._connected(parts.scheme, parts.netloc)
        try:
            conn.request('GET', parts.path + ('?' + parts.query if parts.query else ''),
                         headers={'Authorization': 'Bearer ' + token, 'User-Agent': 'slacklogger'})
            response = conn.getresponse()
            return response.status, response.read(), response.headers
        except BaseException:
            self.close()
            raise


SLACK_CONNECTION = SlackConnection()


def fetch_info(api, token, cid):
    url = api.rstrip('/') + '/conversations.info?' + urllib.parse.urlencode({'channel': cid})
    attempt = 0
    errors = 0
    while True:
        attempt += 1
        if attempt > 12:
            return None, None, attempt
        try:
            status, body, hdrs = SLACK_CONNECTION.get(url, token)
        except Exception:  # 通信エラー・タイムアウト。内容は記録しない
            errors += 1
            if errors >= 4:
                return None, None, attempt
            time.sleep(5 * errors)
            continue
        if status == 429:
            try:
                wait = int(hdrs.get('Retry-After') or 10)
            except ValueError:
                wait = 10
            time.sleep(min(wait, 120) + 1)
            continue
        if status >= 500:
            errors += 1
            if errors >= 4:
                return status, None, attempt
            time.sleep(5 * errors)
            continue
        return status, body, attempt


def slack_token(env_path):
    token_path = env_value(env_path, 'SLACKLOGGER_SLACK_TOKEN_FILE')
    if not token_path:
        raise Stop('access_path_missing')
    with open(os.path.expanduser(token_path), encoding='utf-8') as f:
        value = f.read().strip()
    if not value:
        raise Stop('access_value_empty')
    return value


def parse_state(text):
    """読み取りの結果を解く。戻り値: 要約, 承認行の計画SHA [(sha, 件数)], 予定表 {count, distinct, identity}, 対象 [(ID, 区分, チーム)]。"""
    summary = None
    approvals = []
    schedule = None
    mapping = []
    for line in text.splitlines():
        if not line.strip():
            continue
        parts = line.split('|')
        if parts[0] == 'S' and len(parts) == 8:
            summary = {
                'rows': int(parts[1]), 'flags': int(parts[2]), 'expired': int(parts[3]),
                'private': int(parts[4]),
                'remaining_h': float(parts[5]) if parts[5] != '' else None,
                'bdig': parts[6], 'vdig': parts[7],
            }
        elif parts[0] == 'P' and len(parts) == 3:
            if not SHA_RE.fullmatch(parts[1]):
                raise Stop('plan_sha_invalid')
            approvals.append((parts[1], int(parts[2])))
        elif parts[0] == 'H' and len(parts) == 4:
            schedule = {'count': int(parts[1]), 'distinct': int(parts[2]), 'identity': parts[3]}
        elif parts[0] == 'M' and len(parts) == 4:
            mapping.append((parts[1], parts[2], parts[3]))
        else:
            raise Stop('state_unexpected_output')
    if summary is None or schedule is None:
        raise Stop('state_missing')
    return summary, approvals, schedule, mapping


def load_tool(base, name, sha256, code):
    """生成ツールを tool/scripts/ から読む。版を SHA-256 で確かめてから読み込む（中身は表示しない）。"""
    path = os.path.join(base, 'tool', 'scripts', name)
    if sha256_file(path) != sha256:
        raise Stop(code)
    spec = importlib.util.spec_from_file_location(name[:-3], path)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def find_plan(plan_dir, plan_sha):
    """承認行の計画SHA-256と同じ内容の計画ファイルを探す。戻り値: (パス, 解析済みの文書)。"""
    for path in sorted(glob.glob(os.path.join(plan_dir, PLAN_GLOB))):
        if os.path.isfile(path) and sha256_file(path) == plan_sha:
            with open(path, encoding='utf-8') as f:
                return path, json.load(f)
    raise Stop('plan_file_not_found')


def verify_identity(plan_dir, plan_doc, identity, plan_tool):
    """計画と窓の組の識別（予定表の識別と同じ式）が、DB の予定表の識別と一致する窓があること。

    予定表の識別は計画の SHA-256 ではなく、計画の対象と窓から計算される。計画が現行の予定表と同じ世代かは、
    この一致で確かめる。窓のファイルが解けない・一致しない場合は、一致なしとして止まる。
    """
    found = 0
    for path in sorted(glob.glob(os.path.join(plan_dir, WINDOWS_GLOB))):
        if not os.path.isfile(path):
            continue
        try:
            with open(path, encoding='utf-8') as f:
                windows = json.load(f)
            value = plan_tool.schedule_identity(plan_doc, windows)
        except Exception:  # 窓として解けないファイルは一致しないものとして数えない（内容は記録しない）
            continue
        if value == identity:
            found += 1
    if found == 0:
        raise Stop('schedule_identity_mismatch')
    return found


def parse_post(text):
    for line in text.splitlines():
        parts = line.split('|')
        if parts and parts[0] == 'P' and len(parts) == 7:
            return {
                'rows': int(parts[1]), 'flags': int(parts[2]), 'expired': int(parts[3]),
                'new_values': int(parts[4]),
                'remaining_h': float(parts[5]) if parts[5] != '' else None, 'bdig': parts[6],
            }
    raise Stop('post_unexpected_output')


def run_facts(api, token, targets, kind_by_id, team, pace, work, log):
    counts = {}
    started = utc_now()
    last = None
    jsonl = os.path.join(work, 'facts-run.jsonl')
    fd = os.open(jsonl, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, 'w', encoding='utf-8') as run:
        for seq, cid in enumerate(targets, 1):
            kind = kind_by_id[cid]
            if last is not None:
                gap = pace - (time.monotonic() - last)
                if gap > 0:
                    time.sleep(gap)
            last = time.monotonic()
            status, body, attempts = fetch_info(api, token, cid)
            if body is None:
                res = 'no_response'
            else:
                try:
                    doc = json.loads(body)
                except ValueError:
                    doc = None
                res = judge(doc, cid, kind, team) if doc is not None else 'bad_json'
            key = kind + ':' + res
            counts[key] = counts.get(key, 0) + 1
            run.write(json.dumps({'seq': seq, 'kind': kind, 'result': res, 'http': status,
                                  'attempts': attempts}) + '\n')
            run.flush()
            if seq % 50 == 0:
                log('facts_progress', done=seq, total=len(targets))
    log('slack_connections', opened=SLACK_CONNECTION.opened,
        connect_failures=SLACK_CONNECTION.connect_failures)
    ok_public = counts.get('public:ok', 0)
    ok_private = counts.get('private:ok', 0)
    if ok_public + ok_private != len(targets):
        fields = {('facts_' + k.replace(':', '_')): v for k, v in sorted(counts.items())}
        raise Stop('facts_not_ok', **fields)
    return started, ok_public, ok_private


def build_parser():
    parser = argparse.ArgumentParser(
        description='公開チャンネル admission の期限を、残り4日以内のときだけ7日延長する。')
    parser.add_argument('--dry-run', action='store_true',
                        help='DB を変更しない。期限が遠ければ何もせず終了する')
    parser.add_argument('--ignore-window', action='store_true',
                        help='--dry-run と一緒にだけ使う。期限に関係なく確認・生成・dry-run まで行う')
    parser.add_argument('--base', default=BASE_DIR, help='作業ディレクトリ（既定: ~/admission-auto）')
    # 以下は試験専用。timer では指定しない。
    parser.add_argument('--owner-psql', default=OWNER_PSQL, help='試験専用: 所有者 psql のラッパー')
    parser.add_argument('--reader-psql', default=None, help='試験専用: 読み取り psql のラッパー')
    parser.add_argument('--env', default=ENV_PATH, help='試験専用: 収集の環境ファイル')
    parser.add_argument('--plan-dir', default=PLAN_DIR, help='試験専用: 計画・窓のファイルがあるディレクトリ')
    parser.add_argument('--slack-api', default=SLACK_API, help='試験専用: Slack API の基底URL')
    parser.add_argument('--pace', type=float, default=PACE_SECONDS, help='試験専用: 呼び出し間隔（秒）')
    return parser


def run_once(args, base, run_id, log):
    env_path = os.path.expanduser(args.env)
    plan_dir = os.path.expanduser(args.plan_dir)
    # 生成ツールは tool/scripts/ に置く（生成ツールは親の親を REPO_ROOT とみなし、出力先がその内側なら拒否する）
    gen_path = os.path.join(base, 'tool', 'scripts', 'renew_public_admission.py')
    helper_path = os.path.join(base, 'tool', 'scripts', 'generate_owner_channel_sql.py')
    planlib_path = os.path.join(base, 'tool', 'scripts', 'generate_public_collection_plan.py')

    if args.reader_psql:
        reader_cmd = [os.path.expanduser(args.reader_psql)]
    else:
        url = env_value(env_path, 'DATABASE_URL')
        if not url:
            raise Stop('database_url_missing')
        reader_cmd = [READER_PSQL_BIN, url]
    db = Db(reader_cmd, [os.path.expanduser(args.owner_psql)])

    # ツールの版を SHA-256 で確認する（中身は表示しない）。計画と対象は固定しない。
    if sha256_file(gen_path) != GENERATOR_SHA256:
        raise Stop('generator_sha_mismatch')
    if sha256_file(helper_path) != GENERATOR_HELPER_SHA256:
        raise Stop('generator_helper_sha_mismatch')
    if sha256_file(planlib_path) != PLANLIB_SHA256:
        raise Stop('planlib_sha_mismatch')

    # 1) 読み取りで期限・件数・承認行の計画SHA・予定表の識別を確認する
    pre, approvals, schedule, mapping = parse_state(db.read(STATE_SQL))
    rows = pre['rows']
    if rows == 0:
        raise Stop('no_rows')
    remaining = pre['remaining_h']
    due = remaining is not None and remaining <= DUE_HOURS
    if not due and not (args.dry_run and args.ignore_window):
        return 'not_due', {'rows': rows, 'remaining_h': remaining}

    # 2) 事前検査（不一致なら DB を変えずに止まる）
    if rows > MAX_ROWS:
        raise Stop('row_count_too_large', rows=rows)
    if len(approvals) != 1 or approvals[0][1] != rows:
        raise Stop('approval_plan_mixed', plans=len(approvals))
    plan_sha = approvals[0][0]
    if schedule['count'] != 1 or schedule['distinct'] != 1 or not SHA_RE.fullmatch(schedule['identity']):
        raise Stop('schedule_row_invalid', count=schedule['count'])
    if pre['flags'] != rows:
        raise Stop('flags_not_all_true')
    if pre['expired'] != 0:
        raise Stop('expired_present', expired=pre['expired'])
    if len(mapping) != rows:
        raise Stop('mapping_count_mismatch')

    # 3) 承認行の計画SHAと同じ計画ファイルを探し、計画と窓の組が現行の予定表の識別と一致することを確かめる
    plan_path, plan_doc = find_plan(plan_dir, plan_sha)
    plan_tool = load_tool(base, 'generate_plan_migration.py', PLAN_TOOL_SHA256, 'plan_tool_sha_mismatch')
    plan_team = plan_doc.get('slack_team_id')
    if not isinstance(plan_team, str) or not plan_team:
        raise Stop('plan_team_missing')
    matched = verify_identity(plan_dir, plan_doc, schedule['identity'], plan_tool)
    log('identity_ok', windows=matched)

    # 4) 計画の対象と DB の承認行が一致すること（件数・区分・チーム）
    plan_targets = plan_doc.get('targets')
    if not isinstance(plan_targets, list):
        raise Stop('plan_targets_invalid')
    plan_kind = {}
    for entry in plan_targets:
        if not isinstance(entry, dict) or not isinstance(entry.get('slack_channel_id'), str):
            raise Stop('plan_targets_invalid')
        plan_kind[entry['slack_channel_id']] = 'private' if entry.get('channel_kind') == 'private' else 'public'
    if len(plan_kind) != rows:
        raise Stop('plan_count_mismatch', plan=len(plan_kind), rows=rows)
    kind_by_id = {}
    for cid, kind, team_id in mapping:
        if kind not in ('public', 'private'):
            raise Stop('kind_unknown')
        if team_id != plan_team:
            raise Stop('team_mismatch')
        kind_by_id[cid] = kind
    if kind_by_id != plan_kind:
        raise Stop('targets_db_mismatch')
    private = sum(1 for kind in plan_kind.values() if kind == 'private')
    if private != pre['private']:
        raise Stop('kind_count_mismatch')
    log('precheck_ok', rows=rows, public=rows - private, private=private,
        remaining_h=remaining, due=int(due))

    # 5) 事実確認（conversations.info。読み取りのみ）。対象は計画の現行の全対象
    work = os.path.join(base, 'work', run_id)
    ensure_private_dir(work)
    out = os.path.join(work, 'out')
    ensure_private_dir(out)
    targets = sorted(plan_kind)
    targets_bytes = (json.dumps({'slack_channel_ids': targets}, sort_keys=True,
                                separators=(',', ':')) + '\n').encode('utf-8')
    targets_path = os.path.join(work, 'targets.json')
    write_private(targets_path, targets_bytes)
    targets_sha = hashlib.sha256(targets_bytes).hexdigest()
    api = args.slack_api
    token = slack_token(env_path)
    started, ok_public, ok_private = run_facts(api, token, targets, kind_by_id, plan_team,
                                               args.pace, work, log)
    checked_text = fmt_utc(started)
    log('facts_ok', public=ok_public, private=ok_private, checked_at=checked_text)
    facts = {'version': 1, 'collection_plan_sha256': plan_sha,
             'channels': {cid: {'ordinary_public': True, 'collector_member': True} for cid in targets}}
    facts_path = os.path.join(work, 'facts.json')
    facts_bytes = (json.dumps(facts, sort_keys=True, separators=(',', ':')) + '\n').encode('utf-8')
    write_private(facts_path, facts_bytes)
    facts_sha = hashlib.sha256(facts_bytes).hexdigest()

    # 6) オフライン生成（DB に接続しない。fresh_until は既定の生成時刻+7日）
    gen_cmd = [sys.executable, '-I', '-B', gen_path,
               '--plan', plan_path, '--plan-sha256', plan_sha,
               '--targets', targets_path, '--targets-sha256', targets_sha,
               '--facts', facts_path, '--facts-sha256', facts_sha,
               '--checked-at', checked_text, '--out-dir', out]
    try:
        with open_private(os.path.join(work, 'gen-stderr.txt')) as err:
            proc = subprocess.run(gen_cmd, cwd=work, stdout=subprocess.PIPE, stderr=err, timeout=600)
    except (OSError, subprocess.SubprocessError):
        raise Stop('generate_unavailable')
    if proc.returncode != 0:
        raise Stop('generate_rejected', rc=proc.returncode)
    try:
        gen_doc = json.loads(proc.stdout.decode('utf-8', 'replace'))
    except ValueError:
        raise Stop('generate_output_invalid')
    with open(os.path.join(out, 'renewal-receipt.safe.json'), encoding='utf-8') as f:
        receipt = json.load(f)
    validation = gen_doc.get('validation', {})
    passed_keys = ('csv_readback', 'facts', 'inputs_sha256', 'plan', 'readback', 'sql_static')
    if gen_doc.get('counts', {}).get('renewal_rows') != rows or not all(
            validation.get(k) == 'passed' for k in passed_keys):
        raise Stop('receipt_invalid')
    if validation.get('database_precheck') != 'not_run' or validation.get('sql_execution') != 'not_run':
        raise Stop('receipt_invalid')
    checked_back = parse_receipt_time(receipt.get('checked_at_utc'))
    fresh_back = parse_receipt_time(receipt.get('fresh_until_utc'))
    if checked_back != started or fresh_back <= started:
        raise Stop('receipt_times_invalid')
    fresh_text = fmt_utc(fresh_back)
    log('generated', rows=rows, checked_at=checked_text, fresh_until=fresh_text)

    # 7) 所有者 psql で dry-run（renewal-dry.sql は ROLLBACK で終わる）
    rc = db.owner_file('renewal-dry.sql', out, os.path.join(work, 'dry-out.txt'), os.path.join(work, 'dry-err.txt'))
    if rc != 0:
        raise Stop('dry_failed', rc=rc)
    log('dry_ok', rows=rows)
    if args.dry_run:
        return 'dry_run_ok', {'rows': rows, 'checked_at': checked_text, 'fresh_until': fresh_text,
                              'remaining_h': remaining}

    # 8) 適用前の再確認と退避（checked_at / fresh_until を含む全列）
    again, again_approvals, again_schedule, _ = parse_state(db.read(STATE_SQL))
    if (again['rows'] != rows or again['flags'] != rows or again['bdig'] != pre['bdig']
            or sorted(again_approvals) != sorted(approvals) or again_schedule != schedule):
        raise Stop('state_changed_before_apply')
    backup = os.path.join(work, 'backup')
    ensure_private_dir(backup)
    db.copy_out(BACKUP_COPY_SQL, backup, os.path.join(backup, 'backup-err.txt'))
    backup_csv = os.path.join(backup, 'pre-apply.csv')
    with open(backup_csv, encoding='utf-8') as f:
        backup_rows = sum(1 for _ in f) - 1
    if backup_rows != rows:
        raise Stop('backup_count_mismatch', rows=backup_rows)
    os.chmod(backup_csv, 0o600)
    write_private(os.path.join(backup, 'restore.sql'), RESTORE_SQL.replace('__ROWS__', str(rows)).encode('utf-8'))
    log('backup_ok', rows=backup_rows)

    # 9) 適用（renewal-apply.sql は検査の後に COMMIT する）
    rc = db.owner_file('renewal-apply.sql', out, os.path.join(work, 'apply-out.txt'),
                       os.path.join(work, 'apply-err.txt'))
    if rc != 0:
        raise Stop('apply_failed', rc=rc)

    # 10) 事後確認（読み取り）
    post = parse_post(db.read(POST_SQL.replace('__CHK__', checked_text).replace('__FRESH__', fresh_text)))
    if (post['rows'] != rows or post['flags'] != rows or post['expired'] != 0
            or post['new_values'] != rows or post['bdig'] != pre['bdig']):
        raise Stop('post_check_failed', rows=post['rows'], new_values=post['new_values'])
    if post['remaining_h'] is None or post['remaining_h'] < MIN_REMAINING_AFTER_HOURS:
        raise Stop('post_remaining_short')
    return 'renewed', {'rows': rows, 'public': rows - private, 'private': private,
                       'checked_at': checked_text, 'fresh_until': fresh_text,
                       'remaining_h': post['remaining_h']}


def main(argv=None):
    parser = build_parser()
    args = parser.parse_args(argv)
    if args.ignore_window and not args.dry_run:
        parser.error('--ignore-window は --dry-run と一緒にだけ使う')
    base = os.path.abspath(os.path.expanduser(args.base))
    for sub in ('', 'logs', 'status', 'run', 'work'):
        ensure_private_dir(os.path.join(base, sub) if sub else base)

    lock_fd = os.open(os.path.join(base, 'run', 'lock'), os.O_RDWR | os.O_CREAT, 0o600)
    run_id = dt.datetime.now(JST).strftime('%Y%m%dT%H%M%S') + '-%d' % os.getpid()
    log = Logger(os.path.join(base, 'logs', 'admission-auto.log'), run_id)
    try:
        fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        log('busy')
        return 0

    status_path = os.path.join(base, 'status', 'last-dry-run.json' if args.dry_run else 'last.json')
    try:
        code, fields = run_once(args, base, run_id, log)
        exit_code = 0
        if code == 'not_due':
            log('not_due', **fields)
        elif code == 'dry_run_ok':
            log('dry_run_ok', **fields)
        else:
            log('renewed', **fields)
    except Stop as stop:
        code, fields, exit_code = stop.code, stop.fields, 1
        log('stop', code=code, **fields)
    except Exception as exc:  # 想定外。例外の文面は出さず、型名だけ残す
        code, fields, exit_code = 'unexpected_error', {'kind': type(exc).__name__}, 1
        log('error', kind=type(exc).__name__)

    status = {'run_id': run_id, 'result': code, 'exit': exit_code,
              'finished_at': fmt_utc(utc_now()), 'fields': fields}
    write_private(status_path, (json.dumps(status, sort_keys=True, ensure_ascii=False) + '\n').encode('utf-8'))
    return exit_code


if __name__ == '__main__':
    sys.exit(main())
