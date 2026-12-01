#!/bin/sh
# 07PC の添付の暗号文のうち、NixOS に無い分だけを写しの置き場へ写す。先に、07PC が
# 保存した暗号化の出力を写しの置き場へ移す（move_staged.sh）。その後は新しいファイル
# だけを写し、写し先の上書きと削除はしない（--ignore-existing、--delete なし）。07PC で
# 本体が消えたり壊れたりしても、写しは残る。SLACK_ATTACH_NAS があれば、NixOS の写し
# から NAS へも同じ条件で写す。標準出力は件数だけ。
#
# 移す処理で台帳と合わない暗号文があった場合は、07PC の版が写せるので写しを続け、最後に
# 失敗にする。移す処理ができなかった場合は、何も写さない。写すと、NixOS にある暗号文を
# もう 1 つ作ることがある。
set -eu
umask 077
HERE=$(cd -- "$(dirname -- "$0")" && pwd -P)
SOURCE=${SLACK_ATTACH_REMOTE:-slacklogger-wsl:/srv/slacklogger/attachments/}
COPY=${SLACK_ATTACH_COPY:-$HOME/slack-attachments-copy}
COPY=${COPY%/}

mirror() {
    mkdir -p "$2"
    # 書きかけの一時ファイル（. で始まる名前）は写さない。rsync の標準エラーは
    # workspace の UUID を含むパスを出すので捨て、終了コードだけを残す。
    rsync -rt --ignore-existing --exclude='.*' --exclude='*.damaged-*' --chmod=D700,F600 \
        "$1" "$2/" 2>/dev/null || {
        printf 'copy: target=%s error=rsync exit=%s\n' "$3" "$?" >&2
        exit 1
    }
    printf 'copy: target=%s objects=%s\n' "$3" "$(find "$2" -type f -name '*.age' | wc -l)"
}

RSYNC_RSH=${RSYNC_RSH:-ssh -o BatchMode=yes -o ConnectTimeout=20}
export RSYNC_RSH

moved=0
sh "$HERE/move_staged.sh" || moved=$?
case $moved in
    0 | 3) ;;
    *)
        echo 'copy: error=move_failed' >&2
        exit 1
        ;;
esac
mkdir -p "$COPY"
# 移す処理と同時には写さない。
exec 9>>"$COPY.lock"
flock -w "${SLACK_ATTACH_LOCK_WAIT:-3600}" 9 || {
    echo 'copy: error=copy_busy' >&2
    exit 1
}
mirror "$SOURCE" "$COPY" local
if [ -n "${SLACK_ATTACH_NAS:-}" ]; then
    # NAS の置き場が無いときは、空のディレクトリを作って写したことにしない。
    test -d "$SLACK_ATTACH_NAS" || { echo 'copy: target=nas error=unavailable' >&2; exit 1; }
    mirror "$COPY/" "$SLACK_ATTACH_NAS" nas
fi
if [ "$moved" -ne 0 ]; then
    echo 'copy: error=move_mismatch' >&2
    exit 1
fi
