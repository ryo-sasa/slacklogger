#!/bin/sh
# 週 1 回の照合。07PC の保存先は、サービス用の鍵で全件を読み戻して照合する（合った行の
# verified_at が更新される）。NixOS の写しは、台帳の一覧と照合して復旧用の鍵で全件を
# 復号する。片方が失敗しても、もう片方は実行する。標準出力は件数と区分だけ。
set -u
: "${SLACK_ATTACH_REMOTE_COMMAND:?slacklogger-attachments の実行の指定が必要}"
HERE=$(cd -- "$(dirname -- "$0")" && pwd -P)
HOST=${SLACK_ATTACH_REMOTE_HOST:-slacklogger-wsl}
ERRORS=$(mktemp) || exit 1
trap 'rm -f "$ERRORS"' EXIT INT TERM

status=0
code=0
ssh -n -o BatchMode=yes -o ConnectTimeout=20 "$HOST" "$SLACK_ATTACH_REMOTE_COMMAND verify" \
    2> "$ERRORS" || code=$?
# ssh の標準エラーは接続先を含むので、slacklogger-attachments の区分の行だけを出す。
grep -E '^attachments_[a-z0-9_ ]{1,120}$' "$ERRORS" >&2 || :
if [ "$code" -ne 0 ]; then
    printf 'weekly: store_verify_exit=%s\n' "$code"
    status=1
fi
code=0
sh "$HERE/verify_copy.sh" || code=$?
if [ "$code" -ne 0 ]; then
    printf 'weekly: copy_verify_exit=%s\n' "$code"
    status=1
fi
exit "$status"
