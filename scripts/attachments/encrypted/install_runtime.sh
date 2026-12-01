#!/bin/sh
# 指定したコミットの scripts/attachments/encrypted を固定の場所に写し、current を
# それに切り替える。systemd の unit は current から実行するので、作業中の checkout を
# 変えても、実行される版は変わらない。写しは読み取り専用にし、前の版は残す。
#
# 使い方: install_runtime.sh コミット
# 戻すときは、前のコミットを指定してもう一度実行する。
set -eu
umask 077
[ $# -eq 1 ] || { echo 'usage: install_runtime.sh commit' >&2; exit 2; }
REPO=${SLACK_ATTACH_REPO:-$(cd -- "$(dirname -- "$0")/../../.." && pwd -P)}
BASE=${SLACK_ATTACH_RUNTIME:-$HOME/.local/share/slacklogger-attachments}
COMMIT=$(git -C "$REPO" rev-parse --verify --quiet "$1^{commit}") || {
    echo 'install: error=commit_not_found' >&2
    exit 2
}
DEST=$BASE/$COMMIT
mkdir -p "$BASE"
if [ ! -e "$DEST" ]; then
    WORK=$(mktemp -d "$BASE/.install.XXXXXX")
    trap 'chmod -R u+w "$WORK" 2>/dev/null; rm -rf "$WORK"' EXIT INT TERM
    git -C "$REPO" archive --format=tar --output="$WORK/.archive.tar" \
        "$COMMIT" scripts/attachments/encrypted
    tar -xf "$WORK/.archive.tar" -C "$WORK" --strip-components=3
    rm "$WORK/.archive.tar"
    printf '%s\n' "$COMMIT" > "$WORK/COMMIT"
    (cd "$WORK" && sha256sum -- * > .sums && mv .sums SHA256SUMS)
    chmod 400 "$WORK"/*
    chmod 500 "$WORK"
    mv -T "$WORK" "$DEST"
    trap - EXIT INT TERM
fi
(cd "$DEST" && sha256sum --quiet --strict -c SHA256SUMS > /dev/null 2>&1) || {
    echo 'install: error=runtime_modified' >&2
    exit 1
}
ln -s "$COMMIT" "$BASE/.current.$$"
mv -T "$BASE/.current.$$" "$BASE/current"
printf 'install: commit=%s files=%s\n' "$COMMIT" "$(wc -l < "$DEST/SHA256SUMS")"
