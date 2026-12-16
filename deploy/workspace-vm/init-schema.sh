#!/usr/bin/env bash
# setup-db.sh の後に、利用者 slacklogger で1回だけ実行する。
# migration を所有者で当て、grants.sql で各 worker の権限を付ける。
#   sudo -u slacklogger deploy/workspace-vm/init-schema.sh /var/lib/slacklogger/bin
set -euo pipefail

BIN_DIR=${1:?実行ファイルのディレクトリ（slacklogger のあるところ）を指定してください}
HERE=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)
SECRETS=/var/lib/slacklogger/secrets
OWNER_URL_FILE=$SECRETS/db-owner.url

[[ -x $BIN_DIR/slacklogger ]] || { echo "init-schema: $BIN_DIR/slacklogger がありません" >&2; exit 1; }
[[ -r $OWNER_URL_FILE ]] || { echo "init-schema: $OWNER_URL_FILE を読めません（setup-db.sh を先に実行）" >&2; exit 1; }

owner_url=$(<"$OWNER_URL_FILE")
# migration は production-k22 の入口で、所有者の接続だけを受け付ける。
SLACKLOGGER_MODE=production-k22 MIGRATION_DATABASE_URL=$owner_url "$BIN_DIR/slacklogger" migrate
psql "$owner_url" -X -q -v ON_ERROR_STOP=1 -f "$HERE/grants.sql"
echo "init-schema: migration と権限の付与を終えました"
