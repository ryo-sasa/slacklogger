# 添付ダウンロードの運用手順（NixOS）

取得したデータと、動いているコードは NixOS の `~/slack-attachments/` にある。詳細（ファイルの意味、終了コード、結合キー）は、そのディレクトリの README.md を参照する。このファイルには、秘密・ID・チャンネル名を書かない。

## 状態

- 初回の取得は 2026-10-17 に完了した。以後は日次の取得（`slack-attachment-db-refresh.timer`、毎日 05 時台）が、収集の DB に記録された未取得の添付だけを取る（`code/refresh_from_db.sh`。実行は約 3 分、上限 6 時間）。直近の結果は `status.json` の `state`・`reason`・`last_exit_code` と、user journal の `slack-attachment-db-refresh.service` で見る。診断の attachments.fetch が、最後の成功からの経過（2 日超で WARN、4 日超で FAIL）を見る。
- 現在の unit の状態と、見張りの扱い（止めるかどうか）は `.local-notes/CURRENT.md`（Git 管理外）を見る。
- 見張り（`slack-attachment-monitor.timer`、30 分ごと）は有効で、`ExecStart` は `~/.nix-profile/bin/python3` を指す（2026-11-25 に成功を確認）。判定は `~/slack-attachments/monitor/last_check.json`（`verdict` が ok / warn / critical）。通知の仕組みには入っていない。unit を置き直すときは、`PYTHON=<存在する python3 の絶対パス> sh ~/slack-attachments/code/install_units.sh`（`@PYTHON@` を置き換える）の後に `systemctl --user daemon-reload`。
- コードの正本はリポジトリの `scripts/attachments/`。動いている `~/slack-attachments/` との照合は [添付](../attachments.md) §3。

## 構成

- 取得担当: `code/fetcher.py`。worklist を priority 順に読み、WSL 側（`slacklogger-wsl`）の取得スクリプトへ JSON 行を渡して本体を受け取る。トークンは NixOS にも Mac にも置かない。
- 保存: `blobs/`（sha256 名、権限600）、`manifest.jsonl`（追記専用の正本）、`index.sqlite`（manifest から作る索引）
- 照合・出力・検証: `code/reconcile.py`、`code/export_mapping.py`、`code/verify_blobs.py`（いずれも読み取り専用）
- 見張り: `code/monitor_check.py` と `code/monitor_apply.py`（systemd タイマーで30分ごと。PAUSE を作るのは決定論的な条件のときだけ）、`code/monitor_haiku.sh`（AI の補助。読み取り専用。Claude Code のログイン後に有効化）
- systemd ユニット: `~/.config/systemd/user/` の `slack-attachment-db-refresh.timer`（日次の取得。有効）、`slack-attachment-fetcher.service`（取得。手動の起動用。無効）、`slack-attachment-monitor.timer`（見張り。有効）、`slack-attachment-monitor-ai.timer`（AI の補助。無効）、`slack-attachment-verify.timer`（定期検証。無効）

## 失敗した添付の取り直し

`too_large` などの恒久的な失敗は、同じ一覧を流しても飛ばされる。取り直す対象の一覧を作り、`--refetch-file-ids` で指定する。manifest には行が足される。

2 GiB までの本体を取るには、07PC の `fetch_wsl.py` がリポジトリと同じ版である必要がある。照合は `docs/attachments.md` §3 で行う。コマンドはリポジトリのコードを使う。

```sh
C=~/src/slacklogger/scripts/attachments/code
cd ~/slack-attachments
flock -n control/fetcher.lock true && echo "fetcher は動いていない"
python3 -B $C/make_retry_worklist.py --root ~/slack-attachments --kind too_large --label <日付>
python3 -B $C/fetcher.py --root ~/slack-attachments --workers 1 --batch 10 \
  --worklist input/worklist.retry-too_large-<日付>.jsonl --refetch-file-ids input/refetch-ids.too_large-<日付>.txt
python3 -B $C/reconcile.py --root ~/slack-attachments --full
python3 -B $C/rebuild_index.py --root ~/slack-attachments
```

- `make_retry_worklist.py` は件数と大きさだけを出す。URL は日次の一覧と `input/worklist.jsonl` から引き、確認用ファイルの行も入れる。日次の一覧は 14 日で消えるので、作った一覧が URL の控えになる。
- 05:10 の日次取得と重なると、日次は終了コード 73 で何もせずに終わり、その日の新しい添付は翌日に回る。05:00〜06:00 は避ける。
- 受信中の件を記録してから止めるときは、先に `touch control/PAUSE`。取得担当は、その時点で受信が始まっている件までを記録して待つ。`tmp/` が空で、取得担当の子の ssh が無くなったら `touch control/STOP` で終了させ、`PAUSE` と `STOP` を消す。
- `STOP` や SIGTERM を先に使うと、受信中の本体は記録されずに削除され、次の実行で取り直す。残った `PAUSE` と `STOP` は日次の取得も止める。

## 取得の手順（再び取得するとき。利用者の承認後に行う）

1. 入力の確認: `~/slack-attachments/input/worklist.jsonl` と `worklist.meta.json` がある
2. 試験: `python3 ~/slack-attachments/tests/run_tests.py`（偽の取得先。Slack には接続しない）
3. 起動: `systemctl --user start slack-attachment-fetcher.service`
4. 見張りの有効化（承認後）: `systemctl --user enable --now slack-attachment-monitor.timer`
5. 状態の確認: `cat ~/slack-attachments/status.json`、`tail ~/slack-attachments/logs/fetcher.log`
6. 完了後: `python3 ~/slack-attachments/code/reconcile.py --full`、`python3 ~/slack-attachments/code/export_mapping.py`

## 一時停止・停止・再開

- 一時停止: `touch ~/slack-attachments/control/PAUSE`。再開は `rm ~/slack-attachments/control/PAUSE`
- 停止: `touch ~/slack-attachments/control/STOP`、または `systemctl --user stop slack-attachment-fetcher.service`。受信中の本体は記録されず、次の実行で取り直す
- 自動停止（終了コード 70、71、75）: `control/STOPPED_reason.json` の理由を確認して原因を直し、そのファイルを削除してから start する
- 再開: start するだけ。完了分は manifest から飛ばす（重複しない）

## 注意

- manifest.jsonl は手で編集しない。訂正は新しい行の追記で行われる。最新は同じ file_id の最後の行
- 本体（blobs）は暗号化していない。権限は600、ディレクトリは700
- 作業の進行状況やエラーの内訳は、status.json と logs/ の種別だけで見る。URL・ファイル名・ID を含むファイルを、外に出さない
- 未有効化: 見張りの AI（slack-attachment-monitor-ai）、定期検証（slack-attachment-verify）。承認後に有効化する

## 失敗記録（2026-10-16 反映）

- 取得の試行ごとの記録: `logs/attempts.jsonl`（0600、1行1試行、スキーマ attachment-attempt/1）。結果（outcome）、エラー種別、ステータス、転送の段（ホスト区分・パス区分・ステータスだけ）、保存の結果を記録する。URL・クエリ・トークン・本文・チャンネル名・ファイル名は書かない
- 診断用の本文: `error_bodies/`（200 以外の応答、1件 4 KiB、合計 256 MiB まで）、`quarantine/`（隔離の本文、1件 4 MiB、合計 2 GiB まで。ディスクの空きが 20 GiB 未満なら保存せず、サイズと sha256 だけ残す）。いずれも sha256 名・0600
- トークンらしい文字列を含む本文は保存しない（NixOS 側で検査し、WSL 側でも先頭を送らない）
- 既存の manifest.jsonl と failures.jsonl の行は変えない。詳細と項目の一覧は、NixOS 側の `~/slack-attachments/README.md` の「失敗記録」を参照する
- 戻し方: control/STOP で停止し、NixOS は `code/fetcher.py.orig-9`・`code/attlib.py.orig-3` を、WSL は `fetch_wsl.py.prev-20261016-221652` を戻して再開する。WSL の新しい版は旧い NixOS の版でも動く
