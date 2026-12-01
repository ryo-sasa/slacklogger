#!/bin/sh
# 07PC の台帳の一覧を受け取り、NixOS の写しを照合する。一覧（平文の指紋と file ID を
# 含む）はパイプで渡し、ディスクに書かない。RECOVERY_IDENTITY の復旧用の鍵で全件を
# 復号して照合する。無ければ失敗する。鍵のファイルは age に渡すだけで、中身を表示しない。
#
# 使い方: verify_copy.sh [--ciphertext-only] [--source 取得ディレクトリ]
#   --ciphertext-only  復号せず、暗号文の指紋だけを比べる。
#   --source           取得ディレクトリの本体、file ID との対応、記録の写しが、
#                      すべて台帳にあることも確かめる。平文を消す前に使う。
#   --set-aside-damaged  台帳と合わない写しを、別の名前にして残す。消さない。
set -eu
: "${SLACK_ATTACH_REMOTE_COMMAND:?slacklogger-attachments の実行の指定が必要}"
HERE=$(cd -- "$(dirname -- "$0")" && pwd -P)
COPY=${SLACK_ATTACH_COPY:-$HOME/slack-attachments-copy}
HOST=${SLACK_ATTACH_REMOTE_HOST:-slacklogger-wsl}
case " $* " in
    *' --ciphertext-only '*) ;;
    *)
        if [ -z "${RECOVERY_IDENTITY:-}" ]; then
            echo 'verify-copy: error=recovery_identity_missing result=fail'
            exit 2
        fi
        set -- --identity "$RECOVERY_IDENTITY" "$@"
        ;;
esac
STATE=$(mktemp -d)
trap 'rm -rf "$STATE"' EXIT INT TERM

# ssh の終了を確かめるため、一覧の側の失敗を別に記録する。
{
    ssh -n -o BatchMode=yes -o ConnectTimeout=20 "$HOST" "$SLACK_ATTACH_REMOTE_COMMAND list" \
        2> "$STATE/remote-errors" || : > "$STATE/list-failed"
    # ssh の標準エラーは接続先を含むので、slacklogger-attachments の区分の行だけを出す。
    grep -E '^attachments_[a-z0-9_ ]{1,120}$' "$STATE/remote-errors" >&2 || :
} | python3 -I -B "$HERE/verify_copy.py" --root "$COPY" "$@"
if [ -e "$STATE/list-failed" ]; then
    echo 'verify-copy: error=list_command_failed result=fail'
    exit 1
fi
