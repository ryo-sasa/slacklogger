#!/bin/sh
# 置き場の group に入っていないプロセスと、持ち主が違うディレクトリを実際に作り、archive-objects の扱いを確かめる。
# ホストの root は要らない。unshare の user namespace と mount namespace で、/etc/subuid と /etc/subgid の ID を使う。
# tmpfs は namespace の中の /tmp にだけ重ねるので、ホストには何も残らない。
# 使い方: sh foreign_group_namespace.sh <archive-objects の単体試験の実行ファイル>
#         実行ファイルの場所は cargo test -p archive-objects --no-run が表示する。
set -eu
[ $# -eq 1 ] && [ -x "$1" ] || { echo 'usage: foreign_group_namespace.sh <test binary>' >&2; exit 2; }
exec unshare --user --map-root-user --map-auto --mount sh -eu -c '
  # 実行ファイルが /tmp の下にあっても読めるように、重ねる前に開く。
  exec 3<"$1"
  mount -t tmpfs -o mode=755 tmpfs /tmp
  cat <&3 >/tmp/tests
  exec 3<&-
  chmod 755 /tmp/tests
  umask 077
  # 置き場は uid 1、group 2、2750。
  for name in outsider member foreign_owner; do
    mkdir "/tmp/$name"
    chown 1:2 "/tmp/$name"
    chmod 2750 "/tmp/$name"
  done
  # 権限と group は置き場と同じで、持ち主だけが違うディレクトリ。
  directory=/tmp/foreign_owner/00000000-0000-0000-0000-000000000001
  mkdir "$directory"
  chown 3:2 "$directory"
  chmod 2750 "$directory"
  cd /tmp
  run() {
    name=$1 expect=$2
    shift 2
    printf "case=%s expect=%s\n" "$name" "$expect"
    setpriv --reuid=1 --regid=1 "$@" env SLACKLOGGER_SHARED_ROOT="/tmp/$name" \
      SLACKLOGGER_SHARED_EXPECT="$expect" /tmp/tests --exact --ignored \
      root::tests::shared_root_in_a_prepared_namespace --quiet
  }
  run outsider refused --clear-groups
  run member stored --groups=2
  run foreign_owner refused --groups=2
' sh "$1"
