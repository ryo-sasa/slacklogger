#!/bin/sh
# 監視役（AI、補助）。読み取り専用。実行は slack-attachment-monitor-ai.service（1時間ごと）から。
# 状況の要約と、一時停止の助言だけを作る。AI には書き込み・Bash・SSH を与えない。
# 一時停止するかどうかは monitor_apply.py が決定論的な条件で判断する。
#
# 注意: NixOS の Claude Code は利用者のログインが必要。未ログインなら、このスクリプトは失敗して何もしない。
# ログイン後に、systemctl --user enable --now slack-attachment-monitor-ai.timer で有効化する（承認後）。
set -eu

ROOT="${SLACK_ATTACH_ROOT:-$HOME/slack-attachments}"
CLAUDE_BIN="${CLAUDE_BIN:-claude}"
TS="$(date +%Y%m%d-%H%M%S)"
OUT="$ROOT/monitor/report-$TS.md"
PY="${PYTHON:-python3}"

mkdir -p "$ROOT/monitor"
cd "$ROOT"

PROMPT='あなたは添付ダウンロードの監視役です。読み取り専用で、次だけを読んでください:
- status.json（取得の状態）
- monitor/last_check.json（決定論的な判定の結果）
- logs/ の最新ファイルの末尾200行（種別の度数だけを見る）
blobs/ や manifest.jsonl や worklist は読まないこと。ID、URL、ファイル名、チャンネル名を報告に書かないこと。
報告は日本語で、次の順に短く書く: 1) 現在の状態 2) 懸念 3) 一時停止が必要か。
最後の行に、次の形式の1行だけを書く（JSONは1行、他の文字を付けない）:
VERDICT: {"verdict": "ok"|"warn"|"pause", "reason": "短い理由"}'

# AI に与える道具は読み取りだけ。書き込み・実行・ネットワークは禁止する。
if ! "$CLAUDE_BIN" -p --model haiku \
    --allowedTools "Read,Grep,Glob" \
    --disallowedTools "Bash,Edit,Write,NotebookEdit,WebFetch,WebSearch" \
    "$PROMPT" > "$OUT.tmp" 2> "$OUT.err"; then
  echo "claude の実行に失敗した（ログイン状態を確認する）" >&2
  rm -f "$OUT.tmp"
  exit 1
fi
mv "$OUT.tmp" "$OUT"
rm -f "$OUT.err"

"$PY" "$ROOT/code/monitor_apply.py" --root "$ROOT" --from-report "$OUT"
