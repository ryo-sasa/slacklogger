#!/usr/bin/env bash
# 用途: 展開の前に、WSL上で必要な機能（権限、名前空間、拡張の版、コマンドの有無）を読み取り専用で確認する。
# 使い方: WSL上で `SL_PG_HOME=<PostgreSQLのインストール先> bash scripts/ops/rollout-capabilities.sh`
# 環境変数:
#   SL_PG_HOME   * PostgreSQLのインストール先（share/extension/*.control を読む）
#   SL_BAO_BIN     OpenBao の実行ファイル（未指定なら PATH から探す）
# 出力: key=value の行。秘密値は出さない。何も変更しない。
# 注意: sudo -n -l は権限の有無を見るだけで、実行はしない。unshare は名前空間が作れるかを試すだけ。
set -euo pipefail

: "${SL_PG_HOME:?SL_PG_HOME を設定してください}"
RUNTIME_UID="$(id -u)"

printf 'namespace_probe_uid='
unshare --user --map-current-user --net --mount /usr/bin/id -u 2>/dev/null || printf 'unavailable\n'
printf 'sudo_systemd_run=%s\n' "$(sudo -n -l /usr/bin/systemd-run >/dev/null 2>&1 && printf yes || printf no)"
printf 'sudo_bash=%s\n' "$(sudo -n -l /bin/bash >/dev/null 2>&1 && printf yes || printf no)"
printf 'tde_control_version=%s\n' "$(awk -F "'" '/^default_version[[:space:]]*=/ {print $2}' "$SL_PG_HOME/share/extension/pg_tde.control" 2>/dev/null || true)"
printf 'vector_control_version=%s\n' "$(awk -F "'" '/^default_version[[:space:]]*=/ {print $2}' "$SL_PG_HOME/share/extension/vector.control" 2>/dev/null || true)"
for name in curl jq openssl unshare ip systemd-run; do
  printf 'command_%s=%s\n' "$name" "$(command -v "$name" || true)"
done
printf 'user_runtime_metadata=%s\n' "$(stat -c '%u:%g:%a' "/run/user/$RUNTIME_UID" 2>/dev/null || true)"
printf 'user_runtime_filesystem=%s\n' "$(stat -f -c '%T' "/run/user/$RUNTIME_UID" 2>/dev/null || true)"

bao_path="${SL_BAO_BIN:-$(command -v bao || true)}"
if [ -n "$bao_path" ] && [ -x "$bao_path" ]; then
  printf 'bao_binary=%s\n' "$bao_path"
else
  printf 'bao_binary=not_found\n'
fi
