#!/bin/sh
# NixOS の取得の結果を暗号化し、07PC の受け取り場所へ送って取り込む。
# 暗号化に失敗したら送らない。送るのは、一覧にあって、まだ取り込みに成功していない暗号文だけ。
# 取り込みが成功したときだけ、今回送った受け取り場所の写しと import.jsonl（file ID と
# 平文の指紋を含む）を消し、sent.list に記録する。続けて、07PC が保存した暗号文を
# 暗号化の出力から写しの置き場へ移し（move_staged.sh）、1 年を過ぎた配信の記録を
# 消す。07PC の保存先と NixOS の暗号文は消さない。標準出力は件数だけ。ssh と rsync の
# 標準エラーはパスや接続先を含むので捨て、区分と終了コードだけを出す。
# slacklogger-attachments の区分の行は標準エラーに残す。
#
# 記録 3 ファイルの写しは週 1 回だけ保存する。SLACK_ATTACH_RECORDS=now なら今の記録を保存する。
# 取得の実行中は送りを始めない。SLACK_ATTACH_FETCH_WAIT 秒（既定 3600）まで待つ。
#
# 07PC の保存先の本体が失われるか壊れると、次の取り込みが failed になる。台帳にある
# 本体は送り直しても置き直されない。手順書 §9 で扱う。
set -eu
umask 077
: "${SERVICE_RECIPIENT:?サービス用の公開鍵のファイルが必要}"
: "${RECOVERY_RECIPIENT:?復旧用の公開鍵のファイルが必要}"
: "${KEY_VERSION:?鍵の版が必要}"
: "${SLACK_ATTACH_REMOTE_COMMAND:?slacklogger-attachments の実行の指定が必要}"
# 実体のパスにする。実行の途中で current が切り替わっても、同じ版を使う。
HERE=$(cd -- "$(dirname -- "$0")" && pwd -P)
SOURCE=${SLACK_ATTACH_ROOT:-$HOME/slack-attachments}
STAGING=${SLACK_ATTACH_ENCRYPTED:-$HOME/slack-attachments-encrypted}
COPY=${SLACK_ATTACH_COPY:-$HOME/slack-attachments-copy}
HOST=${SLACK_ATTACH_REMOTE_HOST:-slacklogger-wsl}
INCOMING=${SLACK_ATTACH_INCOMING:-/srv/slacklogger/attachments-incoming}
RSYNC_RSH=${RSYNC_RSH:-ssh -o BatchMode=yes -o ConnectTimeout=20}
export RSYNC_RSH
# 受け取り場所は、遠隔の shell にそのまま渡せる絶対パスだけにする。
case $INCOMING in
    /*) ;;
    *) echo 'send: error=incoming_path_invalid' >&2; exit 2 ;;
esac
case $INCOMING in
    *[!A-Za-z0-9/._-]*|*..*) echo 'send: error=incoming_path_invalid' >&2; exit 2 ;;
esac
# 容量の監視は k22 と ledger-test の合計に上限があり、超えると収集と DB を止める。
case $INCOMING/ in
    /srv/slacklogger/k22/*|/srv/slacklogger/ledger-test/*)
        echo 'send: error=incoming_path_monitored' >&2; exit 2 ;;
esac

# 標準エラーは、slacklogger-attachments の固定の区分の行だけを残す。
remote() {
    code=0
    ssh -o BatchMode=yes -o ConnectTimeout=20 "$HOST" "$@" 2> "$WORK/remote-errors" || code=$?
    grep -E '^attachments_[a-z0-9_ ]{1,120}$' "$WORK/remote-errors" >&2 || :
    return "$code"
}

# 取得は実行中、control/fetcher.lock を排他でロックする。外れるまで待つ。送りの間は
# ロックを持たない。持つと、その間に始まった取得は取らずに正常終了する。
FETCH_LOCK=$SOURCE/control/fetcher.lock
if [ -e "$FETCH_LOCK" ] && ! flock -s -w "${SLACK_ATTACH_FETCH_WAIT:-3600}" "$FETCH_LOCK" true; then
    echo 'send: error=fetch_running' >&2
    exit 1
fi

python3 -I -B "$HERE/encrypt_for_import.py" --source "$SOURCE" --out "$STAGING" \
    --copy "$COPY" \
    --service-recipient "$SERVICE_RECIPIENT" --recovery-recipient "$RECOVERY_RECIPIENT" \
    --key-version "$KEY_VERSION" --records "${SLACK_ATTACH_RECORDS:-weekly}" --age "${AGE:-age}"

WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT INT TERM
SENT=$STAGING/sent.list
touch "$SENT"
python3 -I -B -c 'import json, sys
for line in open(sys.argv[1], encoding="utf-8"):
    row = json.loads(line)
    if row.get("type") == "object":
        print("%s/%s.age" % (row["object_ref"][:2], row["object_ref"]))' \
    "$STAGING/import.jsonl" > "$WORK/listed"
LC_ALL=C sort -u "$WORK/listed" > "$WORK/all"
LC_ALL=C sort -u "$SENT" > "$WORK/sent"
LC_ALL=C comm -23 "$WORK/all" "$WORK/sent" > "$WORK/unsent"
# 出力にあるものだけを送る。写しの置き場へ移した分は、07PC の台帳にある。
while IFS= read -r name; do
    if [ -f "$STAGING/objects/$name" ]; then
        printf '%s\n' "$name"
    fi
done < "$WORK/unsent" > "$WORK/new"
printf 'send: objects=%s new=%s\n' "$(wc -l < "$WORK/all")" "$(wc -l < "$WORK/new")"

# 07PC の slacklogger-attachments の出力はそのまま出す。区分だけを出すコマンドである。
quiet() {
    step=$1
    shift
    "$@" 2>/dev/null || {
        printf 'send: error=%s exit=%s\n' "$step" "$?" >&2
        exit 1
    }
}

quiet incoming ssh -o BatchMode=yes -o ConnectTimeout=20 "$HOST" "mkdir -p '$INCOMING/objects'" < /dev/null
quiet rsync_objects rsync -rt --ignore-existing --chmod=D700,F600 --files-from="$WORK/new" \
    "$STAGING/objects/" "$HOST:$INCOMING/objects/"
# 一覧は本体の後に置き換える。
quiet rsync_list rsync -t --chmod=F600 "$STAGING/import.jsonl" "$HOST:$INCOMING/import.jsonl"

status=0
remote "$SLACK_ATTACH_REMOTE_COMMAND import --source '$INCOMING'" < /dev/null || status=$?
if [ "$status" -ne 0 ]; then
    printf 'send: import_exit=%s incoming=kept\n' "$status"
    exit "$status"
fi
# 取り込みに成功した写しだけを消す。名前は暗号化の出力の形に限る。
if grep -Evq '^[0-9a-f]{2}/[0-9a-f-]{36}\.age$' "$WORK/new"; then
    echo 'send: error=object_name_invalid' >&2
    exit 1
fi
quiet cleanup ssh -o BatchMode=yes -o ConnectTimeout=20 "$HOST" \
    "cd '$INCOMING/objects' && xargs -r rm -f --" < "$WORK/new"
quiet cleanup_list ssh -o BatchMode=yes -o ConnectTimeout=20 "$HOST" \
    "rm -f -- '$INCOMING/import.jsonl'" < /dev/null
# 取り込みが合格したので、一覧の暗号文は全部 07PC の台帳にある。
cat "$WORK/unsent" "$WORK/sent" | LC_ALL=C sort -u > "$SENT.part"
mv "$SENT.part" "$SENT"
echo 'send: import_exit=0 incoming=cleared'

# 07PC が保存を確かめた後に移す。失敗しても、配信の記録の整理は行う。
move=0
sh "$HERE/move_staged.sh" || move=$?
if [ "$move" -ne 0 ]; then
    printf 'send: move_exit=%s\n' "$move"
fi
prune=0
remote "$SLACK_ATTACH_REMOTE_COMMAND prune-access-log" < /dev/null || prune=$?
if [ "$prune" -ne 0 ]; then
    printf 'send: prune_exit=%s\n' "$prune"
fi
if [ "$move" -ne 0 ] || [ "$prune" -ne 0 ]; then
    exit 1
fi
