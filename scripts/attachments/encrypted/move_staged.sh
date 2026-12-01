#!/bin/sh
# 07PC が保存した暗号文を、暗号化の出力から NixOS の写しの置き場へ移す。NixOS に持つ
# 暗号文は 1 つにする。07PC の台帳の一覧と名前・大きさ・指紋が合うものだけを改名で移し、
# 写しは作らず、写しの置き場のファイルは置き換えない。一覧（平文の指紋と file ID を
# 含む）はパイプで渡し、ディスクに書かない。標準出力は件数だけ。
#
# 使い方: move_staged.sh [--set-aside-damaged]
#   --set-aside-damaged  台帳と合わない暗号化の出力を、別の名前にして残す。消さない。
# 終了コード: 0 合格、3 台帳と合わない暗号文がある、そのほかは移せなかった。
set -eu
umask 077
HERE=$(cd -- "$(dirname -- "$0")" && pwd -P)
STAGING=${SLACK_ATTACH_ENCRYPTED:-$HOME/slack-attachments-encrypted}
COPY=${SLACK_ATTACH_COPY:-$HOME/slack-attachments-copy}
COPY=${COPY%/}
HOST=${SLACK_ATTACH_REMOTE_HOST:-slacklogger-wsl}
# 移すものがなければ、台帳を読まない。
if [ ! -d "$STAGING/objects" ] ||
    [ -z "$(find "$STAGING/objects" -type f -name '*.age' -print -quit)" ]; then
    echo 'move: staged=0 result=pass'
    exit 0
fi
: "${SLACK_ATTACH_REMOTE_COMMAND:?slacklogger-attachments の実行の指定が必要}"
mkdir -p "$COPY"
# 写しの取り込み（pull_copy.sh）と同時には動かさない。
exec 9>>"$COPY.lock"
flock -w "${SLACK_ATTACH_LOCK_WAIT:-3600}" 9 || {
    echo 'move: error=copy_busy' >&2
    exit 1
}
STATE=$(mktemp -d)
trap 'rm -rf "$STATE"' EXIT INT TERM

# ssh の終了を確かめるため、一覧の側の失敗を別に記録する。
code=0
{
    ssh -n -o BatchMode=yes -o ConnectTimeout=20 "$HOST" "$SLACK_ATTACH_REMOTE_COMMAND list" \
        2> "$STATE/remote-errors" || : > "$STATE/list-failed"
    # ssh の標準エラーは接続先を含むので、slacklogger-attachments の区分の行だけを出す。
    grep -E '^attachments_[a-z0-9_ ]{1,120}$' "$STATE/remote-errors" >&2 || :
} | python3 -I -B "$HERE/move_staged.py" --out "$STAGING" --copy "$COPY" "$@" || code=$?
if [ -e "$STATE/list-failed" ]; then
    echo 'move: error=list_command_failed' >&2
    exit 1
fi
exit "$code"
