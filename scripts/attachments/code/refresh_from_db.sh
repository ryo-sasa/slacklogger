#!/bin/sh
# 収集（WSL の DB）が記録した添付のうち、まだ保存していないものと、保存した後に大きさが変わったものを取りに行く
# （日次の timer から呼ぶ）。大きさが変わった版は別の本体として保存し、前の版の本体と記録は残る。
# 流れ: 取得済みの file_id と保存した大きさを WSL へ渡す → WSL の make_worklist.py が DB（読み取りのみ）と files.info で取得リストを作る
#       → リストを input/ に置く → fetcher.py が取得する。トークンは WSL 側だけが読む。標準出力は件数だけ。
# Slack の無料プランでは 90 日を過ぎた添付は取れなくなるため、止まったまま放置しない（monitor が見る）。
set -eu
umask 077
ROOT="${SLACK_ATTACH_ROOT:-$HOME/slack-attachments}"
PY="${PYTHON:-$HOME/.nix-profile/bin/python3}"
SINCE="${SINCE:-2026-08-01}"   # 収集の DB にある最古の月（2026-11-16 に 09-20 から変更。非公開の 8〜9 月分が漏れていた）。取得済みは飛ばすので、広く取っても増えるのは未取得分だけ
WSL=slacklogger-wsl
WDIR=attachment-worklist-db
STAMP="$(date +%Y%m%d-%H%M%S)"
OUT="$ROOT/input/worklist-db-$STAMP.jsonl"
SSH="ssh -o BatchMode=yes -o ConnectTimeout=20"
cd "$ROOT"
"$PY" - "$ROOT/manifest.jsonl" > "$ROOT/tmp/skip-$STAMP.ids" <<'PY'
import json, sys
last = {}
for line in open(sys.argv[1]):
    try: d = json.loads(line)
    except Exception: continue
    last[d.get('file_id')] = d
# 最後の結果が ok の添付を 1 行ずつ「file_id 保存した大きさ」で出す。
for file_id, row in last.items():
    if file_id and row.get('result') == 'ok':
        size = row.get('size_bytes')
        print(file_id if size is None else '%s %d' % (file_id, size))
PY
$SSH "$WSL" "umask 077; cat > $WDIR/skip-$STAMP.ids" < "$ROOT/tmp/skip-$STAMP.ids"
rm -f "$ROOT/tmp/skip-$STAMP.ids"
$SSH "$WSL" "python3 -I $WDIR/make_worklist.py --since $SINCE --skip-ids $WDIR/skip-$STAMP.ids --out $WDIR/out-$STAMP.jsonl"
$SSH "$WSL" "cat $WDIR/out-$STAMP.jsonl; rm -f $WDIR/out-$STAMP.jsonl $WDIR/skip-$STAMP.ids" > "$OUT.part"
mv "$OUT.part" "$OUT"
if [ ! -s "$OUT" ]; then
  rm -f "$OUT"; echo "new_items=0"; exit 0
fi
echo "new_items=$(wc -l < "$OUT")"
# 取得は、記録が ok や恒久的な失敗の添付を飛ばす。大きさが変わったものは、取り直しの一覧で指定する。
REFETCH="$ROOT/input/refetch-db-$STAMP.ids"
rm -f "$REFETCH"
"$PY" - "$ROOT/code" "$ROOT/manifest.jsonl" "$OUT" "$REFETCH" <<'PY'
import json, sys
sys.path.insert(0, sys.argv[1])
import attlib as L
saved, last = {}, {}
for line in open(sys.argv[2]):
    try: row = json.loads(line)
    except Exception: continue
    last[row.get('file_id')] = row
    if row.get('result') == 'ok': saved[row.get('file_id')] = row.get('size_bytes')
changed, refetch = 0, []
for line in open(sys.argv[3]):
    if not line.strip(): continue
    item = json.loads(line)
    file_id, size = item.get('file_id'), item.get('declared_size')
    if saved.get(file_id) is None or size is None or size == saved[file_id]: continue
    changed += 1
    row = last[file_id]
    if row.get('declared_size') == size:
        # この大きさは一度試した。恒久的な失敗は取り直さず、URL が無いままなら記録を増やさない。
        if row.get('result') == 'failed' and L.is_permanent(row.get('error_kind') or ''): continue
        if row.get('result') == 'skipped' and not item.get('url'): continue
    refetch.append(file_id)
if refetch:
    with open(sys.argv[4], 'w') as out: out.write(''.join(file_id + '\n' for file_id in refetch))
print('size_changed=%d refetch=%d' % (changed, len(refetch)))
PY
# 古い取得リスト（URL を含む）と取り直しの一覧は 14 日で消す。取得結果は manifest.jsonl に残る
find "$ROOT/input" \( -name 'worklist-db-*.jsonl' -o -name 'refetch-db-*.ids' \) -mtime +14 -delete
set --
if [ -s "$REFETCH" ]; then set -- --refetch-file-ids "$REFETCH"; fi
exec "$PY" "$ROOT/code/fetcher.py" --root "$ROOT" --worklist "$OUT" --no-canary "$@"
