#!/usr/bin/env python3
"""収集（DB）が記録した添付から、NixOS の取得処理（fetcher）用の worklist を作る。WSL で実行する。
DB は読み取りのみ。URL は files.info（トークンは WSL のファイルから読む）で引く。標準出力は件数だけ。
使い方: make_worklist.py --since 2026-09-20 --out <0600 の出力> [--skip-ids <既に取得済みの一覧>]
取得済みの一覧は、1 行に「file_id」か「file_id 保存した大きさ」。大きさを書いた添付は、DB の大きさが違えば取得リストに入れる。"""
import argparse, http.client, json, os, subprocess, sys, time, urllib.parse
ENV = '/home/slackdev/.config/slacklogger/public/public-collector.env'
def env(name):
    for line in open(ENV):
        if line.startswith(name + '='):
            return line.split('=', 1)[1].strip().strip('"\'')
    raise SystemExit('env_missing')
# 添付と投稿の紐づけ。編集で記録から外れた添付の紐づけは message_detached_files に移る。画面には出ないが、本体は取る。
# この表が無い DB（収集の移行の前）では message_files だけを読む。
LINKS = 'message_files'
ALL_LINKS = ('(SELECT message_id, file_id FROM message_files UNION '
             'SELECT message_id, file_id FROM message_detached_files)')
HAS_DETACHED = "SELECT to_regclass('public.message_detached_files') IS NOT NULL;"
SQL = """BEGIN READ ONLY;
SELECT json_build_object('file_id', f.slack_file_id, 'name', f.name, 'mime', f.mime_type, 'size', f.size_bytes,
 'kind', c.kind, 'channel', c.slack_channel_id, 'ts', m.source_ts, 'thread', m.thread_root_ts,
 'user', m.author_slack_user_id, 'month', to_char(m.created_at AT TIME ZONE 'Asia/Tokyo','YYYY-MM'))::text
FROM files f JOIN %s mf ON mf.file_id=f.id JOIN messages m ON m.id=mf.message_id JOIN channels c ON c.id=m.channel_id
WHERE m.created_at >= %s ORDER BY m.created_at;
ROLLBACK;"""
def query(sql):
    out = subprocess.run(['psql', env('DATABASE_URL'), '-X', '-q', '-A', '-t', '-c', sql],
                         capture_output=True, text=True, timeout=120)
    if out.returncode != 0:
        # 失敗を空の一覧にすると、未取得なしの成功と区別できない。psql の文は接続先を含みうるので出さない。
        raise SystemExit('db_query_failed')
    return out.stdout
def read_saved(path):
    """取得済みの一覧を {file_id: 保存した大きさ。書いていなければ None} にする。"""
    saved = {}
    with open(path) as f:
        for line in f:
            parts = line.split()
            if parts:
                saved[parts[0]] = int(parts[1]) if len(parts) > 1 else None
    return saved
def main():
    p = argparse.ArgumentParser(); p.add_argument('--since', required=True); p.add_argument('--out', required=True)
    p.add_argument('--skip-ids'); p.add_argument('--pace', type=float, default=0.7); a = p.parse_args()
    time.strptime(a.since, '%Y-%m-%d')
    links = ALL_LINKS if query(HAS_DETACHED).strip() == 't' else LINKS
    rows = [json.loads(l) for l in query(SQL % (links, "'" + a.since + "'")).splitlines() if l.startswith('{')]
    saved = read_saved(a.skip_ids) if a.skip_ids else {}
    files = {}
    for r in rows:
        e = files.setdefault(r['file_id'], {'first': r, 'refs': []})
        e['refs'].append({'channel_id': r['channel'], 'channel_id_db_check': None, 'channel_id_source': 'collector_db',
                          'channel_id_unfilled_reason': None, 'channel_name': None, 'db_join': {}, 'message_ts': r['ts'],
                          'permalink': None, 'source_ref': {'kind': r['kind']}, 'state': 'db', 'thread_ts': r['thread'], 'user': r['user']})
    token = open(env('SLACKLOGGER_SLACK_TOKEN_FILE')).read().strip()
    stats = {'files': len(files), 'skipped_done': 0, 'size_changed': 0, 'with_url': 0, 'no_url': 0, 'api_error': 0,
             'private': 0}
    fd = os.open(a.out, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    conn = [None]
    with os.fdopen(fd, 'w') as w:
        for n, (fid, e) in enumerate(files.items()):
            r = e['first']; url = None; reason = None
            if fid in saved:
                if saved[fid] is None or r['size'] is None or r['size'] == saved[fid]:
                    stats['skipped_done'] += 1; continue
                stats['size_changed'] += 1
            for attempt in range(8):
                try:
                    if conn[0] is None:
                        conn[0] = http.client.HTTPSConnection('slack.com', timeout=6)
                    conn[0].request('GET', '/api/files.info?' + urllib.parse.urlencode({'file': fid}),
                                    headers={'Authorization': 'Bearer ' + token, 'Connection': 'keep-alive'})
                    resp = conn[0].getresponse(); body = resp.read()
                    if resp.status == 429:
                        time.sleep(int(resp.getheader('Retry-After', '30')) + 1); continue
                    if resp.status != 200:
                        reason = 'http_%d' % resp.status; break
                    d = json.loads(body)
                except Exception:
                    # 新規接続が時々タイムアウトする（WSL 側）。つなぎ直してすぐ再試行する。
                    try: conn[0] and conn[0].close()
                    except Exception: pass
                    conn[0] = None; stats['reconnects'] = stats.get('reconnects', 0) + 1; reason = 'network'; time.sleep(0.5); continue
                if d.get('ok'):
                    f = d.get('file') or {}
                    url = f.get('url_private_download') or f.get('url_private'); reason = None if url else 'no_url'
                else:
                    reason = 'api_' + str(d.get('error'))
                break
            stats['with_url' if url else ('no_url' if reason == 'no_url' else 'api_error')] += 1
            stats['private'] += r['kind'] == 'private'
            w.write(json.dumps({'declared_mime': r['mime'], 'declared_name': r['name'], 'declared_size': r['size'], 'file_id': fid,
                                'month': r['month'], 'priority': n, 'refs': e['refs'], 'skip_reason': reason, 'source': 'collector_db',
                                'url': url, 'visibility': 'visible', 'worklist_row_id': 'db:' + fid}, ensure_ascii=False) + '\n')
            w.flush(); time.sleep(a.pace)
    print(json.dumps(stats))
if __name__ == '__main__':
    main()
