#!/usr/bin/env bash
# 用途: 展開前のホスト状態を読み取り専用で確認する（ディスク空き・メモリ・ツールの版・unit状態・キャッシュの大きさ）。
# 使い方: 単独実行する場合は環境変数を設定して `bash scripts/ops/rollout-preflight.sh`。
#         Macから実行する場合は scripts/ops/rollout-preflight.cjs が、このファイルをssh経由で標準入力へ流す（この.shを直接インストールしない）。
# 環境変数（必須は *）:
#   SL_PG_HOME         * PostgreSQLのインストール先（bin/postgres と lib/ と share/ を含むディレクトリ）
#   SL_WINDOWS_MOUNT    Windowsドライブのマウント先（既定 /mnt/c。WSL以外では空きの測定を省略する）
#   SL_LINUX_FREE_PATH  Linux側の空きを測るパス（既定 $HOME）
#   SL_RUSTC            rustc の実行ファイル（既定 rustc）
#   SL_CACHE_ROOTS      キャッシュのルート（空白区切り。存在するものだけ記録する）
#   SL_UNITS            確認する system unit（空白区切り）
# 出力: key=value の行。秘密値・接続文字列は出さない。実行しない限り何も変更しない。
# 注意: 読み取りのみ。sudo -n は権限の有無の確認にだけ使い、昇格はしない。
set -euo pipefail

: "${SL_PG_HOME:?SL_PG_HOME を設定してください}"
WINDOWS_MOUNT="${SL_WINDOWS_MOUNT:-/mnt/c}"
LINUX_FREE_PATH="${SL_LINUX_FREE_PATH:-$HOME}"
RUSTC_BIN="${SL_RUSTC:-rustc}"

printf 'uid=%s\n' "$(id -u)"
printf 'kernel=%s\n' "$(uname -s)"
printf 'architecture=%s\n' "$(uname -m)"
if [ -d "$WINDOWS_MOUNT" ]; then
  printf 'windows_free_bytes=%s\n' "$(df -PB1 "$WINDOWS_MOUNT" | awk 'NR==2 {print $4}')"
fi
printf 'linux_free_bytes=%s\n' "$(df -PB1 "$LINUX_FREE_PATH" | awk 'NR==2 {print $4}')"
printf 'memory_available_kib=%s\n' "$(awk '/^MemAvailable:/ {print $2}' /proc/meminfo)"
printf 'rust_version=%s\n' "$("$RUSTC_BIN" --version 2>/dev/null || printf unavailable)"
printf 'postgres_version=%s\n' "$("$SL_PG_HOME/bin/postgres" --version 2>/dev/null || printf unavailable)"
printf 'tde_library_present=%s\n' "$([ -f "$SL_PG_HOME/lib/pg_tde.so" ] && printf yes || printf no)"
printf 'vector_library_present=%s\n' "$([ -f "$SL_PG_HOME/lib/vector.so" ] && printf yes || printf no)"
printf 'cloudflared_path=%s\n' "$(command -v cloudflared || true)"
printf 'node_path=%s\n' "$(command -v node || true)"
printf 'sudo_noninteractive=%s\n' "$(sudo -n true >/dev/null 2>&1 && printf yes || printf no)"

for root in ${SL_CACHE_ROOTS:-}; do
  if [ -d "$root" ] && [ ! -L "$root" ]; then
    printf 'cache_root=%s\n' "$root"
    printf 'cache_metadata=%s\n' "$(stat -c '%u:%g:%a' "$root")"
    printf 'cache_allocated_kib=%s\n' "$(du -sk "$root" | cut -f1)"
    find "$root" -mindepth 1 -maxdepth 1 -type d -printf 'cache_slot=%f\n' | sort
  fi
done

for unit in ${SL_UNITS:-}; do
  printf 'unit=%s\n' "$unit"
  systemctl show "$unit" --no-pager -p ActiveState -p SubState -p MainPID -p NRestarts
done

printf 'build_processes=%s\n' "$(ps -eo comm= | awk '$1 == "cargo" || $1 == "rustc" {count++} END {print count+0}')"
