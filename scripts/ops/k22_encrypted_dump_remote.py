#!/usr/bin/env python3
"""07PC（本番の WSL）で動く側。`k22_encrypted_dump.py dump` が ssh の標準入力で渡す。直接は実行しない。

- 標準出力は pg_dump の custom 形式そのもの（それ以外は何も出さない）。
- 標準エラーは進捗とマニフェスト（表名と件数だけ）。`k22_encrypted_dump.py` が読む。
- 1 つのセッションが REPEATABLE READ READ ONLY でスナップショットを書き出し、同じセッションで全表の
  count(*) を取る。そのセッションを開いたまま `pg_dump --snapshot` を走らせ、終わったら ROLLBACK する。
  DB は読み取りだけ。ファイルは作らない。
- 接続は所有者のソケット（パスワードなし）。`slacklogger_backup_ro` は本番の DB に無い。
"""
import os
import subprocess
import sys
import time

PG_BIN = os.environ.get('K22_DUMP_PG_BIN', '/srv/slacklogger/lab/postgres17/bin')
URL = os.environ.get(
    'K22_DUMP_URL',
    'postgres://slacklogger_owner@%2Fsrv%2Fslacklogger%2Fk22%2Fsocket:55434/slacklogger_k22')
END = '@@END@@'


def err(*parts):
    print(*parts, file=sys.stderr, flush=True)


def stamp(phase):
    err('TIME|%s|%.3f' % (phase, time.time()))


def ident(name):
    return '"' + name.replace('"', '""') + '"'


def main():
    env = dict(os.environ, PGCONNECT_TIMEOUT='15', PGAPPNAME='slacklogger-backup-snapshot')
    psql = subprocess.Popen(
        [PG_BIN + '/psql', URL, '-X', '-q', '-A', '-t', '-F', '|', '-v', 'ON_ERROR_STOP=1', '-w'],
        stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=sys.stderr, text=True, bufsize=1, env=env)

    def run_sql(sql):
        psql.stdin.write(sql.rstrip() + '\n\\echo ' + END + '\n')
        psql.stdin.flush()
        lines = []
        while True:
            line = psql.stdout.readline()
            if line == '':
                raise SystemExit('psql ended unexpectedly')
            line = line.rstrip('\n')
            if line == END:
                return lines
            lines.append(line)

    def one(lines, prefix):
        for line in lines:
            if line.startswith(prefix + '|'):
                return line[len(prefix) + 1:]
        raise SystemExit('missing ' + prefix)

    stamp('session_start')
    run_sql('BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY;')
    snap = one(run_sql("SELECT 'SNAP|' || pg_export_snapshot();"), 'SNAP')
    info = run_sql(
        "SELECT 'SNAPTIME|' || to_char(clock_timestamp() AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS\"Z\"');"
        "SELECT 'VERSION|' || current_setting('server_version');"
        "SELECT 'DBBYTES|' || pg_database_size(current_database());"
        "SELECT 'IDLE_TX_TIMEOUT|' || current_setting('idle_in_transaction_session_timeout');"
        "SELECT 'STMT_TIMEOUT|' || current_setting('statement_timeout');"
        "SELECT 'TXN_READ_ONLY|' || current_setting('transaction_read_only');")
    for line in info:
        err(line)
    stamp('snapshot_exported')
    tables = [ln for ln in run_sql(
        "SELECT 'TBL|' || n.nspname || '|' || c.relname "
        "FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace "
        "WHERE c.relkind IN ('r', 'p') AND n.nspname !~ '^(pg_|information_schema)' ORDER BY 1;")
        if ln.startswith('TBL|')]
    parts = []
    for ln in tables:
        _, nsp, rel = ln.split('|', 2)
        parts.append("SELECT 'CNT|%s.%s|' || count(*) FROM %s.%s" % (
            nsp, rel.replace("'", "''"), ident(nsp), ident(rel)))
    counts = run_sql(' UNION ALL '.join(parts) + ' ORDER BY 1;') if parts else []
    for line in counts:
        err(line)
    err('COUNT_TABLES|%d' % len(counts))
    stamp('counts_done')

    dump = subprocess.Popen(
        [PG_BIN + '/pg_dump', '--format=custom', '--snapshot=' + snap, '--lock-wait-timeout=60s', '-w',
         '--dbname=' + URL],
        stdin=subprocess.DEVNULL, stdout=sys.stdout.fileno(), stderr=sys.stderr, env=env)
    rc_dump = dump.wait()
    stamp('dump_done')
    err('DUMP_RC|%d' % rc_dump)

    run_sql('ROLLBACK;')
    psql.stdin.write('\\q\n')
    psql.stdin.flush()
    rc_psql = psql.wait()
    stamp('session_closed')
    err('PSQL_RC|%d' % rc_psql)
    return 0 if rc_dump == 0 and rc_psql == 0 else 1


if __name__ == '__main__':
    sys.exit(main())
