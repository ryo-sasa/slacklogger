#!/usr/bin/env python3
"""新しいワークスペースを、空の SlackLogger DB に登録する（VM の利用者 slacklogger で実行する）。

3 つの手順に分ける。どれも ID・チャンネル名・token を標準出力に出さない（件数だけ）。

  discover  Slack から auth.test と conversations.list を読み、bot が参加しているチャンネルを
            作業ディレクトリの discovery.json に書く（Slack への書き込みはしない）。
  generate  discovery.json と DB の識別から、計画・窓（generate_public_collection_plan.py）、
            所有者の SQL（generate_owner_channel_sql.py）、各 worker の設定を作る。
            DB は読み取りだけ。
  apply     所有者の接続で、ワークスペースの行と非公開チャンネルの設定、チャンネル・収集対象・
            収集の許可（admission）を DB に入れる。各 SQL は先に確認（ROLLBACK）してから適用する。

対象は bot が参加しているチャンネル（公開・非公開）。アーカイブ済み・共有・一般チャンネル・DM は除く
（scripts/detect_new_channels.py と同じ判定）。
"""
import argparse
import datetime as dt
import hashlib
import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import time
import urllib.parse
import urllib.request
import uuid

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
import detect_new_channels  # noqa: E402

SLACK_API = 'https://slack.com/api'
PAGE_PAUSE_SECONDS = 3.0
EVIDENCE_TAG = 'slacklogger.workspace-bootstrap.v1'
HISTORY_DAYS_DEFAULT = 90
ADMISSION_DAYS = 7
# Slack の 8 メソッドの最小間隔（ms）。auth.test、conversations.list、conversations.info、
# conversations.members、conversations.history、conversations.replies、users.list、users.info の順。
METHOD_INTERVALS_MS = [3000, 60000, 3000, 3000, 5000, 5000, 3000, 3000]
WINDOW_VALUES = {
    'minimum_turn_gap_seconds': 10,
    'continuation_gap_seconds': 10,
    'overlap_seconds': 300,
    'round_interval_seconds': 5,
    'max_turns_per_round': 1,
    'page_requests_per_turn': 5,
    'turn_timeout_seconds': 90,
}
DIRECTORY_INTERVAL_SECONDS = 21600
DIRECTORY_FRESHNESS_SECONDS = 345600
AVATAR_CANDIDATES_PER_CYCLE = 50


class Stop(Exception):
    pass


def say(event, **counts):
    print(json.dumps({'event': event, **counts}, sort_keys=True, ensure_ascii=False))


def private_dir(path):
    path = Path(path)
    path.mkdir(mode=0o700, parents=True, exist_ok=True)
    info = path.stat()
    if info.st_uid != os.geteuid() or stat.S_IMODE(info.st_mode) != 0o700:
        raise Stop(f'{path} は実行者の 0700 のディレクトリにしてください')
    return path


def write_private(path, data, replace=False):
    path = Path(path)
    if path.exists():
        if not replace:
            raise Stop(f'{path} は既にあります')
        path.unlink()
    if isinstance(data, str):
        data = data.encode('utf-8')
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, 'wb') as handle:
        handle.write(data)


def json_bytes(doc):
    return (json.dumps(doc, ensure_ascii=False, indent=2, sort_keys=True) + '\n').encode('utf-8')


def sha256_file(path):
    return hashlib.sha256(Path(path).read_bytes()).hexdigest()


def read_secret(path):
    value = Path(path).read_text(encoding='utf-8').strip()
    if not value:
        raise Stop(f'{path} が空です')
    return value


def slack_ts(moment):
    return f'{int(moment.timestamp())}.000000'


def utc_text(moment):
    return moment.strftime('%Y-%m-%dT%H:%M:%SZ')


# --- discover ---------------------------------------------------------------------------------

def slack_call(token, method, params):
    url = f'{SLACK_API}/{method}?{urllib.parse.urlencode(params)}'
    request = urllib.request.Request(url, headers={'Authorization': f'Bearer {token}'})
    with urllib.request.urlopen(request, timeout=30) as response:
        body = json.load(response)
    if not body.get('ok'):
        # Slack の error は固定の短い語なので、そのまま区分として出す。
        raise Stop(f'slack_{method}_failed: {str(body.get("error"))[:40]}')
    return body


def discover(args):
    work = private_dir(args.work_dir)
    token = read_secret(args.token_file)
    auth = slack_call(token, 'auth.test', {})
    team = auth.get('team_id')
    host = urllib.parse.urlparse(auth.get('url', '')).hostname or ''
    if not isinstance(team, str) or not team.startswith('T'):
        raise Stop('auth.test の team_id がありません')
    if not host.endswith('.slack.com'):
        raise Stop('auth.test の url が想定と違います')
    rows, cursor = [], ''
    while True:
        params = {'types': 'public_channel,private_channel', 'exclude_archived': 'true', 'limit': '200'}
        if cursor:
            params['cursor'] = cursor
        page = slack_call(token, 'conversations.list', params)
        rows.extend(page.get('channels', []))
        cursor = (page.get('response_metadata') or {}).get('next_cursor') or ''
        if not cursor:
            break
        time.sleep(PAGE_PAUSE_SECONDS)
    counts, candidates = detect_new_channels.classify(rows, {'public': [], 'private': []})
    names = {row.get('id'): str(row.get('name') or '') for row in rows}
    channels = [{'id': sid, 'kind': kind, 'name': names.get(sid, '')} for sid, kind in sorted(candidates)]
    doc = {'version': 1, 'team_id': team, 'workspace_slug': host[:-len('.slack.com')],
           'team_name': str(auth.get('team') or ''), 'channels': channels}
    write_private(work / 'discovery.json', json_bytes(doc), replace=True)
    say('discovered', public=counts['public_candidates'], private=counts['private_candidates'],
        not_member=counts['not_member'], excluded=counts['excluded_archived'] + counts['excluded_shared']
        + counts['excluded_general'] + counts['unknown_shape'])


# --- generate ---------------------------------------------------------------------------------

def psql(url_file, sql, cwd=None, variables=()):
    command = ['psql', read_secret(url_file), '-X', '-q', '-At', '-v', 'ON_ERROR_STOP=1']
    for name, value in variables:
        command += ['-v', f'{name}={value}']
    result = subprocess.run(command, input=sql, text=True, capture_output=True, cwd=cwd, check=False)
    if result.returncode:
        # psql の出力には値が含まれ得るので、SQLSTATE だけを出す。
        state = next((line for line in result.stderr.splitlines() if 'SQLSTATE' in line or 'ERROR' in line), '')
        code = state.split(':')[-1].strip()[:80] if state else 'unknown'
        raise Stop(f'psql_failed: {code}')
    return result.stdout.strip()


def run_tool(script, argv):
    result = subprocess.run([sys.executable, '-I', '-B', str(HERE / script), *argv],
                            text=True, capture_output=True, check=False)
    if result.returncode:
        raise Stop(f'{script}: {result.stderr.strip()[:200]}')
    return json.loads(result.stdout.strip().splitlines()[-1])


def evidence_hash(team, slack_id, kind):
    text = '\n'.join([EVIDENCE_TAG, kind, team, slack_id])
    return hashlib.sha256(text.encode('utf-8')).hexdigest()


def generate(args):
    work = private_dir(args.work_dir)
    discovery = json.loads((work / 'discovery.json').read_text(encoding='utf-8'))
    channels = discovery['channels']
    if not channels:
        raise Stop('bot が参加しているチャンネルがありません。bot を招待してから discover をやり直してください')
    if len(channels) > 512:
        raise Stop('チャンネルが 512 件を超えています')
    team = discovery['team_id']
    identity = psql(args.owner_url_file,
                    'SELECT identity_id FROM ingestion_ledger_database_identity WHERE singleton')
    uuid.UUID(identity)

    state_path = work / 'state.json'
    if state_path.exists():
        raise Stop(f'{state_path} が既にあります（generate は 1 回だけ）')
    now = dt.datetime.now(dt.timezone.utc).replace(microsecond=0)
    workspace_id = str(uuid.uuid4())
    for channel in channels:
        channel['uuid'] = str(uuid.uuid4())
    has_private = any(channel['kind'] == 'private' for channel in channels)

    inputs = private_dir(work / 'inputs')
    scope = {'slack_channel_ids': [channel['id'] for channel in channels]}
    write_private(inputs / 'scope.json', json_bytes(scope))
    channel_map = {}
    for channel in channels:
        entry = {'channel_id': channel['uuid'],
                 'mapping_evidence_hash': evidence_hash(team, channel['id'], channel['kind'])}
        if channel['kind'] == 'private':
            entry['channel_kind'] = 'private'
        channel_map[channel['id']] = entry
    write_private(inputs / 'channel-map.json', json_bytes(channel_map))

    oldest = now - dt.timedelta(days=args.history_days)
    plan_dir = private_dir(work / 'plan')
    plan_args = [
        '--scope', str(inputs / 'scope.json'), '--scope-sha256', sha256_file(inputs / 'scope.json'),
        '--channel-map', str(inputs / 'channel-map.json'),
        '--channel-map-sha256', sha256_file(inputs / 'channel-map.json'),
        '--database-identity', identity, '--workspace-id', workspace_id, '--slack-team-id', team,
        '--workspace-slug', discovery['workspace_slug'], '--schedule-epoch', slack_ts(now),
        '--method-minimum-intervals-ms', ','.join(map(str, METHOD_INTERVALS_MS)),
        '--enabled', 'true', '--bootstrap-start', slack_ts(oldest), '--observation-start', slack_ts(now),
        '--backfill-oldest', slack_ts(oldest), '--backfill-latest', slack_ts(now),
        '--out-dir', str(plan_dir),
    ]
    for key, value in WINDOW_VALUES.items():
        plan_args += ['--' + key.replace('_', '-'), str(value)]
    plan_receipt = run_tool('generate_public_collection_plan.py', plan_args)
    plan_path = plan_dir / 'public-collection-plan.json'
    windows_path = plan_dir / 'public-collector-windows.json'

    metadata = {'version': 1, 'scope_sha256': sha256_file(inputs / 'scope.json'), 'team_id': team,
                'channels': [{'id': c['id'], 'name': c['name'], 'kind': c['kind'], 'archived': False,
                              'bot_member': True, 'shared': False} for c in channels]}
    write_private(inputs / 'channel-metadata.json', json_bytes(metadata))
    facts = {'version': 1, 'collection_plan_sha256': plan_receipt['plan_sha256'],
             'checked_at': utc_text(now), 'fresh_until': utc_text(now + dt.timedelta(days=ADMISSION_DAYS)),
             'channels': {c['id']: {'ordinary_public': True, 'collector_member': True} for c in channels}}
    write_private(inputs / 'admission-facts.json', json_bytes(facts))
    owner_dir = private_dir(work / 'owner-sql')
    run_tool('generate_owner_channel_sql.py', [
        '--scope', str(inputs / 'scope.json'), '--scope-sha256', sha256_file(inputs / 'scope.json'),
        '--channel-metadata', str(inputs / 'channel-metadata.json'),
        '--channel-metadata-sha256', sha256_file(inputs / 'channel-metadata.json'),
        '--plan', str(plan_path), '--plan-sha256', plan_receipt['plan_sha256'],
        '--checked-at', utc_text(now), '--include-admissions',
        '--admission-facts', str(inputs / 'admission-facts.json'),
        '--admission-facts-sha256', sha256_file(inputs / 'admission-facts.json'),
        '--out-dir', str(owner_dir),
    ])

    # ワークスペースの行と非公開チャンネルの設定。値は psql の変数で渡す（SQL に埋め込まない）。
    workspace_sql = (
        "\\set ON_ERROR_STOP on\n"
        "BEGIN;\n"
        "INSERT INTO workspaces (id, slack_team_id, display_name, state)\n"
        "VALUES (:'workspace_id'::uuid, :'team_id', :'team_name', 'enabled');\n"
        "INSERT INTO private_channel_policies (workspace_id, enabled) VALUES (:'workspace_id'::uuid, :private_enabled);\n"
        "\\if :apply\nCOMMIT;\n\\else\nROLLBACK;\n\\endif\n"
    )
    write_private(owner_dir / 'workspace.sql', workspace_sql)

    write_configs(args, work, discovery, workspace_id, channels, plan_path, windows_path, plan_receipt)
    state = {'version': 1, 'generated_at': utc_text(now), 'workspace_id': workspace_id,
             'team_id': team, 'private_enabled': has_private,
             'plan_sha256': plan_receipt['plan_sha256'], 'windows_sha256': plan_receipt['windows_sha256'],
             'applied': []}
    write_private(state_path, json_bytes(state))
    say('generated', channels=len(channels), private=sum(c['kind'] == 'private' for c in channels))


def write_configs(args, work, discovery, workspace_id, channels, plan_path, windows_path, plan_receipt):
    config = private_dir(args.config_dir)
    secrets = Path(args.secrets_dir)
    team = discovery['team_id']
    targets = [{'workspace_id': workspace_id, 'team_id': team, 'channel_id': c['uuid'],
                'channel_slack_id': c['id']} for c in channels]
    token_file = str(Path(args.token_file).resolve())

    # 収集。計画・窓は 0700 のディレクトリへ写し、SHA-256 を起動の引数に固定する。
    public_dir = private_dir(config / 'public')
    for source in (plan_path, windows_path):
        write_private(public_dir / source.name, source.read_bytes(), replace=True)
    env = (
        'SLACKLOGGER_MODE=production-public-collector\n'
        f'DATABASE_URL={read_secret(secrets / "db-collector.url")}\n'
        f'CURSOR_SIGNING_KEY={read_secret(secrets / "cursor.key")}\n'
        f'SLACKLOGGER_SLACK_TOKEN_FILE={token_file}\n'
    )
    write_private(public_dir / 'public-collector.env', env, replace=True)
    args_text = (
        f'PLAN={public_dir / plan_path.name}\nPLAN_SHA256={plan_receipt["plan_sha256"]}\n'
        f'WINDOWS={public_dir / windows_path.name}\nWINDOWS_SHA256={plan_receipt["windows_sha256"]}\n'
    )
    write_private(public_dir / 'collector-args.env', args_text, replace=True)

    directory = {'version': 2, 'database_url_file': str(secrets / 'db-directory.url'),
                 'slack_token_file': token_file, 'scope': {'workspace_id': workspace_id, 'team_id': team},
                 'targets': targets, 'method_minimum_intervals_ms': METHOD_INTERVALS_MS,
                 'interval_seconds': DIRECTORY_INTERVAL_SECONDS,
                 'freshness_seconds': DIRECTORY_FRESHNESS_SECONDS}
    write_private(config / 'directory.json', json_bytes(directory), replace=True)
    membership = {'version': 2, 'database_url_file': str(secrets / 'db-membership.url'),
                  'slack_token_file': token_file, 'directory_scopes': targets,
                  'method_minimum_intervals_ms': METHOD_INTERVALS_MS}
    write_private(config / 'membership.json', json_bytes(membership), replace=True)
    avatars = {'version': 3, 'database_url_file': str(secrets / 'db-avatars.url'),
               'slack_token_file': token_file, 'workspace_id': workspace_id, 'team_id': team,
               'max_candidates_per_cycle': AVATAR_CANDIDATES_PER_CYCLE,
               'method_minimum_intervals_ms': METHOD_INTERVALS_MS}
    write_private(config / 'avatars.json', json_bytes(avatars), replace=True)
    web = {'version': 2, 'public_origin': args.public_origin, 'listen_port': args.web_port,
           'database_url_file': str(secrets / 'db-web.url'), 'cursor_key_file': str(secrets / 'cursor.key'),
           'slack_credentials_file': str(secrets / 'slack-oidc-client.json'), 'allowed_team': team,
           'session_ttl_seconds': 3600}
    write_private(config / 'web.json', json_bytes(web), replace=True)


# --- apply ------------------------------------------------------------------------------------

# 所有者の SQL は収集対象を無効で入れる。登録したワークスペースの対象を、admission の行が
# 揃っていることを確かめてから一括で有効にする。
ENABLE_SQL = (
    "\\set ON_ERROR_STOP on\n"
    "BEGIN;\n"
    "SELECT set_config('slacklogger.ws', :'workspace_id', true) \\g /dev/null\n"
    "DO $$ BEGIN\n"
    "  IF EXISTS (SELECT 1 FROM collection_targets t WHERE t.workspace_id = current_setting('slacklogger.ws')::uuid\n"
    "      AND NOT EXISTS (SELECT 1 FROM public_collection_target_admissions a\n"
    "          WHERE a.workspace_id = t.workspace_id AND a.channel_id = t.channel_id AND a.fresh_until > now())) THEN\n"
    "    RAISE EXCEPTION 'admission_missing';\n"
    "  END IF;\n"
    "END $$;\n"
    "UPDATE collection_targets SET enabled = true\n"
    "WHERE workspace_id = :'workspace_id'::uuid AND NOT enabled;\n"
    "\\if :apply\nCOMMIT;\n\\else\nROLLBACK;\n\\endif\n"
)


def apply(args):
    work = private_dir(args.work_dir)
    state_path = work / 'state.json'
    state = json.loads(state_path.read_text(encoding='utf-8'))
    discovery = json.loads((work / 'discovery.json').read_text(encoding='utf-8'))
    owner_dir = work / 'owner-sql'
    workspace_vars = [('workspace_id', state['workspace_id']), ('team_id', state['team_id']),
                      ('team_name', discovery.get('team_name', '')),
                      ('private_enabled', 'true' if state['private_enabled'] else 'false')]
    steps = [('workspace', 'workspace.sql', 'workspace.sql', workspace_vars),
             ('channels', 'dry.sql', 'apply.sql', []),
             ('admissions', 'admissions-dry.sql', 'admissions-apply.sql', []),
             ('enable', None, None, [('workspace_id', state['workspace_id'])])]
    for name, dry, real, variables in steps:
        if name in state['applied']:
            continue
        if name == 'enable':
            sql_dry = sql_real = ENABLE_SQL
        else:
            sql_dry = (owner_dir / dry).read_text(encoding='utf-8')
            sql_real = (owner_dir / real).read_text(encoding='utf-8')
        psql(args.owner_url_file, sql_dry, cwd=owner_dir, variables=variables + [('apply', '0')])
        psql(args.owner_url_file, sql_real, cwd=owner_dir, variables=variables + [('apply', '1')])
        state['applied'].append(name)
        write_private(state_path, json_bytes(state), replace=True)
        say('applied', step=name)
    counts = psql(args.owner_url_file,
                  "SELECT (SELECT count(*) FROM channels) || ',' || (SELECT count(*) FROM collection_targets WHERE enabled)"
                  " || ',' || (SELECT count(*) FROM public_collection_target_admissions WHERE fresh_until > now())")
    channels_n, targets_n, admissions_n = map(int, counts.split(','))
    say('done', channels=channels_n, enabled_targets=targets_n, fresh_admissions=admissions_n)


# --- renew ------------------------------------------------------------------------------------

RENEW_DUE_HOURS = 96


def channel_still_admitted(token, slack_id, kind):
    try:
        info = slack_call(token, 'conversations.info', {'channel': slack_id}).get('channel') or {}
    except Stop:
        return False
    return (info.get('is_member') is True and not info.get('is_archived')
            and not (info.get('is_shared') or info.get('is_ext_shared') or info.get('is_org_shared'))
            and detect_new_channels.shape_kind(info) == kind)


def renew(args):
    """admission の最短の期限が 96 時間以内なら、Slack で参加を確かめて 7 日延ばす。"""
    work = private_dir(args.work_dir)
    state = json.loads((work / 'state.json').read_text(encoding='utf-8'))
    hours = psql(args.owner_url_file,
                 "SELECT COALESCE(EXTRACT(EPOCH FROM min(fresh_until) - now()) / 3600, -1)::int"
                 " FROM public_collection_target_admissions")
    if not args.force and int(hours) > RENEW_DUE_HOURS:
        say('not_due', hours_left=int(hours))
        return
    discovery = json.loads((work / 'discovery.json').read_text(encoding='utf-8'))
    token = read_secret(args.token_file)
    now = dt.datetime.now(dt.timezone.utc).replace(microsecond=0)
    confirmed = []
    for channel in discovery['channels']:
        if channel_still_admitted(token, channel['id'], channel['kind']):
            confirmed.append(channel['id'])
        time.sleep(PAGE_PAUSE_SECONDS)
    if not confirmed:
        raise Stop('参加を確かめられたチャンネルがありません')
    out = private_dir(work / f'renew-{now.strftime("%Y%m%dT%H%M%SZ")}')
    targets = {'slack_channel_ids': confirmed}
    facts = {'version': 1, 'collection_plan_sha256': state['plan_sha256'],
             'channels': {sid: {'ordinary_public': True, 'collector_member': True} for sid in confirmed}}
    write_private(out / 'targets.json', json_bytes(targets))
    write_private(out / 'facts.json', json_bytes(facts))
    plan = work / 'plan' / 'public-collection-plan.json'
    sql_dir = private_dir(out / 'sql')
    run_tool('renew_public_admission.py', [
        '--plan', str(plan), '--plan-sha256', state['plan_sha256'],
        '--targets', str(out / 'targets.json'), '--targets-sha256', sha256_file(out / 'targets.json'),
        '--facts', str(out / 'facts.json'), '--facts-sha256', sha256_file(out / 'facts.json'),
        '--checked-at', utc_text(now), '--out-dir', str(sql_dir),
    ])
    psql(args.owner_url_file, (sql_dir / 'renewal-dry.sql').read_text(encoding='utf-8'), cwd=sql_dir)
    psql(args.owner_url_file, (sql_dir / 'renewal-apply.sql').read_text(encoding='utf-8'), cwd=sql_dir)
    say('renewed', renewed=len(confirmed), skipped=len(discovery['channels']) - len(confirmed))


def build_parser():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument('--work-dir', default='/var/lib/slacklogger/bootstrap')
    parser.add_argument('--secrets-dir', default='/var/lib/slacklogger/secrets')
    parser.add_argument('--config-dir', default='/var/lib/slacklogger/config')
    parser.add_argument('--token-file', default='/var/lib/slacklogger/secrets/slack-bot-token')
    parser.add_argument('--owner-url-file', default='/var/lib/slacklogger/secrets/db-owner.url')
    sub = parser.add_subparsers(dest='command', required=True)
    sub.add_parser('discover')
    gen = sub.add_parser('generate')
    gen.add_argument('--public-origin', required=True, help='利用者が開く https の origin')
    gen.add_argument('--web-port', type=int, default=8086)
    gen.add_argument('--history-days', type=int, default=HISTORY_DAYS_DEFAULT,
                     help='過去ログを取りに行く日数（無料プランは Slack 側が約 90 日まで）')
    sub.add_parser('apply')
    ren = sub.add_parser('renew')
    ren.add_argument('--force', action='store_true', help='期限が遠くても延ばす')
    return parser


def main(argv=None):
    args = build_parser().parse_args(argv)
    try:
        {'discover': discover, 'generate': generate, 'apply': apply, 'renew': renew}[args.command](args)
    except Stop as error:
        print(f'workspace_bootstrap: {error}', file=sys.stderr)
        return 2
    return 0


if __name__ == '__main__':
    sys.exit(main())
