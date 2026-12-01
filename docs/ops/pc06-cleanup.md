# 06PC の片付けの道具

どちらも NixOS で実行する。標準出力にはパスの中身や秘密を出さない。

## 削除（`scripts/ops/pc06_cleanup_delete.py`）

一覧に書いたパスを調べてから消す。一覧は 1 行 1 パスで、`#` で始まる行は読まない。0600 で、リポジトリの外に置く。

```sh
D=scripts/ops/pc06_cleanup_delete.py
python3 -B $D check --list <一覧>                        # 何も消さない。合格すると指紋が出る
python3 -B $D delete --list <一覧> --expect <指紋>        # 指紋が同じ一覧だけを消す
python3 -B $D check --root --list <root の一覧>           # root で消す区切り
python3 -B $D cluster-check                              # 開発用の PostgreSQL のクラスタ
python3 -B $D cluster-export                             # データを暗号化して NixOS に写し、照合する
python3 -B $D cluster-drop --expect <指紋> --export <写し>.tar.age
```

`slackdev` の一覧は `ssh slacklogger06-wsl`、`--root` の一覧とクラスタの操作は `ssh slacklogger06-win` の `wsl -u root` で動く。

消してよい範囲と残すものは `scripts/ops/pc06_cleanup_delete_remote.py` の先頭にある。1 件でも外れると、何も消さない。

| 理由 | 内容 |
|---|---|
| `not_absolute`・`bad_characters`・`not_normalized` | 絶対パスでない。`*`・`?`・`[`・前後の空白・制御文字がある。`..`・`//`・末尾の `/` がある |
| `outside_plan` | 計画の区切りに当たらない。`--root` の有無で、当たる区切りが違う |
| `protected` | ICE、接続の設定、build の環境、pin の控えと、同じ・親・子。残すものが symlink のときは参照先も含む。ICE と pin の控えの名前の形は、ホーム・`~/projects`・`~/projects/slacklogger`・`~/src` の直下で当て、大文字と小文字を分けない |
| `kept_until_released` | 時期が来るまで残す証跡とソース、添付の担当の作業が終わるまで残すものと、同じ・親・子。`--release <そのパス>` で、そのパスだけが外れる |
| `in_progress` | `--keep` に指定した、当日の作業が使うものと、同じ・親・子 |
| `keep_not_found`・`keep_not_normalized` | `--keep` のパスが無い。絶対パスの整った形でない。行番号は 0 で、区切りの欄の `keep2` は 2 番目の `--keep` |
| `missing`・`symlink`・`parent_is_symlink` | 無い。symlink である。途中が symlink で、別の場所になる |
| `dev_cluster_not_dropped` | `/srv/slacklogger/dev/pgdata` が残っている間の `/srv/slacklogger/dev`。`cluster-drop` で消した後に指定する |
| `recent`・`birth_unknown` | 2026-11-27 0:00 以降にできたホーム・`lab`・`ledger-test` の項目か、作成時刻が分からない。名前を列挙した TLS とブランチの整理の試験の項目は除く。名前の形での例外は無い。確かめたものは `--release` でパスを 1 つずつ指定して外す |
| `modified_recently` | 同じ範囲の項目の中に、更新時刻が 2026-11-27 0:00 以降のファイルか symlink がある。除くものと外し方は上と同じ |
| `mount_point`・`mount_inside`・`not_deletable` | マウントがある。権限が足りず、消す途中で止まる |
| `duplicate`・`inside_another_entry`・`release_not_in_list` | 同じ行がある。ほかの行の中にある。`--release` のパスが一覧に無い |

- `delete` は、全部をもう一度調べてから、1 件ずつ直前に調べて `rm -rf --one-file-system --` で消す。自分が持ち主の書き込み禁止のディレクトリは、直前に書き込みを戻す。
- 消した行には `# 済 <時刻>` が付く。
- **途中で止まったとき**（`result=stopped`・`interrupted`）：何も続けて消さない。書庫の `check` と下の残すディレクトリの確認をやり直し、どちらも合格したら、同じ一覧で `check` から行う。消えたのに `# 済` が無い行は `missing` になる。無いことを確かめて、その行の先頭に `#` を付ける。指紋は変わる。
- クラスタの 3 つの操作は、`pg_lsclusters` で次を確かめてから動く：対象の `16 slacklogger_dev` が停止中で、データの場所が `/srv/slacklogger/dev/pgdata`。ICE の `17 ice_manager` が稼働中で、場所とポートが別。データの場所と設定の `/etc/postgresql/16/slacklogger_dev` が、途中も含めて symlink でないディレクトリ。symlink の場合は `dev_…_not_a_real_directory` で失敗する。
- `cluster-export` は、root でデータと設定の tar を作り、ディスクに平文を置かずに受け取って、DB のダンプと同じ受取人の鍵で暗号化する。設定のディレクトリは `pg_dropcluster` が消すので一緒に写す。
  - 出力先は `~/slacklogger-archive-pc06-devdb-<日付>/`（0700）。`.tar.age` と `.sha256`・`.json`（0600）。
  - 復号しながら読み、tar の SHA-256・大きさが送り側の値と同じことと、データと設定のそれぞれで、通常のファイルの数と大きさの合計が元と同じことを確かめる。中身とファイル名は表示しない。
  - データか設定の中に、外を指す symlink があると `…_link_outside` で失敗する。tar は参照先を写さない。
  - 合計が 2 GiB を超える場合、読む間に変わった場合、照合が合わない場合は、何も残さず失敗する。
- `cluster-drop` は、`--export` の写しを復号して記録と照合し、データと設定が写した時点から変わっていないときだけ `pg_dropcluster 16 slacklogger_dev` を実行する。実行の後、ICE の行が同じことを確かめる。
- 終了コード：0 成功、1 途中で止まった、2 前提の不足、3 条件に外れた（何も消していない）。

## 残すディレクトリの確認（`scripts/ops/pc06_keep_check.py`）

06PC に残す 26 個のディレクトリを、基準と比べる。対象は道具の先頭の `ROOTS`。比べるのは種類・権限・内容の SHA-256・symlink の参照先。06PC は読み取りだけ。

```sh
python3 -B scripts/ops/pc06_keep_check.py --baseline <基準>
python3 -B scripts/ops/pc06_keep_check.py --baseline <基準> --accept-added <指紋>
```

| 結果 | 終了コード | 内容 |
|---|---:|---|
| `result=same` | 0 | 同じ |
| `result=added_only` | 4 | 基準の項目は変わらず、増えたものだけがある。`added` の行と `added_fingerprint` が出る |
| `result=different` | 3 | `changed` か `removed` がある |
| `result=ng reason=baseline_…` | 2 | 基準が使えない。件数・SHA-256・行の形が `<基準>.id` と合わない |
| `result=ng reason=remote_…` | 1 | 06PC を読めなかった。同じかは分からない |

- `--accept-added` は、増えただけで、増えた一覧の指紋が指定と同じときだけ基準を取り直す。前の基準と `.id` は `.before-<日時>` に残る。
- 毎回、先頭に `baseline entries=… sha256=…` を出す。作業の手順書に書いた値と比べる。
- 表示するパスは UUID と Slack の ID を伏せる。基準のファイルにも、伏せた形だけを保存する。
