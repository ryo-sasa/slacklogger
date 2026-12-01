# ファイルの暗号化した書庫と、合成の設定での check

## 書庫の道具（`scripts/ops/k22_file_archive.py`）

対象の機械のファイルを、DB のダンプと同じ受取人の鍵で暗号化して NixOS に写す。NixOS で実行する。対象の機械は読み取りだけで、ファイルを作らない。平文は NixOS のディスクに書かない。

| 範囲 | 対象 |
|---|---|
| `pc07-config` | 07PC の unit・drop-in・有効化のリンク、root の補助、設定と台本、`pg_hba.conf` などの DB の設定、バンドルの `source.manifest`、Windows 側の `slacklogger-ops` の台本 |
| `pc06-data` | 06PC の、片付けで消す場所。データの置き場（データの作業ディレクトリと `k22/originals`）は、`target`・`node_modules`・`.git`・`__pycache__` の中も含めて、秘密と実行ファイル以外の全部。検証用のディレクトリ、過去のソースと記録、`lab`・`ledger-test`・`dev`、`k22` の記録と状態は、データ（JSON・JSONL・CSV・SQL）と圧縮・ダンプの形のファイル |

**秘密の判定は形だけを見る。判定を通った秘密が書庫に残ることがある。** `snapshot result=pass` は、秘密が無いことの確認ではない。

範囲の定義は `scripts/ops/k22_file_archive_remote.py` の先頭。ICE の場所と、06PC に残すソース・証跡・build の環境は `pc06-data` に含まれない。

除くもの：
- 秘密のディレクトリと、秘密の名前のファイル（開かない）。`pc06-data` の `lab/private` と `lab/object-secrets` は、中に入らず、名前も一覧に残さない。`pc07-config` では、`server.key.bak` のような控えも、接尾辞を外した名前で判定する。
- 内容に token、パスワード入りの接続文字列、鍵の形があるファイル。`pc07-config` では、BOM の付いた UTF-16 のファイルも読んで判定する。
- `pc07-config` で、`--exclude-list` に指定したファイル。
- 内容に「`password=値`」「`api_key: 値`」のような代入の形があるファイル。`.py`・`.ps1` などのプログラムは、引用符で囲んだ値だけを見る。判定は範囲で違う。
  - `pc07-config`：秘密を入れない書庫なので、値の長さと先頭の文字で落とさない。
    - 名前は `password`・`passwd`・`passphrase`・`pwd`・`secret`・`token`・`cookie`・`credential`・`bearer` と、`key`・`pass`・`pw`・`session`・`webhook`・`webhook_url`・`auth`・`salt` で終わるもの。`bypass`・`compass` などは除く。`auth` の値が `trust`・`scram-sha-256` などの認証の方式か、`yes`・`off` などの入り切りの場合は数えない。`Authorization:` のヘッダーの値、YAML・JSON の次の行の値、3 つ重ねた引用符の値も見る。
    - URL の中の認証 `スキーム://利用者:値@` と、Slack の webhook の URL。
    - `curl` の `-u 利用者:値`・`--user`・`--proxy-user` と、`mysql`・`mariadb` の系統のコマンドの `-p値`。行末の `\` で続く行も見る。
    - 名前と値の間に区切りの記号が無い形：
      - 行の最初の `requirepass`・`masterauth`・`password`・`passwd`・`passphrase`・`secret`・`token` と、値 1 つだけの行。コメントの中は `requirepass`・`masterauth` だけ。
      - netrc の 1 行の `password 値` と、SQL の `PASSWORD '値'` のような引用符のある値。
      - `-Token 値`・`--password 値`・`--auth 値` のようなコマンドの指定。`>` や引用符の直後の指定も見る。`.py` などのプログラムは、引用符のある値だけを見る。
    - 数えないもの：
      - 値の全体が、`$A`・`${A}`・`$(…)`・`%A%`・`%h/…`・`<…>`・`{…}` の形の、変数や置き場所の記号。
      - `/etc/…`・`/run/…` などのよくある最上位のディレクトリと、`~/`・`./`・`C:\` で始まるパス。
      - `null`・`none`・`true`・`false`。
      - `LoadCredential=`・`ImportCredential=` の行。
    - 台本（`.py`・`.ps1`・`.sh` など）の `key` だけの名前は、変数として数えない。`.bak`・`.orig`・`.prev`・`.new`・`.pre-…` と 8 桁の 16 進数の接尾辞が付いた台本の控えは、台本とみなす。
    - 誤って除くことがある。除いたものは書庫に入れる指定が無いので、`excluded` の行を確かめる。
  - `pc06-data`：データを残す書庫なので、`password`・`secret`・`token`・`api_key` などの名前の、6 文字以上の値だけを見る。データと圧縮の形のファイルは本文が入るので、この判定をしない。
- 上の 3 つの判定を受けないのは、`pc06-data` のエクスポートの置き場だけ：`expand140-*`・`expand10-*`・`pilot-originals-*` の中のエクスポートの名前の JSON と、`k22/originals` の全部。原本のファイルの URL には Slack の token の形の値が付く。
- 実行ファイルと PostgreSQL のデータ。データの置き場の外の `target`・`node_modules`・`.git`・`__pycache__`。圧縮したファイルの中は判定できない。

本番の DB には接続しない。

設定にも Slack の ID とチャンネル名が入る。書庫は暗号化したまま扱う。`pc07-config` は秘密のファイルを入れないので、これだけでは本番を起動できない。

sudoers はこの書庫に入らない。雛形が `deploy/linux/auto-register/sudoers-slacklogger-auto-register` にある。

### 使い方

`age` を PATH に入れる（`~/.local/share/slacklogger-ops/age/bin`）。

`snapshot` の `other_archives n=…` は、出力先にある同じ範囲のほかの書庫と、書きかけの `.partial` の数。`--replace` が消すのは指定した 1 つだけなので、不要なものが残っていないかをこの数で確かめる。

```sh
A=scripts/ops/k22_file_archive.py
python3 -B $A list --profile pc07-config          # ファイルを開かず、件数と大きさだけ
python3 -B $A snapshot --profile pc07-config      # 作成と照合
python3 -B $A verify --archive <書庫>              # 照合のやり直し
python3 -B $A keys --archive <書庫>                # pc07-config に入ったファイルの秘密らしいキーの区分
python3 -B $A check --profile pc07-config --archive <書庫>   # 今の機械との突き合わせ
```

06PC のデータは、NixOS に写しがあるファイルを入れない。

```sh
python3 -B $A snapshot --profile pc06-data \
    --skip-copies-under ~/slacklogger-backup-20261031 \
    --expect-elsewhere <NixOS の写しと一致するはずのファイル> \
    --accept-unreadable <中身が不要と確かめた、読めないファイルかディレクトリ>
```

削除の直前に、同じ指定で `check` を実行する。`--expect-elsewhere` のファイルを消した後の `check` では、その指定を外す。`check result=pass` が合格で、次のどれかが 1 以上なら不合格。

| 項目 | 内容 |
|---|---|
| `new_or_changed` | 書庫に無いか、中身が変わったファイル |
| `unreadable` | 読めないか、読む間に変わったもの |
| `skipped_new_or_changed` | 中を読まないディレクトリが増えたか、その中のファイルが増えたか変わった |
| `new_outside_link` | 書庫の範囲の外を指す symlink が増えた |
| `expected_copy_missing` | `--expect-elsewhere` のファイルが写しと一致しない |

`gone`・`skipped_gone`・`skipped_shrunk` は、書庫の作成の後に減った数で、不合格にしない。`remnant` は、削除が途中で止まって PostgreSQL のデータの形が崩れた後の残りで、読まなかったときと同じ内容なら不合格にしない。

### 出力の確かめ方

- 画面には、区分・上位のディレクトリ・拡張子ごとの件数が出る。上位のディレクトリの名前の ID は伏せる。
  - `excluded`：除いたもの。`not_data`：データの形でないので入れなかったもの。
  - `skipped`：中を読まないディレクトリ。`data_like` は、中の CSV・JSONL・SQL・ダンプとエクスポートの日付の名前の数。1 以上なら、そのディレクトリの中を確かめる。
  - `data_place=1` が付く行は、データの置き場のもの。
  - `link_outside_scope`：消す側の場所を指し、書庫の範囲の外の symlink。データの置き場の symlink は、参照先の中身が全部書庫か NixOS の写しに無ければ数える。参照先を 1 つずつ確かめる。
  - `pc07-config` の `kind=`：`.conf`・`.service`・drop-in などの、入れた数と入れなかった数。
- 出力先は `~/slacklogger-archive-<範囲>-<日付>/`。書庫と `.sha256`・`.summary.json`、除いたものがあれば `.excluded.txt`（区分とパス。0600）。**`.excluded.txt` にはチャンネル名が入るので、会話や共有の画面に出さない。** DB のダンプの保持の整理は、このディレクトリに触れない。
- 次の場合は、書庫を残さず失敗する。
  - 読めないものや、読む間に変わったファイルがある。
  - データの置き場に、中を読まないディレクトリがある（`phase=data_skipped`）。PostgreSQL のデータがこれに当たる。受け入れる指定は無い。
  - データの置き場で除いたものがある（`phase=data_excluded`）。拡張子で分けない。`.excluded.txt` の最後の列が `data_place` の行を 1 つずつ確かめ、書庫に入れずに消してよいものだけを `--accept-excluded` に 1 件ずつ指定する。受け入れたものは、`check` で大きさと更新時刻が同じであること。
  - `--expect-elsewhere` のファイルが写しと一致しない。
- 空のファイルは、写しがあるとみなさない。
- 範囲の起点のディレクトリが無い場合は、失敗にせず `note kind=missing_root` を出す。この行が出たら、何が無いかを確かめる。
- 終了コード：0 成功、1 失敗、2 前提の不足、3 照合の不一致。

## pc07-config に入ったファイルのキーの確認

秘密の判定は形だけを見るので、漏れることがある。作った後に、入ったファイルのキーの名前を道具で確かめる。ファイルは開かなくてよい。

```sh
KEYS="--vocabulary-repo . --vocabulary-repo $HOME/src/slacklogger"
EXCLUDE=$HOME/slacklogger-pc07-config-exclude.txt
python3 -B $A keys --archive <書庫> ${=KEYS}                  # 番号・種類・区分
python3 -B $A keys --archive <書庫> --names <番号> ${=KEYS}   # 指定した番号のキーの名前
```

どちらの出力にも、値とファイルのパスは出ない。最後の行の `fingerprint` は書庫の指紋。会話で作業するときは、まず指定なしの出力を共有する。`--names` は、確かめる人が必要とした番号にだけ使う。

指定なしでは、秘密らしいキーがあるか、印の付いたファイルだけを 1 行ずつ出す。キーの名前は出ない。

| 項目 | 内容 |
|---|---|
| `file`・`kind` | 番号と種類 |
| `secret_words` | 秘密らしい区分ごとの、名前の数。`token:1` は、`token` を含む名前が 1 つ。`name=値` の形に加えて、名前の後に空白と何かが続く行も数えるので、英文の語も入る |
| `unnamed` | `secret_words` のうち、`--names` でも名前を出さないものの数 |
| `flags` | `no_keys` はキーが 1 つも無いのに行がある。`utf16` は BOM の付いた UTF-16。`nul` は NUL を含み、秘密の判定が読めていない可能性がある |

最後の行の `listed` は出した行の数。出ていない番号のファイルは、秘密らしい名前も印も無い。

`--names` の番号は、次の項目を出す。`--names` は何度も指定できる。

| 項目 | 内容 |
|---|---|
| `file`・`place`・`kind`・`lines` | 番号、範囲の定義にある起点、種類、行数 |
| `keys`・`secretish` | キーの位置にある名前と、そのうち秘密らしいもの |
| `hidden`・`hidden_secretish` | 名前を出さないキーの数と、その中の秘密らしい区分 |
| `unkeyed` | コメントでも節の見出しでもなく、キーの無い行の数 |
| `encoding`・`nul` | UTF-16 のファイル。NUL を含むファイル |

- 名前を出すのは、リポジトリのコードと文書でもキーの位置にある語と、環境変数の形の大文字の名前だけ。`tests` の下の語は使わない。Slack の ID・UUID・長い 16 進の語は出さない。
- 限界：リポジトリでキーに使っている語と同じチャンネル名が、設定のキーの位置にあれば、`--names` の出力に出る。
- ID と同じ形の名前も区分は数える。`DBPASSWORD1` のようなキー名も同じ形になるため。ID の中の文字で数えることもある。
- `--vocabulary-repo` を指定しないと、道具のあるリポジトリの語だけを使う。道具のブランチが main より古い間は、main の checkout も指定する。
- 番号と対応するパスは、書庫の隣の 0600 の `.files.tsv` にある。パスには ID やチャンネル名が入るので、会話に出さない。

確かめ方：

1. 指定なしの出力の行を確かめる。区分と `kind` で判断できない番号は、`--names` で名前を確かめる。
2. **秘密の値を直接書くキーがあるファイルは除く。迷う場合も除く。** unit の `…_TOKEN_FILE`・`--token-file` のようなファイルの場所の指定や、台本の変数の名前だけなら除かない。
3. `no_keys` と `nul` の付いたファイルは、中身が値だけか、判定が読めていない可能性がある。`--names` の `place`・`kind`・`lines` で何のファイルか分からなければ除く。
4. 除くものがあれば、番号を一覧に足して作り直し、作り直した書庫でもう一度 `keys` を実行する。

```sh
python3 -B $A keys --archive <書庫> --drop <番号> --drop <番号> --expect <指紋> --exclude-list $EXCLUDE
python3 -B $A snapshot --profile pc07-config --exclude-list $EXCLUDE --replace <書庫>
```

- 番号は書庫ごとに変わる。`--drop` には、番号を確かめた `keys` の出力の指紋を `--expect` で指定する。指紋が違うと失敗する。
- `--replace` は、新しい書庫の作成と照合に成功した後で、前の書庫と、その名前の `.sha256`・`.summary.json`・`.excluded.txt`・`.files.tsv` を消す。作成か照合に失敗した場合は前の書庫が残る。**除くものがあって作り直すときは、必ず指定する。** この指定は `pc07-config` だけで使える。
- 前のファイルに消せないものがあれば、ほかを消してから `replace_failed removed=… remaining=… new_file=…` で失敗する。`new_file` の新しい書庫はできている。前の書庫の残りは、手で確かめて消す。
- 作り直しの `exclude_list listed=… excluded=… unused=…` で、一覧の数だけ除かれたことを確かめる。`unused` は、一覧にあって機械に無いパスの数。
- 後の作り直しでも `--exclude-list $EXCLUDE` を指定する。一覧が読めないと失敗する。この指定は `pc07-config` だけで使える。
- `check` は、書庫を作ったときに除いたものを書庫の記録から引き継ぐ。

中身を取り出すときは、0700 の新しいディレクトリに展開し、終わったら消す。

```sh
age -d -i <鍵> <書庫> | tar -xz -C <新しいディレクトリ>
```

## 合成の設定での check（`scripts/ops/release_offline_check.py`）

build した機械で、配布版の `check` を合成の設定だけで実行する。本番の設定・token・DB は使わない。

```sh
python3 -I release_offline_check.py --bin-dir <bundle>/bin
```

`slacklogger` は `--help`、`slacklogger-web`・`-directory`・`-membership`・`-avatars` は `check`。古い版のソースにはこの道具が無いので、build の台本の隣に写して使う。

本番の設定を新しい版が受け付けるかは、この道具では分からない。配置のときに、本番の機械で、入れた実行ファイルの `check` を本番の設定で実行する。
