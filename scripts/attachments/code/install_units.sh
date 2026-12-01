#!/bin/sh
# systemd ユニットを ~/.config/systemd/user/ に置く（@PYTHON@ を実パスに置き換える）。
# 起動・有効化・daemon-reload はしない。有効化は利用者の承認後に、README の手順で行う。
set -eu
ROOT="${SLACK_ATTACH_ROOT:-$HOME/slack-attachments}"
PY="${PYTHON:-/nix/store/0zrvi5bnmlnkvk5wwcvhcc13kn5daw2k-python3-3.14.7-env/bin/python3}"
DEST="$HOME/.config/systemd/user"
[ -x "$PY" ] || { echo "python3 が見つからない: 環境変数 PYTHON で指定する" >&2; exit 1; }
mkdir -p "$DEST"
for f in "$ROOT"/systemd/*.service "$ROOT"/systemd/*.timer; do
  name="$(basename "$f")"
  sed "s#@PYTHON@#$PY#g" "$f" > "$DEST/$name.part"
  mv "$DEST/$name.part" "$DEST/$name"
  chmod 644 "$DEST/$name"
  echo "placed: $DEST/$name"
done
echo "起動・有効化はしていない。確認: systemd-analyze --user verify $DEST/slack-attachment-fetcher.service"
