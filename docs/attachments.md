# 添付ファイル

添付の metadata、情報が欠けた添付、添付本体の取得・保存・配信の正本。

## 要点

- 本番の DB には添付の metadata と台帳がある。本体は age で暗号化して 07PC に保存し、本番の Web が権限を確かめて配信する（§5・§6）。
- 添付本体は、NixOS の `~/slack-attachments/` の取得処理（fetcher）が WSL 側を経由して取得している。取得は日次の timer で進む（一部取得済み。件数は `reconcile.py` で数える）。手順は [添付ダウンロードの運用](ops/attachment-download-runbook.md)。
- 新しく取得した分は、NixOS の日次の timer が暗号化して 07PC へ送り、取り込むと Web に出る。NixOS の本体の平文は残している。手順は [添付の保存と配信の反映](ops/attachment-storage-runbook.md)。
- Slack で削除されたメッセージの添付も残し続ける。本番で本体を消す処理を動かさない（§7）。
- Slack が返すリダイレクト（302）の転送先がファイルではなくワークスペースのトップだった添付は、認証付きで追わない。

## 1. metadata と未解決の添付

- 完全な添付（`files`・`message_files`）は、実在する file ID と安全な名前を必須にする。
- 有効な file ID があり、名前などが欠けているだけの添付は「未解決の添付」として別の表 `message_unresolved_files`（migration 0009）へ保存する。本文は通常どおり保存する。
- 未解決の理由（優先順）：`tombstoned` → `deleted` → `hidden_by_limit` → `access_limited` → `metadata_missing`。
- file ID が無い、値が不正、などは未解決へ丸めず、投稿全体を保留する。名前を title から補ったり、推測したりしない。
- 未解決の添付を含む取り込みは partial とし、complete にしない。未解決の参照からダウンロードの job は作らない。
- API は認可済みの `Message` に `unresolved_files` を返す。同じ投稿にその添付がひも付いている行は返さない。画面はダウンロードの操作を出さず、本体が無い理由を表示する。区分の列 `availability`（migration 0025）があれば理由より優先する。理由の表示は、Worker の画面のファイルが出す。

  | `availability` か理由 | 画面の表示 |
  | --- | --- |
  | `free_plan_hidden`、`hidden_by_limit` | 無料プランで非表示のファイル |
  | `tombstoned`、`deleted` | Slack で削除されたファイル |
  | `quarantined` | 正しく取得できなかったファイル |
  | `access_limited` | アクセスが制限されたファイル |
  | それ以外 | 情報がないファイル |
- 別のエクスポートで同じ file ID を見つけただけでは、取り込みは補完しない。

### 保存済みの未解決の添付のひも付け

本番に適用済み。本体を保存済みなのに `files` の行が無い添付は、`slacklogger-attachments link-unresolved` で開けるようにする。手順は [添付の保存と配信の反映](ops/attachment-storage-runbook.md) §11。

- 一覧は NixOS の `make_link_list.py` が作る。名前と種類は、取り込みの一覧の本体と指紋が一致する取得の記録から取る。大きさは保存した本体の大きさ。名前と種類は収集と同じ検査を通ったものだけを使う。
- 対象は、表示中の投稿の未解決の行で、理由が `metadata_missing`・`hidden_by_limit`・`access_limited` のもの。`files` の行を `pending` で作り、`message_files` にひも付ける。次の取り込みが本体を公開する。
- 区分は、理由が `metadata_missing` の行の `availability` にだけ書く。`reason` は書き換えない。収集が同じ版の読み直しで比べるため。
- **未解決の行は残す。**収集は同じ版の読み直しで未解決の行を優先して比べるので、判定はひも付けの前と変わらない。後の版を反映すると、収集はひも付けを残して未解決の行を外す。その版が添付を外していれば、ひも付けは `message_detached_files` に移る。
- 後の版を反映すると未解決の行は作り直されるので、`availability` は空に戻る。
- ひも付ける投稿が DB に無い保存済みの本体は、台帳に `no_file_row` で保留したままにする。

## 2. 添付本体の取得（NixOS）

- コードの正本はリポジトリの `scripts/attachments/`。NixOS の `~/slack-attachments/` の `code/`・`systemd/`・`tests/` と同じ内容で、動いている unit はそちらを指す（照合は §3）。07PC 側のファイルは `scripts/attachments/wsl/fetch_wsl.py`（07PC の `~/attachment-fetch-20261016/fetch_wsl.py`）と、`code/wsl_make_worklist.py`（07PC の `~/attachment-worklist-db/make_worklist.py`）。
- 日次（05:10）の `slack-attachment-db-refresh.timer` が `code/refresh_from_db.sh` を呼ぶ。取得済みの file ID と保存した大きさを 07PC へ渡し、07PC の `make_worklist.py` が DB（読み取りのみ）と `files.info` で、未取得の添付と大きさが違う添付の一覧を作り、`code/fetcher.py` が一覧を優先順に読んで、07PC の `fetch_wsl.py` から本体を受け取る。token を読むのは 07PC だけで、NixOS にも Mac にも置かない。
- 一覧の対象は、`message_files` の添付と、編集で記録から外れて `message_detached_files` にある添付。この表が無い DB では前者だけ。DB の問い合わせが失敗すると、一覧を作らずに失敗で終わる。
- 保存は `blobs/`（SHA-256 名、0600）、追記専用の `manifest.jsonl`、索引 `index.sqlite`。
- 1 件の上限は、07PC と NixOS の両方で 2 GiB。07PC は 32 MiB を超える本体を 1 MiB ずつ流し、メモリに溜めない。Content-Length が無い応答は、300 MiB まで読む。
- 内容が宣言と合わない本体は `quarantine/` に残す。1 件 2 GiB、合計 10 GiB まで。
- `ok` と恒久的な失敗の添付は取り直さない。大きさが変わった添付は取り直す。条件は §7「大きさが変わる添付の扱い」。URL が無くて `skipped` になった添付は、後の一覧に `files.slack.com` の URL が出たら取る。
- 大きさが変わった添付の取り直しは、07PC の `make_worklist.py` と NixOS の `refresh_from_db.sh` の両方で行う。入れ替えは、それぞれ利用者の承認が要る。
- 照合と対応表の出力は `reconcile.py`・`export_mapping.py`（読み取りのみ）。
- 見張りは `slack-attachment-monitor.timer`（30 分ごと、`monitor_check.py` と `monitor_apply.py`）。
- NixOS の外にある本体は、07PC の暗号化した保存先（§5）。暫定の写し（§4）も残っているが、新しい添付は足さない。

## 3. コードの照合（リポジトリと動いているもの）

`scripts/attachments/` は `~/slack-attachments/` の構成（`code/`・`systemd/`・`tests/`）をそのまま写し、`wsl/` だけ 07PC の分を足してある。`*.orig-*` の控えは入れない（履歴は git にある）。差が無いことは次で確かめる。

```sh
cd ~/src/slacklogger
for d in code systemd tests; do
  diff -r -x '*.orig-*' -x __pycache__ scripts/attachments/$d ~/slack-attachments/$d && echo "$d: 差なし"
done
ssh slacklogger-wsl 'sha256sum attachment-fetch-20261016/fetch_wsl.py attachment-worklist-db/make_worklist.py'
sha256sum scripts/attachments/wsl/fetch_wsl.py scripts/attachments/code/wsl_make_worklist.py
```

- `diff` が何も出さず、SHA-256 が 2 組とも一致すれば差は無い。ファイルの権限は比べない。
- NixOS の `~/slack-attachments/tests/` はリポジトリと差がある。試験はリポジトリで流す。
- 差が出たら、先に動いている側をコミットしてから直す。NixOS の `~/slack-attachments/code/` は日次の timer が実行するので、変更は承認を得て行う。07PC への配置は本番のファイルの書き込みで、都度承認が要る。
- コードに秘密は無い。token は 07PC の所有者専用ファイルのパスを環境変数で受け取るだけで、接続先は ssh の別名 `slacklogger-wsl` と、07PC の `/home/slackdev/` の下のパス。ホスト名・IP・接続文字列は書いていない。
- 試験は `python3 scripts/attachments/tests/run_tests.py`。`~/slack-attachments-test/` だけを使い、偽の取得先で動く（Slack・07PC には接続しない）。07PC 側の `fetch_wsl.py` の試験は、`wsl/` があるリポジトリでだけ走る。暫定の写し（§4）の試験は `python3 scripts/attachments/tests/test_interim_copy.py`。合成データと偽の `age` を使い、07PC には接続しない。取得の一覧の作成の試験は `python3 scripts/attachments/tests/test_wsl_make_worklist.py`。偽の `psql` を使う。日次の取得の通しの試験は `python3 scripts/attachments/tests/test_refresh_from_db.py`。偽の ssh・`psql`・取得先を使い、空きが 55 GiB 未満の機械では skip する。

## 4. 07PC の暫定の写し

NixOS の添付を暗号化して 07PC に置いた写し。暗号化保存（§5）とは別の仕組み。写す timer は止めていて、新しい添付は足さない。07PC の写しは、暗号化保存の週次の照合で 2026-12-06 まで問題が無いことを確かめるまで残す。消すときは、改めて利用者の承認を取る。

**復号の鍵は NixOS のディスクにしかない。NixOS のディスクを失うと、この写しは復号できない。** この写しで戻せるのは、NixOS の添付のファイルが消えたり壊れたりした場合。

### 中身

| 項目 | 内容 |
|---|---|
| 対象 | `blobs/` と `quarantine/` の本体、`manifest.jsonl`、`logs/attempts.jsonl` |
| 置き場所 | 07PC の WSL の `/home/slackdev/attachment-copy-interim/`。ディレクトリ 0700、ファイル 0600 |
| 名前 | `blobs/<先頭 2 桁>/<SHA-256>.age`、`quarantine/<SHA-256>.age`、`meta/manifest.<UTC>.jsonl.age`、`meta/attempts.<UTC>.jsonl.age` |
| 暗号 | 1 件ずつ `age`。受取人は DB の暗号化ダンプと同じ `~/.local/share/slacklogger-backup-key/recipient.pub` |
| コード | `code/interim_copy.py`（NixOS）と `code/interim_receiver.py`。後者は実行のたびに ssh の引数で渡し、07PC にはプログラムを置かない |
| 状態 | NixOS の `~/slack-attachments/interim-copy/`。送った記録 `sent.jsonl`、結果 `status.json`・`verify-status.json`、失敗した件 `failures.jsonl` |

- 本体は暗号化しながら ssh へ流す。NixOS に暗号文のファイルを作らず、07PC に平文を送らない。
- 07PC は一時名に書き、fsync して読み直した SHA-256 が一致した後に、上書きせずに確定する。
- 本体は上書きも削除もしない。`meta/` は種類ごとに新しい 7 つを残し、古いものを消す。
- `sent.jsonl` は消さない。消すと、次の実行は 07PC の全件を「記録に無い同じ名前がある」の失敗にする。

### timer

`slack-attachment-interim-copy.timer`（毎日の写し）と `slack-attachment-interim-verify.timer`（週 1 回の照合）は、停止して無効にしてある。NixOS の unit のファイルと状態の記録は残す。診断はこの写しを見ない。

- NixOS の `slack-attachment-fetcher.service` と `slack-attachment-monitor.service` は置き元と中身が違うので、`install_units.sh` を実行すると、この 2 本も置き元の内容になる。
- 次の場合は、写しと照合のコマンドが失敗になる。区分は 2 つの状態のファイルで確かめる。
  - 07PC の件が消えた
  - 07PC の件の大きさが変わった、または記録に無い同じ名前がある。上書きしない
  - 手元の本体の内容が名前の SHA-256 と違う。その件は送らない
  - `jsonl` が追記以外で変わった。新しい世代を送らず、古い世代も消さない

### 手の操作

```sh
cd ~/slack-attachments
export PATH=$HOME/.local/share/slacklogger-ops/age/bin:$PATH
python3 -B code/interim_copy.py plan                  # 未送の件数と大きさ。07PC につながない
python3 -B code/interim_copy.py verify --full-hash    # 07PC の全件の SHA-256 の照合と、抜き取りの復号
```

戻すときは、07PC の暗号文を NixOS へ流して `age -d -i ~/.local/share/slacklogger-backup-key/slacklogger-backup.agekey` で復号する。file ID と本体の対応は、最新の `meta/manifest.*`（`ok` の行の `sha256`）と `meta/attempts.*`（隔離の本体）にある。

## 5. 暗号化保存

### 形式と配置

- 本体は 1 件ずつ age（X25519）で暗号化し、DB には入れない。受取人は必ず 2 つで、サービス用（07PC の取り込みと Web が使う）と復旧用（NixOS の DB のダンプの受取人と同じ 1 本）。
- サービス用の秘密鍵は 07PC の OpenBao の KV に置き、プロセスのメモリにだけ読む。復旧用の秘密鍵は 07PC に置かない。
- 配置は `<object_root>/<workspace UUID>/<object UUID の先頭 2 桁>/<object UUID>.age`。一時ファイルからのハードリンクで確定し、上書きしない。
- 置き場の権限は 0700 か 2750 だけを受け付ける。
  - 0700：下のディレクトリは 0700、本体は 0600。持ち主だけが読む。
  - 2750：利用者を分けた後の配置で、置き場の group が読む。下のディレクトリは 2750、本体は 0640 で、持ち主と group は置き場と同じ。書き込み中の一時ファイルは 0600 で、0640 にして権限、持ち主、group を確かめてから本体の名前を付ける。
  - 2750 で下のディレクトリや本体が合わなければ、本体を確定せず、取り込みは失敗になる。置いてある本体が合わない場合も、保存済みと数えない。`verify` は権限を調べない。
  - コードは group の名前を調べない。置き場の group が `slacklogger_attach` であることは、利用者分離の道具と手順書で確かめる。
  - group の外のプロセスと、持ち主が違うディレクトリの試験は `crates/archive-objects/tests/foreign_group_namespace.sh`。
- 1 件の上限は既定 2 GiB。設定で 4 GiB まで上げられる。取り込み・Web とも同じ。

### 台帳（migration 0024）

- `file_objects`：保存した本体 1 つに 1 行。held で登録し、`files` を ready にする同じトランザクションで held を外す。配信するのは held でない行だけ。
- 変えられるのは `hold_reason` と `verified_at` だけ。行の削除、TRUNCATE、他の列の更新は trigger で拒否する。
- 中身の由来は `fetched`（現在の版）・`superseded`（置き換わった前の版）・`quarantine`（隔離の本文）・`manifest`（取得の記録の写し）。`fetched` 以外は held のまま残す。
- `files.unavailable_reason`：Slack から取れなかった理由。
- `file_access_log`：配信の記録。1 年保持する。消せるのは 1 年を過ぎた行だけで、若い行の削除、行の更新、TRUNCATE は trigger がどのロールにも拒否する。日次の送りが `prune-access-log` で消す。台帳の削除の禁止とは別の表。

### 取り込み（07PC の `slacklogger-attachments`）

設定は所有者だけが読める JSON（`version`・`database_url_file`・`workspace_id`・`object_root`・`key_version`・`max_plaintext_bytes`（任意）・`key`）。`key` は `{"identity_file": "/…"}` か `{"openbao": {"address", "mount", "path", "field", "token_file"}}`。OpenBao は loopback の IP だけで、proxy と redirect を使わない。

| コマンド | 内容 |
| --- | --- |
| `import --source DIR [--only IDS]` | 暗号文を照合して置き、サービス用の鍵で読み戻し、台帳に登録して現在の版を ready にする。収集が戻した行は公開し直す。何度実行しても同じ結果で、何も消さない。実行のたびに OpenBao の token を更新する |
| `verify` | 台帳の全行を読み戻して照合し、台帳に無いファイルを数える |
| `list` / `skip-ids` | 照合用の台帳の一覧（由来と file ID を含む）と、保存済みの file ID。指紋と ID を含むので、パイプで渡しログに残さない |
| `refetch-ids` | 一度公開した後、今の大きさの本体が保存されていない添付の file ID。行が `ready` のままのものも含む。取り直しの対象。パイプで渡しログに残さない |
| `extract --object-ref UUID` | 照合した本体を 1 件、標準出力に書く。端末には出さない |
| `token-status` | OpenBao の token の残りの期限 |
| `prune-access-log` | 1 年を過ぎた配信の記録を消す |

- 出力は件数と区分だけ。終了コードは 0 成功、1 実行の失敗、2 使い方・設定、3 照合の不合格。
- 取り込みの合格は、`ok の file ID の数` と `ready ＋ held ＋ detached` の一致を含む。`ready` にできない本体は、理由つきの held で残る。
- 公開した行が `pending` に戻った後、同じ大きさの本体を公開するときは、同じ暗号文を新しい `object_ref` で保存し直す。件数は `republished`。直す前の版の収集と削除ありの構成は、戻すときに古い `object_ref` を退避し、二度と公開できないため。元の本体と台帳の行は残る。途中で止まった保留の写しは、次の実行で使う。
- `ready` の行が指す本体と行の大きさが違うときは、今の大きさの本体が来た時点で、行を `pending` に戻してから公開する。退避はしない。
- 公開し直せない添付は `detached` に数え、合格のままにする。行の今の大きさと違う本体、消えた行、`purged` の行、別の中身で `ready` の行が当たる。
- DB のロールは `slacklogger_attachment_importer`。行の削除の権限は、1 年を過ぎた配信の記録だけ。

### NixOS 側（`scripts/attachments/encrypted/`）

- `encrypt_for_import.py`：取得ディレクトリは読むだけ。次をすべて暗号化する。`ok` の本体（現在の版と置き換わった前の版）、`quarantine/` の全ファイル、manifest が指さない `blobs/` のファイル、`manifest.jsonl`・`failures.jsonl`・`logs/attempts.jsonl` の写し。再実行は新しい分だけを暗号化し、1 件でも欠けや不一致があれば一覧を作らない。
- 記録 3 ファイルの写しは、前に保存してから約 1 週間たったときに保存する。それまでは、前に保存した写しを一覧に残す。`--records now` は今の記録を保存する。手順 i の前に使う。
- `quarantine/` の本体は、その添付の最新の結果が何でも取り込む。`manifest` の隔離の行は SHA-256 を持たないので、file ID との対応は `logs/attempts.jsonl` の全行から作る。対応の無い本体も取り込み、件数を `quarantine_unmapped` に出す。
- 取れなかったと記録した添付は、後の実行で本体が取れれば、次の取り込みで `ready` になる。
- 本体の平文を消した後に取り直した添付の、前の版の扱いは §7「大きさが変わる添付の扱い」。
- `send_and_import.sh`：取得が `control/fetcher.lock` を持つ間は待つ。暗号化し、一覧にあって、まだ取り込みに成功していない暗号文だけを 07PC の受け取り場所へ送って取り込む。取り込みが成功したときだけ、送った写しと `import.jsonl` を受け取り場所から消し、`sent.list` に記録する。続けて `move_staged.sh` と `prune-access-log` を実行する。
- `move_staged.sh`：NixOS に持つ暗号文を 1 つにする。07PC の台帳と名前・大きさ・指紋が合う暗号化の出力を、写しの置き場へ改名で移す。写しは作らず、写し先は置き換えない。台帳に無いものと、合わないものは動かさない。`--set-aside-damaged` は、合わない出力を別の名前にして残す。日次の暗号化は、移した暗号文を写しの置き場で読み直し、欠けや違いがあると止まる。
- `pull_copy.sh`：先に `move_staged.sh` を実行し、07PC の暗号文のうち NixOS に無い分だけを写しの置き場へ写す。`rsync --ignore-existing` で、上書きも削除もしない。`SLACK_ATTACH_NAS` を指定すると、NixOS の写しから NAS へも同じ条件で写す。
- `verify_copy.sh`：07PC の `list` の出力で写しを照合し、`RECOVERY_IDENTITY` の復旧用の鍵で全件を復号する。鍵が無ければ失敗する。復号しない照合は `--ciphertext-only` を付けたときだけ。`--source` を付けると、取得ディレクトリの本体、file ID との対応、記録の写しが全部台帳にあることも確かめる。`--set-aside-damaged` は、台帳と合わない写しを別の名前にして残す。鍵は `age` に渡すだけで、中身を読まない。
- `weekly_verify.sh`：07PC の `verify` を実行してから `verify_copy.sh` を実行する。片方が失敗しても、もう片方は実行する。
- `make_refetch_list.py`：07PC の `refetch-ids` を実行し、取り直しの取得リストと file ID の一覧を `input/` に作る。今の URL は、日次の取得と同じ 07PC の `make_worklist.py` で取る。
- systemd の雛形は `deploy/nixos/slacklogger-attachments-*`。有効化は反映の手順の中で行う。unit は `install_runtime.sh <コミット>` が置いた固定の写し（`~/.local/share/slacklogger-attachments/current`）から実行し、起動前に中身を `SHA256SUMS` と比べる。
- ssh と rsync の標準エラーは、接続先やパスを含むので出さない。`slacklogger-attachments` の区分の行は残す。
- `receipts.jsonl` と `import.jsonl` は file ID と平文の指紋を含む。`receipts.jsonl` は、本体の平文を消した後の日次の暗号化にも要る。
- 試験は `python3 -B -m unittest discover -s scripts/attachments/tests -p 'test_encrypted_pipeline.py'`。`age`・`age-keygen`・`rsync`・`git`・`flock` が要る。

## 6. Web の配信

Web の設定に `attachments`（`object_root`・`key`・任意の `max_plaintext_bytes`）があるときだけ、`GET /api/v1/workspaces/{workspace_id}/files/{file_id}/content` を出す。鍵や本体の場所が使えない間は、添付だけが 503 になる。鍵は起動時に読み、失敗すれば 60 秒以上の間隔で読み直す。OpenBao の periodic token は Web が更新する。

- 権限：メッセージの閲覧と同じ条件（表示中のメッセージ、収集中のチャンネル、有効な参加情報、公開の方針）と、台帳の held でない行。台帳の本体の大きさが `files` の今の大きさと違う添付は配らない。本体を読む前と後に確かめる。未解決の添付は配らない。held の本体は、読めないファイルと同じ 404。
- AI 用のログイン（`/api/v1/me/ai-session` の拡張セッション）も、ブラウザのセッションと同じ判定と記録で、メンバーが読める添付を返す。
- 記録：認可した要求も断った要求も、何か返す前に `file_access_log` に `served`・`unavailable`・`denied` を書き、書けなければ 503。`denied` には file ID を残さない。HEAD とクエリの付いた要求は記録の前に断る。ログインの再確認で 401 になった場合も `served` の行が残る。
- `Sec-Fetch-Site` は `same-origin`・`none`・無しだけを通す。無しを通すのは AI 用のログインのクライアントのため。Range は無視して全体を返す。
- 画像として表示するのは、保存した中身が PNG・JPEG・GIF・WebP で、Slack の申告も画像で、8 MiB 以下のものだけ。ほかは `application/octet-stream` の attachment。`Content-Security-Policy: default-src 'none'; sandbox`、`Cross-Origin-Resource-Policy: same-origin`、`nosniff`、`no-store` を付ける。
- ファイル名は制御文字・`/`・`\`・双方向の制御文字・幅 0 の文字を除き、200 バイトまで。
- 32 MiB まで：全体を復号し、大きさと SHA-256 を照合してから返す。応答が持つ平文は合計 256 MiB まで、同時の復号は 4。60 秒送れないか、15 分たったら平文を解放して打ち切る。
- 32 MiB 超：暗号文の全体を照合してから、復号しながら送る。送信中は 30 秒ごとと最後の部分の前に権限とログインを確かめ直し、平文の照合が合うまで最後の部分を送らない。同時は 2 件。5 分間送れなければ打ち切る。要求が取り消されたら、照合の途中でも止めて枠を返す。Web の停止・再起動でも打ち切る。途中で切れたダウンロードは失敗になり、最初からやり直す。
- 空きが出るまで 5 秒待ち、出なければ 503 `attachment_busy`。
- 画面：画像は「画像を表示」を押したときだけ読み込む。保存していない添付は「Slack から取得できませんでした」か「まだ保存していません」と表示する。
- 画面のプレビュー：保存した添付に「プレビュー」を出し、押したときだけ同じ取得先を `fetch` で読む。PDF は 20 MiB まで、Markdown・テキスト・CSV などは 1 MiB まで。超えるもの、大きさが分からないもの、Word・Excel・PowerPoint はダウンロードだけ。受け取りながら上限を確かめる。
  - PDF は `application/pdf` の Blob にして新しいタブで開く。ブラウザーが自動で開くのを止めたときは「PDFを開く」を出す。Blob は次の PDF を開くかログアウトするまで残る。
  - 文字は UTF-8、読めなければ Shift_JIS。どちらでも読めないものと NUL を含むものは表示しない。HTML は実行せず文字のまま出す。Markdown は画像を読み込まず、リンクは絶対の http・https だけにする。
- Web のロールの起動検査が認める INSERT は、`sessions` の列と `file_access_log` の 4 列だけ。
- 従来の Bearer の経路（`slacklogger serve`）は D0 の合成データ用で、鍵の版が違うため本番の本体を返さない。
- 32 MiB を超える添付は Web ではダウンロードだけ。1 GB 級を Cloudflare の経路で通せるかは、公式の資料に止める制限は無いが、実際の経路では確かめていない。難しい場合は、大きいファイルだけ別の経路（Google ドライブなど）で渡す。Web を通さずに取り出すときは、07PC で `extract` を使う。

### 守れないもの

- 乗っ取られた Web は、公開していない添付も復号できる。保留と隔離の本体、取得の記録の写しを含む。Web は置き場の全部を読め、復号の鍵も持つ。
- サービスの利用者を分けても同じ。公開分だけに限るには、置き場を分ける必要がある。
- 保存した版と Slack の今の版は、添付の大きさでしか区別できない。次の 2 つの場合、Web は前の本体を出し、診断にも出ない。
  - 大きさが同じまま中身が替わった。日次の取得は取り直さないので、新しい中身は保存されない。別の方法で取り直して取り込んでも、行が `ready` なら新しい本体は `held_not_ready` の保留になり、公開は前の本体のまま。
  - 大きさが変わり、新しい版を保存する前に元の大きさに戻った。戻った後の中身が前と違っても、前の本体を出す。NixOS が新しい版を取る前に戻ると、日次の取得は取り直さないので、途中の版も戻った後の中身も保存されない。

## 7. 残すもの

- Slack で削除されたメッセージと添付も残し続ける。本番で purge の worker と、`file_object_retirements` を処理して本体を消す処理を動かさない。取り込みと配信のコードは本体を削除しない。
- 稼働中の収集は削除の反映が無効で、削除されたメッセージは表示されたまま残る。
- Slack で削除された、または取得できない形になって新しい版の記録に残る添付は、`message_files` の紐づけを外さない。収集は、紐づけのある添付に「未解決の添付」の行を作らない。`link-unresolved` でひも付けた添付は、次の版を反映するまで行が残る（§1）。
- 編集で記録から無くなった添付は、紐づけが `message_detached_files` に移って残り、Web と検索に出ない。後の版で戻れば、紐づけも戻る。`files` の行と台帳と本体は残り、取得と暗号化保存の対象のままにする。
  - 紐づくメッセージがほかに無い添付は、取り込みで公開しない。公開前のものは `held_not_ready`、公開済みのものは `ready` に数える。取り込みの結果の `detached` は別で、公開し直せない添付の件数。
- 本番は削除を止めた構成で、ready の添付の名前・MIME・大きさが変わっても前の本体を退避しない（次の項）。退避の記録があって保存済みに戻っていない添付があると、診断の `db.attachment_retirements` が WARN になる。

### 大きさが変わる添付の扱い

添付をひとつも失わないことを優先する。収集、Web、日次の取得の分が本番で動いている。

日次の取得：

- 取得済みとして飛ばすのは、最後の結果が `ok` で、保存した大きさが DB の大きさと同じか、DB に大きさが無い添付。
- 大きさが違う添付は取り直す。取った版は別の本体として保存し、前の版の本体と記録は残る。
- 取った本体の大きさが DB と違えば `quarantine/` に残し、次の日にまた取る。恒久的な失敗は、同じ大きさの間は取り直さない。URL が無い間は、記録を大きさごとに 1 回だけ残す。
- 件数は、取得の出力の `size_changed` と `refetch`。

暗号化保存と Web：

- 削除を止めた構成では、大きさが変わっても前の本体を退避しない。削除の作業項目 `file_object_retirements` も、オブジェクト名を二度と使わない記録も作らない。台帳の行と本体は残る。削除ありの D0 の構成は退避する。
- 名前と MIME だけが変わった添付は、保存済みの本体を公開したままにする。
- 新しい大きさの本体を保存するまで、Web に出さない。利用者の決定。大きさで見分けられない場合は §6「守れないもの」。`files` の大きさだけが書き換わって行が `ready` のままでも、配信と表示は台帳の大きさと比べて出さない。画面は「まだ保存していません」と表示する。
- 取り込みは、今の大きさの本体が来たら、前の本体を指す `ready` の行を `pending` に戻して公開する。大きさが前の値に戻れば、保存済みの本体を公開し直す。
- 一度公開した後、今の大きさの本体が無い添付は、`refetch-ids` に出る。診断の `db.attachment_ledger` は WARN になる。
- 手順 i で平文を消した後に取り直すと、前の版は平文が無い。日次の暗号化は、前の版の暗号文が写しの置き場にあることを確かめて、前の版を一覧から外し、件数を `replaced_after_deletion` に出す。写しの置き場に暗号文があるのは、07PC が保存した後だけ。確かめられなければ、一覧を作らずに失敗する。

収集との関係：

- 大きさの違いを見つけるには、収集が新しい大きさを `files` に反映する必要がある。
- 収集は、投稿の版が同じまま添付の大きさだけが違う読み直しでも、名前・MIME・大きさだけを `files` に反映する。行の状態と保存した本体は変えないので、退避は起きず、行が `ready` のまま大きさが変わる。

## 8. 未決

- NAS への写し。
- 取得の 07PC への移設。まずは今の NixOS の取得のまま動かす。
- 大きいファイルの実際の経路での確認。
- 取得を 07PC へ移すときに使う `skip-ids` は、大きさを持たない。大きさが変わった添付を取り直せる形にする。
