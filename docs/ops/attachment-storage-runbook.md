# 添付の保存と配信の反映

添付を 07PC に暗号化して保存し、Web で配るための反映手順。仕様は [添付](../attachments.md) §5〜§7。秘密・ID・チャンネル名・ファイル名は書かず、報告にも出さない。

状態：本番は a〜e、f、g、e2、h と §11 まで済んでいる。f2・i は未適用。各段階は利用者の承認を得て、実機担当 1 名が行う。見えるようになるのは g の後。

## 0. 前提

- 07PC の定期再起動の日（隔週の月曜）とその前後 1 日に、e・f・i を置かない。d・e は 02:00 の DB のダンプと 05:10 の添付の取得の時間を避ける。
- 今の 07PC では pg_tde の provider の token が OpenBao の root token で、`slackdev` のプロセスが読める。下の専用の policy と token を作っても、`slackdev` で動くプロセスはサービス用の鍵を読める。この締め直しは別の作業。
- 本番で purge の worker と、本体を消す処理を動かさない。
- 大きさが変わった添付を日次で取り直す変更は h で反映する。内容は [添付](../attachments.md) §2・§7。
- この変更を含むソースから Web を build して出すときは、別の変更のための配布でも、先に c の migration と権限が要る。無いとメッセージ一覧が失敗する。収集の実行ファイルは台帳を読まない。
- f の後は、配信の記録の INSERT が付いている間、**この変更を含まない版の Web は起動の検査で失敗する。** 収集の修正など別のブランチから Web を出すときは、この変更を含むソースから build する。含まない版を出す・戻すときは、先に `attachments_web_log_revoke.sql` を適用する。
- Web に添付の配信を出すと、AI 用のログイン（`/api/v1/me/ai-session` の拡張セッション）でも、そのメンバーが読める添付をダウンロードできる。権限の判定と配信の記録はブラウザのログインと同じ。
- 取得の `too_large` の取り直し（[添付ダウンロードの運用](attachment-download-runbook.md)）と、`reconcile.py` の件数の確認を先に済ませる。

## 1. 順番

上から順に行う。g までで利用者が添付を見られる。e2 と h は g の翌日までに行う。f2 と i はその後でよい。

| 順 | 操作 | 始める条件 | 戻し |
| --- | --- | --- | --- |
| a | 鍵と OpenBao の token | 復旧用の鍵は NixOS の DB のダンプと同じ受取人 | KV の項目・policy・token を消す |
| b | 07PC の保存先 | a | 空なら消す |
| c の前半 | 06PC の build と試験、07PC へのバンドルの配置と確認 | 配るコミットが決まっていて、06PC の `pg_tde` の試験が合格している。DB を変えないので、収集の配置より前でもよい | 使わないバンドルは動作に影響しない |
| d | NixOS に固定した写しを置き、暗号化して、暗号文と一覧を受け取り場所へ送る | a、b、c の前半、07PC と NixOS の空き容量の確認 | 受け取り場所を消す。NixOS の暗号文は残る |
| c の後半 | ダンプ、migration 0024、ロールと権限、今の Web の起動の確認 | 4 時間の周期の版の配置と 1 時間の観察の終わり。この配置が migration 0023 を当てる | 追加だけなので残せる。収集は新しい表を読まない。今の Web が起動できることは c の 6 で確かめる。取り消すときは「c の戻し」 |
| e | 取り込み。1 チャンネルの 10 件、次に残り | d、c の後半 | 配信の経路が無いので、利用者には見えない |
| f | Web の新しい設定に切り替え、c で置いたバンドルで起動する | e | §4 の順 |
| g | Worker の更新と画面の確認 | f | 前の版 |
| e2 | 07PC をサービス用の鍵で照合し、暗号化の出力を NixOS の写しの置き場へ移して、写しを復旧用の鍵で照合 | e | — |
| h | 読み取り専用のロールの権限、取り直しの台本の入れ替え、NixOS の送り・写し・照合の timer | e2 | timer を止め、台本を戻す |
| f2 | Cloudflare の経路の合成データの試験 | g | 作ったものを消す |
| i | NixOS の本体の平文の削除。記録は残す | §7 の条件 | 戻せない |

h までは、d の後に増えた添付が Web に出ない。画面は「まだ保存していません」と表示する。

## 2. a〜c：鍵・保存先・DB

### a. 鍵

07PC で行う。版を固定した `age` の CLI を置き、`/srv/slacklogger/lab/bin/bao` を使う。管理者の token は画面と履歴に出さずに入力する。秘密鍵はファイルに書かない。

```sh
export BAO_ADDR=http://127.0.0.1:18206
read -rs BAO_TOKEN && export BAO_TOKEN
umask 077
mkdir -p ~/.config/slacklogger/attachments
KEY=$(age-keygen 2>/dev/null)
printf '%s\n' "$KEY" | age-keygen -y > ~/.config/slacklogger/attachments/service.recipient
printf '%s\n' "$KEY" | grep '^AGE-SECRET-KEY-' | tr -d '\n' |
    /srv/slacklogger/lab/bin/bao kv put -mount=k22 attachments/service identity=- > /dev/null
unset KEY
printf 'path "k22/data/attachments/service" {\n  capabilities = ["read"]\n}\n' |
    /srv/slacklogger/lab/bin/bao policy write slacklogger-attachments-read -
/srv/slacklogger/lab/bin/bao token create -orphan -period=768h \
    -policy=slacklogger-attachments-read -field=token > ~/.config/slacklogger/attachments/bao-token
unset BAO_TOKEN
```

- token の更新と残りの期限の確認には、`default` の policy の `renew-self`・`lookup-self` を使う。Web と取り込みが同じ token ファイルを使い、更新する。
- 復旧用の鍵は、NixOS の DB のダンプの受取人と同じ 1 本。公開鍵を NixOS の受取人ファイルとして使う。秘密鍵の写しの保管と復号の確認は i の条件。エージェントは秘密鍵を読まない。
- `service.recipient` は公開鍵。NixOS へ写す。

### b. 保存先

root で作り、`slackdev` の所有にする。親の `/srv/slacklogger` は root の所有。

```sh
install -d -o slackdev -g slackdev -m 700 /srv/slacklogger/attachments /srv/slacklogger/attachments-incoming
```

- どちらも `/srv/slacklogger/k22` の中に置かない。容量の監視は `k22` と `ledger-test` の合計に上限があり、超えると収集・PostgreSQL・OpenBao を止める。添付は合計で十数 GiB になる。

- 置き場は 0700 で作る。利用者を分けた後は、置き場とその下を group `slacklogger_attach` の 2750、本体を 0640 にする。変える手順は利用者分離の手順書にある。
- `slacklogger-web` と `slacklogger-attachments` は、置き場が 0700 か 2750 のときだけ開く。
- 2750 では、下のディレクトリか本体の権限、持ち主、group が置き場と合わないと、取り込みは `failed` になる。取り込みを実行する session が置き場の group に入っていないときも同じ。権限は §9「07PC の保存先の本体が失われた」の 4 のコマンドで調べる。session の group は `id -nG` で調べる。

i の前に、書き戻し（§9）の指定を 07PC の rsync で確かめる。NixOS で次を実行する。07PC に合成のファイルを入れる一時の置き場を作って消すので、利用者の承認が要る。

```sh
ssh slacklogger-wsl 'rsync --version | head -n 1'
src=$(mktemp -d)
mkdir -p "$src/ws/ab"
echo synthetic > "$src/ws/ab/synthetic.age"
chmod -R go-rwx "$src"
for pair in 700:D700,F600 2750:D2750,F640; do
    dst=$(ssh slacklogger-wsl 'mktemp -d "$HOME/rsync-check.XXXXXX"')
    ssh slacklogger-wsl "chmod ${pair%%:*} '$dst'"
    rsync -rt --ignore-existing --rsync-path='umask 027 && rsync' --chmod="${pair#*:}" \
        --exclude='.*' --include='*/' --include='*.age' --exclude='*' \
        "$src/" "slacklogger-wsl:$dst/"
    echo "$pair"
    ssh slacklogger-wsl "find '$dst' -printf '%y %m\n' | sort | uniq -c; rm -r '$dst'"
done
rm -r "$src"
```

合格は次の結果。違う場合は、i を始めずに利用者に報告する。

- `700:D700,F600`：`d 700` が 3 件、`f 600` が 1 件。
- `2750:D2750,F640`：`d 2750` が 3 件、`f 640` が 1 件。

### c. build と DB

前半は 2 と「build とバンドル」。DB を変えない。後半は 1 と 3〜8。9 は h で行う。

1. 直前に DB の暗号化ダンプを取り、照合する。
2. 「build とバンドル」のとおりに、06PC で build と正式な試験を通し、実行ファイルを 07PC の新しいバンドルに置いて確かめる。
3. migration の適用 SQL を作る。本番では `slacklogger migrate` を使わない。

   ```sh
   python3 -B scripts/generate_migration_apply.py migrations/0024_attachment_storage.sql --output <出力>
   psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 -f <出力>             # 確認して ROLLBACK
   psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 -v apply=1 -f <出力>  # 適用
   ```

   SQL は、直前の版が 23 であることと、全表が `tde_heap` であることを確かめる。23 は収集の `message_detached_files` で、先に本番に当たっていないと中止する。`tables without tde_heap` で止まった場合は「全表が `tde_heap` でないという中止」。
4. 取り込みのロールを作る。所有者はロールを作れないので、superuser の接続を使う。パスワードは `\password` で設定し、`pg_hba` で接続が許されることを確かめる。`slacklogger_k22` の CONNECT はロールごとに付けているので、このロールにも付ける。

   ```sql
   CREATE ROLE slacklogger_attachment_importer LOGIN NOSUPERUSER NOCREATEDB
       NOCREATEROLE NOINHERIT NOREPLICATION NOBYPASSRLS;
   GRANT CONNECT ON DATABASE slacklogger_k22 TO slacklogger_attachment_importer;
   ```

5. 権限を付ける。確認、適用の順。Web への配信の記録の INSERT はここでは付けない。

   ```sh
   psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 -f scripts/ops/owner-grants/attachments_grants.sql
   psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 -v apply=1 -f scripts/ops/owner-grants/attachments_grants.sql
   ```

6. 今の Web が次の起動に成功することを、Web のロール本人の接続で確かめる。SQL は読むだけで、686b8bd の起動の検査をそのまま写したもの。TLS の直しの版 6e60593 は、686b8bd と依存の版だけが違う。検査は `current_user` と `session_user` を見るので、所有者から `SET ROLE` しても代わりにならない。

   ```sh
   psql "$WEB_URL" -X -v ON_ERROR_STOP=1 -f scripts/ops/owner-grants/web_role_check_686b8bd.sql
   ```

   - `WEB_URL` は今の Web の DB の接続ファイルの中身。画面と記録に出さない。
   - `old_web_startup_allowed=true` で合格。出力が `true` の 1 行だけなら、c を終える。
   - `false` なら、続く `extra=` の行が原因の候補。本番の既定権限やロールの所属で、新しい表や sequence の権限が Web のロールに付くかは未確認。原因の権限を所有者が `REVOKE` し、`true` になるまで確かめる。`true` になるまで Web を再起動しない。
   - 07PC の定期再起動（隔週の月曜の 03:00）の直前には c を始めない。再起動の前に、この確認まで終わらせる。
   - Web の切替（f）より前に Web を再起動する別の作業があるときも、先にこの確認を通す。

7. `~/.config/slacklogger/attachments/` に、取り込みの DB の接続ファイルと `importer.json` を 0600 で置く。

   ```json
   {"version": 1,
    "database_url_file": "/home/slackdev/.config/slacklogger/attachments/importer-database-url",
    "workspace_id": "<対象の workspace の UUID>",
    "object_root": "/srv/slacklogger/attachments",
    "key_version": "k22-attach-v1",
    "key": {"openbao": {"address": "http://127.0.0.1:18206", "mount": "k22",
        "path": "attachments/service", "field": "identity",
        "token_file": "/home/slackdev/.config/slacklogger/attachments/bao-token"}}}
   ```

8. `slacklogger-attachments --config <importer.json> token-status` で、期限が出て更新できることを確かめる。
9. h の前に、読み取り専用のロール `slacklogger_readonly` の権限を付け直す（[読み取り専用のロール](readonly-db-role.md) の 5.1・5.2。superuser の操作で、利用者の承認が要る）。付け直すまで、このロールは台帳と `files.unavailable_reason` を読めず、診断の `db.attachment_ledger` は不明になる。不明は通知されない。付け直した後、診断でこの項目が OK になることを確かめる。

#### build とバンドル

build と正式な試験は 06PC の WSL で行う。07PC では build も試験もせず、置いた実行ファイルの動作だけを確かめる。

06PC：

1. 反映するコミットの `git archive` を、新しいディレクトリに展開する。build の前に、展開した直下で全ファイルの一覧を作る。バンドルの識別子は、この一覧の sha256 の先頭 12 桁。

   ```sh
   find . -type f -print0 | LC_ALL=C sort -z | xargs -0 sha256sum -- > <記録の置き場>/source.manifest
   sha256sum <記録の置き場>/source.manifest | cut -c1-12
   ```

2. そのソースで、正式な試験（`pg_tde` の DB 試験を含む）を通す。`slacklogger-web` と `slacklogger-attachments` を release で build する。cache と容量は `docs/rust-build-storage.md` に従う。終了後に一覧を作り直し、build の前と同じことを確かめる。
   - build の前の更新時刻の扱いと、build の記録の確認は、`docs/rust-build-storage.md` の「ソースを切り替えて build するとき」に従う。更新時刻を変えても、一覧の値は変わらない。
3. 実行ファイルは、build の排他を持ったまま `<記録の置き場>/artifacts/` へ写し、sha256 を記録する。可変の cache の中の実行ファイルは配らない。

07PC への写し：

4. `artifacts/` の実行ファイルと `source.manifest` を、NixOS を経由して 07PC へ送り、実行ファイルごとの新しいバンドルに置く。今あるバンドルは変えない。

   | 実行ファイル | バンドル |
   | --- | --- |
   | `slacklogger-web` | `~/slacklogger-web-runtime-<識別子>/` |
   | `slacklogger-attachments` | `~/slacklogger-attachments-runtime-<識別子>/` |

   それぞれ、実行ファイルを `bin/` に 500 で置き、`source.manifest` を直下に置く。`binaries.sha256` は、バンドルの直下で `sha256sum bin/<名前> > binaries.sha256` を実行して作る。この 2 つのファイルは 400。最後に `bin/` とバンドルのディレクトリを 500 にする。

07PC で確かめる。次のどれも DB と Slack に接続しない。違えば c を止めて報告する。

5. `binaries.sha256` の値が 06PC の記録と一致し、`source.manifest` の sha256 の先頭がバンドルの名前と一致する。
6. `ldd <実行ファイル>` に `not found` が無い。`slacklogger-web` は、`ldd <実行ファイル> | awk '{print $1}' | sort | sha256sum` が今の Web と同じ。
7. 今の Web の `ExecStart` と同じ環境と `--config` で、`<Web の新しいバンドル>/bin/slacklogger-web --config <今の設定> check` が `browser_check_ok`。
8. `<添付の新しいバンドル>/bin/slacklogger-attachments --help` が終了コード 0。

この後の 07PC の `slacklogger-attachments` は、添付の新しいバンドルの `bin/` のもの。07PC で使う SQL と台本は、同じコミットの `git archive` を新しいディレクトリに展開して使う。その中では build しない。

#### 全表が `tde_heap` でないという中止

適用の SQL が `tables without tde_heap: N` で止まると、確認の実行でも適用でも、何も変わらない。所有者の接続で、読むだけの SQL で原因を分ける。

```sql
BEGIN READ ONLY;
SHOW default_table_access_method;
SELECT c.relname, a.amname
FROM pg_class c
JOIN pg_namespace n ON n.oid = c.relnamespace
LEFT JOIN pg_am a ON a.oid = c.relam
WHERE n.nspname = 'public' AND c.relkind IN ('r', 'm') AND a.amname IS DISTINCT FROM 'tde_heap';
ROLLBACK;
```

- 一覧が空で、既定が `tde_heap` でない：0024 の新しい表が既定の方式で作られるのが原因。その接続にだけ既定を指定して、確認からやり直す。ロールと DB の設定は変えない。確認の実行が `migration 24 checked` を出して ROLLBACK まで通ってから適用する。

  ```sh
  PGOPTIONS='-c default_table_access_method=tde_heap' \
      psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 -f <出力>
  PGOPTIONS='-c default_table_access_method=tde_heap' \
      psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 -v apply=1 -f <出力>
  ```

- 一覧に表がある：0024 より前からある表。表を作り替えずに c を止め、表の名前と方式を利用者に報告する。
- 指定を付けても同じ中止になる：c を止めて報告する。

#### c の戻し

e の取り込みの前なら、0024 を取り消せる。この変更を含む版の Web と `slacklogger-attachments` を止めるか戻してから、確認、適用の順で実行する。

```sh
psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 -f scripts/ops/owner-grants/attachments_0024_revert.sql
psql "$OWNER_URL" -X -v ON_ERROR_STOP=1 -v apply=1 -f scripts/ops/owner-grants/attachments_0024_revert.sql
```

- 落とすもの：表 `file_objects`・`file_access_log`、その trigger の関数 2 つ、列 `files.unavailable_reason`、`files.checksum` の統計の設定、`_sqlx_migrations` の 24 の行、取り込みのロールの権限。
- 残るもの：Web のロールの `files` の列の SELECT と、取り込みのロール。ロールを消すときは、接続が無いことを確かめて `DROP ROLE` する。
- 台帳か配信の記録に行がある場合と、`unavailable_reason` の入った行がある場合は、何も変えずに中止する。
- **台帳に行が入った後は取り消さない。**台帳は、保存した本体を照合して配るための唯一の記録。取り込みの後に戻すのは、Web の版（§4）と timer（h）まで。
- `files` にも排他のロックを取る。5 秒で取れないと中止するので、時間を置いてやり直す。
- 入れ直すときは、同じ適用の SQL と権限の SQL を使う。

0024 を当てた後に、収集の移行 0023 `message_detached_files` も取り消す必要が出た場合は、先に 0024 を取り消す。0023 の取り消し SQL は、最新の版が 23 でないと中止する。

1. 上の手順で 0024 を取り消す。適用の記録の最新が 23 になる。
2. 収集を、`message_detached_files` を使わない版へ戻す。
3. `scripts/ops/owner-grants/message_detached_files_0023_revert.sql` を確認、適用の順で実行する。適用の記録の最新が 22 になる。表に行があると中止する。この取り消しは、0024 とは別に利用者の承認を得る。

- 収集を旧い版に戻すだけなら、移行は取り消さない。
- **台帳に行が入った後は 0024 を取り消せないので、0023 も取り消せない。**収集は旧い版に戻し、表は残す。
- 0023 も取り消した後で添付を入れ直すときは、先に 0023 を当て直す。0024 の適用の SQL は、最新の版が 23 でないと中止する。

## 3. d〜h：暗号化・取り込み・写し

### 容量

暗号文は平文とほぼ同じ大きさになる。

- 07PC：取り込みが終わるまで、受け取り場所と保存先の 2 つ分が要る。NixOS の取得ディレクトリの大きさを、07PC の C ドライブの空きと容量監視の下限と比べてから送る。下限を切ると、容量監視が SlackLogger の system unit を止める。
- 07PC：d の送りの前と e の前に、下の「容量の監視の確認」を通す。
- NixOS：暗号文は 1 つだけ持つ。暗号化の出力は、07PC が保存した後に写しの置き場へ移し、別の写しを作らない。取得ディレクトリのほかに要るのは暗号文の 1 つ分で、これから取る添付は、平文と合わせて 2 つ分になる。d の前に、読むだけで確かめる。

  ```sh
  du -sh ~/slack-attachments ~/slack-attachments-encrypted ~/slack-attachments-copy 2>/dev/null
  df -h ~
  ```

  追加で要るのは、本体と記録の合計の 1 倍と、これから取る分の 2 倍。引いた後の空きが 60 GiB を下回るなら、d を始めず、進め方を利用者と決める。取得は空きが 50 GiB を下回ると止まる。診断の `attachments.disk` は、60 GiB を下回ると WARN、50 GiB を下回ると FAIL。
- 2026-11-27 03:06 の NixOS の実測：本体 9.3 GiB、記録 3 ファイル 0.14 GiB、空き 88.5 GiB。取得の途中で、大きすぎて未取得の分の申告が 3.7 GiB 残る。全部を取って反映すると、空きは約 72 GiB になる。その後は、添付が月に約 1 GiB 増えると仮定すると月に約 2.6 GiB 減り、約 4 か月半で 60 GiB、約 8 か月で 50 GiB に届く。
- 記録 3 ファイルは毎日中身が変わる。保存した暗号文と台帳の行は消せないので、週 1 回だけ保存する。週 1 回でも、07PC の保存先と NixOS の写しの置き場が、それぞれ年に約 8 GB 増える。毎日保存すると約 53 GB になる。

### 容量の監視の確認

容量の監視は、C ドライブの空きのほかに、`/srv/slacklogger/k22` と `/srv/slacklogger/ledger-test` の合計と、pgdata にも上限がある。超えると監視が終了し、収集・PostgreSQL・OpenBao も止まる。動いている監視は、起動した時の台本の上限を使う。台本を置き換えた後に監視を起動し直していなければ、古い上限のままになる。考え方は [容量監視の上限変更手順](capacity-monitor-update.md) の「大きく書く作業の前の確認」と同じ。

まず書く量を見積もる。d の受け取り場所と、e の保存先は、それぞれ NixOS の暗号文の大きさ（`du -sh ~/slack-attachments-encrypted/objects`）。続けて行う場合は両方を足す。次に、読むだけの確認をする。

```sh
ssh slacklogger-wsl 'set -e
for d in /srv/slacklogger/attachments /srv/slacklogger/attachments-incoming; do
    case $(realpath "$d") in
        /srv/slacklogger/k22/*|/srv/slacklogger/ledger-test/*) echo "inside_monitored $d"; exit 1 ;;
    esac
done
cat /srv/slacklogger/k22/evidence/capacity-monitor.safe.json; echo
du -scm $(ls -d /srv/slacklogger/k22 /srv/slacklogger/ledger-test 2>/dev/null) | tail -n 1
grep -oE "r\[.(aggregate_bytes|production_pg_bytes).\]>[0-9]+\*1048576" /usr/local/libexec/slacklogger/capacity-monitor-v2.py
systemctl show -p ActiveEnterTimestamp slacklogger-k22-capacity
stat -c %y /usr/local/libexec/slacklogger/capacity-monitor-v2.py'
```

合格は次の全部。違えば進めず、利用者に報告する。

- `inside_monitored` が出ない。
- `stop_reason` が `null`。
- 合計（MiB）と `production_pg_bytes` が、台本の上限より 2 GiB 以上下。添付は監視の対象の外に書くので、書く量はこの 2 つに足さない。
- `c_free_bytes` から書く量を引いて、50 GiB 以上残る。WSL の仮想ディスクは、中で消しても C ドライブの空きに戻らないので、消す予定の受け取り場所の分も引く。
- 監視の `ActiveEnterTimestamp` が台本の更新時刻より後。前の場合は、動いている上限を確かめるまで進めない。

### d. 固定した写しを置き、暗号化して送る

NixOS で行う。timer と手の実行は、同じ固定した写しを使う。コミットは、06PC で build して 07PC のバンドルに置いたものと同じにする。

```sh
cd ~/src/slacklogger
sh scripts/attachments/encrypted/install_runtime.sh <反映するコミット>
R=~/.local/share/slacklogger-attachments/current
```

- 写しは `~/.local/share/slacklogger-attachments/<コミット>` に読み取り専用で置き、`current` を切り替える。前の版は残る。戻すときは、前のコミットを指定して同じコマンドを実行する。
- 作業中の checkout を変えても、`current` の中身は変わらない。以下の `$R` はこの `current`。
- 手で実行する前に、`age` を unit と同じ場所から使えるようにする：`export PATH=$HOME/.local/share/slacklogger-ops/age/bin:$PATH`。置き方は `deploy/nixos/slacklogger-k22-backup.service` の先頭。

取得ディレクトリは読むだけ。

```sh
E=~/slack-attachments-encrypted
python3 -I -B $R/encrypt_for_import.py \
    --source ~/slack-attachments --out "$E" --copy ~/slack-attachments-copy \
    --service-recipient <service.recipient> --recovery-recipient <recovery.recipient> \
    --key-version k22-attach-v1
rsync -rt --ignore-existing --exclude='*.part' --chmod=D700,F600 \
    "$E/objects" slacklogger-wsl:/srv/slacklogger/attachments-incoming/
rsync -t --chmod=F600 "$E/import.jsonl" slacklogger-wsl:/srv/slacklogger/attachments-incoming/
```

`result=pass` でなければ送らない。`quarantine_files` と `quarantine_unmapped` の件数を報告する。`quarantine_unmapped` は file ID の付かない隔離の本体で、取り込まれるが、どの添付のものか分からない。取得の実行中は、記録を書く前の本体がここに数えられることがあるので、取得が終わってから暗号化する。

### e. 取り込み

e は、4 時間の周期の版の収集を本番に配置し、1 時間の観察が済んでから始める。添付を退避しない直し `3866280` は 4 時間の周期の版にあり、それより前の版には無い。**直しのある収集が動くまで e を始めない。** 直しの無い収集は、台帳に本体が入った後で添付の名前・MIME・大きさが版の新しい記録で変わると、Web から外して削除の作業項目を作る。本体は残る。e の後に収集を直しの無い版へ戻した場合も同じ。

07PC で、最初は 1 チャンネルの 10 件に `--only` を付ける。file ID の一覧は 0600 のファイルにし、内容を出さない。合格したら全件を取り込む。

```sh
slacklogger-attachments --config <importer.json> import \
    --source /srv/slacklogger/attachments-incoming [--only <一覧>]
```

- 合格は、終了コード 0 と `result=pass`。`current_files` が `ready`・`held_*`・`detached` の合計と一致し、`failed=0`。`detached` が 1 以上なら件数を報告し、§8 で扱う。
- 全件の取り込みが合格したら、受け取り場所の `import.jsonl` と `attachments-incoming/objects` の写しを消す。
- 続けて NixOS で、取り込んだ暗号文を `sent.list` に記録する。次の日次の送りが全件を送り直さないようにするため。記録するのは、d で送った一覧に載る暗号文だけ。出力の `import.jsonl` を読むので、d の後に暗号化を実行していないことが条件。

  ```sh
  python3 -I -B -c 'import json, sys; [print("%s/%s.age" % (r["object_ref"][:2], r["object_ref"])) for r in map(json.loads, open(sys.argv[1], encoding="utf-8")) if r.get("type") == "object"]' \
      ~/slack-attachments-encrypted/import.jsonl | LC_ALL=C sort -u \
      > ~/slack-attachments-encrypted/sent.list
  ```

### e2. 全件の照合

1. 07PC：`slacklogger-attachments --config <importer.json> verify` が `result=pass`。
2. NixOS：暗号化の出力を写しの置き場へ移し、足りない分を写して、復旧用の鍵で全件を復号して照合する。鍵のパスは `age` に渡すだけで、中身を表示しない。

   ```sh
   export SLACK_ATTACH_REMOTE_COMMAND='<添付の新しいバンドル>/bin/slacklogger-attachments --config <importer.json>'
   sh $R/pull_copy.sh
   RECOVERY_IDENTITY=<復旧用の秘密鍵のパス> sh $R/verify_copy.sh
   ```

   - `pull_copy.sh` は、先に `move_staged.sh` で移す。07PC の台帳と名前・大きさ・指紋が合う暗号文だけを改名で移し、写し先のファイルは置き換えない。写し先に同じ中身があれば、出力の側の名前だけを消す。移した先がディスクに書かれたことを確かめてから、元の名前を消す。
   - 続けて、NixOS に無い分だけを 07PC から写す。移す処理ができなかった場合は、何も写さない。
   - `move:` の行が `result=pass` であることを確かめる。`unlisted` は台帳に無い暗号文で、動かさない。1 以上なら件数を報告する。

3. 件数と不一致を利用者に報告する。

添付を失わないために、次の順を崩さない。

1. 暗号化する。平文は NixOS に残る。
2. 07PC が取り込み、サービス用の鍵で読み戻してから台帳に入れる。
3. 台帳と大きさ・指紋が合う暗号文だけを、写しの置き場へ移す。移した後も NixOS の暗号文は 1 つある。
4. 写しの置き場を、復旧用の鍵で全件復号して照合する。
5. 平文を消すのは、i の条件を満たした後だけ。

### h. NixOS の timer と取り直しの台本

先に次の 2 つを行う。

1. c の 9 の読み取り専用のロールの権限の付け直し。
2. 大きさが変わった添付の取り直しの台本の入れ替え。変わるのは、07PC の `~/attachment-worklist-db/make_worklist.py`、NixOS の `~/slack-attachments/code/wsl_make_worklist.py` と `refresh_from_db.sh` の 3 つ。はじめの 2 つは同じ中身。内容は d で指定したコミットの `scripts/attachments/code/`。05:10 の取得の時間を避け、今のファイルを `.before-refetch` の名前で残してから置き換える。権限は 700。置いた 3 つの sha256 がそのコミットの内容と同じことを確かめる。次の日次の取得が成功し、出力に `size_changed` の行が出ることを確かめる。戻すときは `.before-refetch` を元の名前に戻す。

`~/.config/slacklogger-attachments.env` を 0600 で作る。項目は `deploy/nixos/slacklogger-attachments-send.service` の先頭と、週 1 回の照合に必須の `RECOVERY_IDENTITY`。手の実行でも読み込むので、空白を含む値は引用符で囲む。`RECOVERY_IDENTITY` が無いと照合は失敗する。NAS へも写すときは `SLACK_ATTACH_NAS` を足す。

unit は d で置いたコミットのものを使う。`cat $R/COMMIT` で版を確かめ、そのコミットの `deploy/nixos/slacklogger-attachments-*` を `~/.config/systemd/user/` へ置く。`daemon-reload` の後に `send`・`copy`・`copy-verify` の timer を有効にし、各 service を 1 回手で実行して結果を確かめる。続けて診断で、`attachments.send`・`attachments.store_copy`・`attachments.store_verify`・`db.attachment_ledger` が OK であることを確かめる。

- 各 service は `current` の中身が `SHA256SUMS` と合うことを確かめてから実行する。版を変えるときは `install_runtime.sh` を実行する。unit が変わった版では、unit も置き直して `daemon-reload` する。
- 日次の `send` は、取得の実行中なら終わるまで最長 1 時間待ち、終わらなければ失敗する。取り込みが合格すると、受け取り場所の暗号文と `import.jsonl` を消し、暗号化の出力を写しの置き場へ移し、続けて 1 年を過ぎた配信の記録を消す。取り込みが失敗したときは受け取り場所に残り、何も移さない。
- 日次の `copy` は、移し残しを移してから、NixOS に無い分だけを写す。台帳を読むので、設定のファイルが要る。
- 移す処理と写しの処理は、`~/slack-attachments-copy.lock` で同時に動かないようにする。写しの置き場は、暗号化の出力と同じファイルシステムに置く。違うと、移す処理は `cross_device` で失敗し、何も移さない。
- 記録 3 ファイルの写しは、週 1 回だけ保存する。
- 週 1 回の `copy-verify` は、07PC の `verify` をサービス用の鍵で実行してから、NixOS の写しを復旧用の鍵で照合する。診断の `db.attachment_ledger` は、`verify` で合った時刻が 15 日を超える行があると WARN になる。
- 照合を復号なしで行うのは、`verify_copy.sh --ciphertext-only` と明示したときだけ。timer では使わない。
- i の条件にする 14 日間の失敗の件数は、`slacklogger_health.py --only attachments. --json` の `failed_runs_14d` と、`attachments.fetch` の `failed_runs` で数える。

## 4. f：Web

1. 今の Web の設定の写しに `attachments` を足した、新しい設定ファイルを作る。今の設定は変えない。

   ```json
   "attachments": {"object_root": "/srv/slacklogger/attachments",
       "key": {"openbao": {"address": "http://127.0.0.1:18206", "mount": "k22",
           "path": "attachments/service", "field": "identity",
           "token_file": "/home/slackdev/.config/slacklogger/attachments/bao-token"}}}
   ```

2. 今の Web の `ExecStart` と同じ環境で、`<Web の新しいバンドル>/bin/slacklogger-web --config <新しい設定> check` を通す。
3. 新しいバンドルと設定を指す drop-in を置き、`daemon-reload` する（[Web の切替](worker-ui-deploy-runbook.md) §2）。ここではまだ再起動しない。
4. Web の暫定の守り `90-interim-guard.conf` が入っている場合は、守りを作り直す。守りは作ったときのバンドルと設定しか Web に見せないので、作り直さないと新しい版が起動しない。drop-in の番号は 90 より小さくする。3 から 5 の再起動までは続けて行う。

   ```sh
   ssh slacklogger-wsl 'python3 -I ~/os-users-interim/interim_guard.py web --precheck'   # result=precheck_passed
   ssh slacklogger-wsl 'python3 -I ~/os-users-interim/interim_guard.py web --write'      # result=written
   ssh slacklogger-wsl 'systemctl --user daemon-reload'
   ```

5. `systemctl --user show -p ExecStart` で、次の起動が新しいバンドルと新しい設定になることを確かめる。違えば権限を付けない。`attachments_web_log_grant.sql` を確認、適用の順で実行し、続けて Web を再起動する。間にほかの再起動を挟まない。**今の Web は、配信の記録の INSERT があると起動の検査で失敗する。**
6. 確認：unit が active で再起動が増えていない。Web の unit は `StandardOutput` と `StandardError` が `null` なので、journal にはアプリの行が出ない。代わりに、添付の token の `last_renewal_time`（`~/.config/slacklogger/attachments/bao-token` で `bao token lookup`）が再起動の後であることを確かめる。Web は起動の直後に鍵を読み、token を更新する。鍵が読めたかは、g の利用者のダウンロードで確かめる。匿名の GET（添付の経路を含む）と、形式の合う偽のセッションの GET が 401（DB を読めないと 503）。守りを作り直した場合は、`interim_check.py --unit slacklogger-trial-web-team.service` が `result=pass`。診断が悪化していない。
7. 戻し：**先に** `attachments_web_log_revoke.sql` を適用する。次に 3 の drop-in を消して `daemon-reload` し、守りがある場合は `interim_guard.py web --write` と `daemon-reload` で作り直してから再起動する。戻したまま再起動しても起動するように、順番を守る。切り替えをやり直すときは、3 の drop-in を置くところから行う。

## 5. f2：Cloudflare の経路の試験

g の後に行う。

本番の Worker と DB に触れない。試験用の別名の Worker と VPC Service を 1 組作り、合成データだけを返す試験用のサーバー（NixOS への一時のトンネル）につなぐ。終わったら Worker・VPC Service・トンネルを消す。作る前に、作るものと費用がかからないことを利用者に示して承認を得る。

確かめること：

1. 1 GiB の取得と SHA-256 の一致。
2. `curl --limit-rate 700k`（約 25 分）と、`100k` で 10 分。
3. 最初の応答を 60 秒遅らせた場合。
4. サーバーが途中で切ったとき、利用者側が失敗になる。
5. 管理画面の CPU 時間とエラー。

2 で切れた場合は、秒数と区分を報告し、大きいファイルの扱い（Range、LAN 内の経路、Google ドライブなどの別の経路）を決め直す。

## 6. g：Worker と画面

1. [Worker の反映](worker-ui-deploy-runbook.md) §3 で、`worker.mjs` と静的ファイルを反映する。利用者が Mac で実行する。新しい画面もここで公開される。
2. 利用者が画面で、画像の表示とファイルのダウンロードを確かめる。ここまでで公開は終わり。
3. 後で、利用者が最大のファイルを 1 件ダウンロードし、手元の SHA-256 を台帳の値と照合する。結果だけを記録する。
4. 1 週間後に、管理画面の要求数とエラーを見る。
5. 戻し：前の版へ rollback する。

## 7. i：NixOS の本体の平文の削除

消すのは `~/slack-attachments/` の `blobs/` と `quarantine/` だけ。記録は消さない。記録を消すかは、下の「未決」。

- 隔離の本体と file ID の対応は `logs/attempts.jsonl` からしか作れない。この対応は 2 か所に残す。台帳（隔離の本体の行の file ID）と、記録 3 ファイルの暗号化した写し（07PC の保存先と NixOS の写し）。元の `manifest.jsonl`・`failures.jsonl`・`logs/` も NixOS に残す。
- 取得は `manifest.jsonl` を見て取得済みを飛ばすので、そのまま続けられる。確認用ファイルの照合も手元の本体を読まない。
- 日次の暗号化は、受領の一覧にある本体を読み直さないので、そのまま続けられる。`~/slack-attachments-encrypted/` の `receipts.jsonl` と、`~/slack-attachments-copy/` の暗号文は消さない。日次の暗号化は写しの置き場の暗号文を読み直し、欠けや違いがあると止まる。
- 消した後に大きさが変わった添付を取り直すと、前の版は平文が無い。日次の暗号化は、前の版の暗号文が写しの置き場にあることを確かめて一覧から外し、`replaced_after_deletion` に件数を出す。確かめられなければ `source_missing` で止まる。
- `error_bodies/`・`tmp/`・`~/slack-attachments-test/` は台帳に入らないので、この手順では消さない。
- 消した後は、受取人の鍵を替えるときに NixOS で暗号化し直せない。`reconcile.py` と `verify_blobs.py` は本体が無いので合わなくなる。

条件：

1. 取得の取り直し、e2、h が済み、14 日間の取得・送り・取り込み・写し・照合の失敗が 0。
2. 利用者の承認。利用者が復旧用の秘密鍵の写しをパスワード管理に入れ、取り出した写しで暗号文 1 件を復号できている。§2 b の書き戻しの指定の確認が合格している。
3. 消す当日に、取得と送りの timer を止め、実行中の取得と送りが無いことを確かめて、次を順に通す。1 つでも合格しなければ消さない。
   1. 今の記録 3 ファイルを保存して送り、成功する。続けて、暗号化だけを `--records now` でもう一度実行し、`result=pass` と `new=0`。

      ```sh
      set -a; . ~/.config/slacklogger-attachments.env; set +a
      SLACK_ATTACH_RECORDS=now sh $R/send_and_import.sh
      python3 -I -B $R/encrypt_for_import.py --records now \
          --source ~/slack-attachments --out ~/slack-attachments-encrypted \
          --copy ~/slack-attachments-copy \
          --service-recipient "$SERVICE_RECIPIENT" --recovery-recipient "$RECOVERY_RECIPIENT" \
          --key-version "$KEY_VERSION"
      ```

   2. 07PC の `verify` が `result=pass`。
   3. `sh $R/pull_copy.sh` が成功する。
   4. 復旧用の鍵で、取得ディレクトリまで照合し、`result=pass`。

      ```sh
      RECOVERY_IDENTITY=<復旧用の秘密鍵のパス> sh $R/verify_copy.sh --source ~/slack-attachments
      ```

      この照合が確かめること：台帳の全件が NixOS の写しにあり、復旧用の鍵で復号できる。`blobs/` と `quarantine/` の全ファイルを読み、中身が台帳にある。`manifest.jsonl` の `ok` の版と `attempts.jsonl` の隔離の本体の、file ID と指紋の組が全部台帳にある。今の `manifest.jsonl`・`failures.jsonl`・`attempts.jsonl` の写しが台帳にある。

消した後、`fstrim` し、3 の 4 をもう一度実行して `source_files=0` と `result=pass` を確かめてから、timer を戻す。SSD に残る断片が読めないことは保証できない。`~/slack-attachments-copy/` の暗号文は残す。NixOS にある暗号文はこれだけになる。

### 未決：NixOS に残る平文の記録

本体を消した後も、次は NixOS に平文で残る。

- `manifest.jsonl` と控え：ファイル名・チャンネル名・利用者の ID・permalink を含む。
- `input/` の取得の一覧：URL とファイル名を含む。
- `index.sqlite*`・`exports/`：記録から作った索引と出力。
- `failures.jsonl`・`logs/`・暗号化の出力の `receipts.jsonl`：`logs/attempts.jsonl` は ID・指紋・区分だけ。

**これらを消すかは未決。**取得を 07PC に移す段階で、利用者が決める。消す場合は、先に次の変更が要る。どれも未実装。

- 取得が取得済みを飛ばす一覧を、NixOS の `manifest.jsonl` でなく 07PC の台帳の `skip-ids` から作る。取得の結果の記録は、07PC に置くか、暗号化して持つ。
- 日次の暗号化を、平文の記録 3 ファイルに頼らない形にする。今は `manifest.jsonl` で保存する本体を決め、`logs/attempts.jsonl` で隔離の本体の file ID を決める。
- 暗号化の出力の `receipts.jsonl` の扱いを決める。消すと、暗号化済みの本体を飛ばせない。
- 記録を読むほかの道具の扱いを決める。取得の取り直しの道具、§8 の取り直しの一覧、`reconcile.py`、索引の作成が読む。

## 8. 公開し直せない添付と診断の WARN

一度公開した添付の大きさが変わると、新しい大きさの本体を保存するまで Web に出ない。前の版の本体と台帳の行は残る。日次の取得が取り直し、次の送りと取り込みで公開する。取り込みは、行の今の大きさと違う本体を `detached` に数え、合格のままにする。消えた行と `purged` の行も `detached` に数える。

診断の `db.attachment_ledger` は、今の大きさの本体を保存していない添付があると WARN になる。`db.attachment_retirements` は、直しの無い版の収集か削除ありの構成が退避した添付が、保存済みに戻っていないと WARN になる。

1. 次の日次の取得と取り込みの後も `detached` か WARN が残るかを確かめる。日次の取得の出力の `size_changed` と `refetch` も見る。
2. 一度公開して今は出ていない添付の内訳を、読むだけの SQL で件数にする。

   ```sql
   BEGIN READ ONLY;
   SELECT f.state,
          EXISTS (SELECT 1 FROM file_objects o WHERE o.workspace_id = f.workspace_id
                  AND o.slack_file_id = f.slack_file_id AND o.origin = 'fetched'
                  AND o.content_bytes = f.size_bytes) AS current_size_stored,
          count(*)
   FROM files f
   WHERE EXISTS (SELECT 1 FROM file_objects o WHERE o.workspace_id = f.workspace_id
                 AND o.slack_file_id = f.slack_file_id AND o.origin = 'fetched'
                 AND o.hold_reason IS NULL)
     AND (f.state <> 'ready' OR NOT EXISTS (
              SELECT 1 FROM file_objects o WHERE o.workspace_id = f.workspace_id
              AND o.object_ref = f.object_ref
              AND (f.size_bytes IS NULL OR o.content_bytes = f.size_bytes)))
   GROUP BY 1, 2 ORDER BY 1, 2;
   ROLLBACK;
   ```

   消えた行と、別の中身で `ready` の行は、`detached` には数えるが、この SQL には出ない。`current_size_stored` が `false` の行は、新しい版の取得を待っている。
3. `current_size_stored` が `false` のまま残るのは、日次の取得が取れていないか、NixOS が保存した版を 07PC が持っていないとき。日次の取得が取れない原因は、`manifest.jsonl` のその添付の最後の行で確かめる。恒久的な失敗と URL が無いものは、Slack で削除されたか取れる期間を過ぎた可能性があるので、件数を報告する。大きさの不一致は `quarantine/` に残り、次の日も取り直す。07PC に版が無いときは、次の道具で対象の一覧と取得リストを NixOS で作る。取得の担当と調整してから使う。

   ```sh
   set -a; . ~/.config/slacklogger-attachments.env; set +a
   python3 -I -B $R/make_refetch_list.py --root ~/slack-attachments --label <日付>
   ```

   - 道具が 07PC の `slacklogger-attachments refetch-ids` を実行する。対象は、一度公開した後、今の大きさの本体が保存されていない添付。名前や MIME だけが変わったものは入らない。
   - 今の URL は、日次の取得と同じ WSL の `make_worklist.py` で取る。07PC の DB は読むだけで、Slack の `files.info` を呼ぶ。WSL の一時ファイルは消す。
   - `input/` に、取得リストと file ID の一覧を 0600 で作る。同じ名前があれば作らない。出力は件数とファイル名だけ。取得は始めない。
   - `without_url` は URL が取れない件数。Slack で削除されたものと、取れる期間を過ぎたものは取り直せないので、件数を報告する。
4. 利用者の承認の後に取得する。

   ```sh
   python3 -B ~/slack-attachments/code/fetcher.py --root ~/slack-attachments \
       --worklist ~/slack-attachments/input/worklist.refetch-<日付>.jsonl \
       --refetch-file-ids ~/slack-attachments/input/refetch-ids.refetch-<日付>.txt
   ```

   `check_row=no` の一覧は、確認用ファイルの行が無いので、取得が `canary_not_in_worklist` で止まる。確認の方法を取得の担当と決める。取った版は、次の日次の送りと取り込みで公開される。
5. それ以外は件数を利用者に報告する。本体を消す処理は動かさない。

`failed` が 1 以上で取り込みが不合格のときは、受け取り場所が残り、`sent.list` は更新されない。07PC の `verify` で保存先を確かめる。`missing` か `mismatch` があれば §9。

## 9. 写しと保存先の修復、一時ファイル

NixOS の手順は、先に `set -a; . ~/.config/slacklogger-attachments.env; set +a` を実行し、`R` と `PATH` を d のとおりに指定する。

写しの置き場の暗号文が欠けるか壊れると、日次の暗号化は `ciphertext_damaged` で止まり、新しい分も送らない。下の手順で直す。

### 写しが台帳と合わない

照合の `ciphertext_mismatch` が 1 以上のとき。写しは `--ignore-existing` なので、壊れた写しは写し直しても置き換わらない。

1. 07PC の `verify` が `result=pass` であることを確かめる。07PC 側も合わない場合は、写しに触らず利用者に報告する。良い版が写しだけに残っている可能性がある。
2. 台帳と合わない写しを別の名前にする。消さない。この実行は不合格で終わり、`set_aside` に件数が出る。台帳と合う写しは名前を変えない。

   ```sh
   RECOVERY_IDENTITY=<復旧用の秘密鍵のパス> sh $R/verify_copy.sh --set-aside-damaged
   ```

3. `sh $R/pull_copy.sh` で写し直し、もう一度照合して `result=pass` を確かめる。`missing` も写し直しで戻る。
4. 件数を報告する。`.damaged-` の付いた写しは、原因を確かめて利用者が決めるまで残す。NAS の写しは、照合と退避だけ `SLACK_ATTACH_COPY=<NAS の置き場>` を付ける。写し直しは指定を付けずに `pull_copy.sh` を実行し、NixOS の写しから NAS へ写す。

`content_mismatch` は、暗号文は台帳と同じで、復号した中身が合わないという意味。写し直しでは直らないので、利用者に報告する。

### 移す処理が合わない

`move:` の行の `staged_mismatch` は、暗号化の出力が台帳と違うという意味。`copy_mismatch` は、写しの置き場の同じ名前のファイルが台帳と違うという意味。どちらも、両方のファイルをそのまま残す。

1. 07PC の `verify` が `result=pass` であることを確かめる。
2. `copy_mismatch` は、上の「写しが台帳と合わない」の 2 で写しを退避する。
3. `staged_mismatch` は、暗号化の出力を別の名前にする。消さない。この実行は不合格で終わり、`set_aside` に件数が出る。

   ```sh
   sh $R/move_staged.sh --set-aside-damaged
   ```

4. `sh $R/pull_copy.sh` を実行し、`verify_copy.sh` が `result=pass` であることを確かめて、件数を報告する。

### 07PC の保存先の本体が失われた

取り込みが `failed` になり、07PC の `verify` に `missing` が出る。台帳にある本体は、受け取り場所に送り直しても置き直されない。書き戻しは利用者の承認の後に行う。

1. `verify_copy.sh` で、NixOS の写しが `result=pass` であることを確かめる。
2. 置き場の権限を読み、指定を選ぶ。

   ```sh
   ssh slacklogger-wsl 'stat -c "%a %U %G" /srv/slacklogger/attachments'
   ```

   | 結果 | 配置 | `--chmod` の指定 |
   |---|---|---|
   | `700 slackdev` と任意の group | 利用者を分ける前 | `D700,F600` |
   | `2750 slackdev slacklogger_attach` | 利用者を分けた後 | `D2750,F640` |

   ほかの結果なら書き戻さず、利用者に報告する。
3. 足りないファイルだけを書き戻す。上書きと削除はしない。送るのはディレクトリと `*.age` だけ。

   ```sh
   rsync -rt --ignore-existing --rsync-path='umask 027 && rsync' --chmod=<2 の指定> \
       --exclude='.*' --include='*/' --include='*.age' --exclude='*' \
       ~/slack-attachments-copy/ slacklogger-wsl:/srv/slacklogger/attachments/
   ```

   - `--rsync-path` を外さない。外すと、できる権限が 07PC の umask で変わる。umask が 077 だと、2750 の置き場に Web が読めない本体ができる。
   - `-p` と `-g` は付けない。`-p` を付けて指定を間違えると、今あるディレクトリの権限も書き換わる。group は親の setgid で付く。
4. 置き場の中の、形が違うものを数える。出力は件数だけで、`0` が合格。置き場に置けるのは、ディレクトリ、本体 `*.age`、書き込み中の一時ファイルだけ。

   ```sh
   ssh slacklogger-wsl 'sh -s' <<'EOF'
   R=/srv/slacklogger/attachments
   case $(stat -c %a "$R") in
       700) D=700 F=600 ;;
       2750) D=2750 F=640 ;;
       *) echo unexpected_root; exit 1 ;;
   esac
   U=$(stat -c %U "$R") G=$(stat -c %G "$R")
   find "$R" -mindepth 1 ! \( -user "$U" \( \
       -type d -group "$G" -perm "$D" \
       -o -type f -name '*.age' ! -name '.*' -group "$G" -perm "$F" \
       -o -type f -name '.*.tmp-*' \( -perm 600 -o -group "$G" -perm "$F" \) \
   \) \) -printf x | wc -c
   EOF
   ```

   `0` でなければ、何も消さずに利用者に報告する。
5. 07PC の `verify` が `result=pass` で、次の日次の送りが成功することを確かめる。`verify` は権限を調べない。

`mismatch` は、壊れたファイルが残っているので、この手順では置き換わらない。何も変えずに利用者に報告して、扱いを決める。

### 保存先の一時ファイル

取り込みが途中で落ちると、07PC の保存先に `.<object_ref>.tmp-<UUID>` が残ることがある。台帳は参照しないので読まれない。`verify` は `other_entries` に数える。

1. 取り込みと照合が動いていないことを確かめ、1 日より古いものを数える。パスは出さない。

   ```sh
   find /srv/slacklogger/attachments -type f -name '.*.tmp-*' -mtime +0 | wc -l
   ```

2. 消すのは利用者の承認の後。この名前の形のファイルだけを消す。

   ```sh
   find /srv/slacklogger/attachments -type f -name '.*.tmp-*' -mtime +0 -delete
   ```

3. `verify` が `result=pass` で、`other_entries` が減ったことを確かめる。

## 10. 後で直すもの

利用者に添付を届けることを先にし、次は後で扱う。

| 項目 | 起きること | 扱い |
| --- | --- | --- |
| 大きさで見分けられない差し替え | [添付](../attachments.md) §6「守れないもの」の 2 つの場合は、前の本体が出て、新しい中身が保存されないことがある | 直すかは未定 |
| 大きいファイル | Cloudflare の経路で 32 MiB を超えるファイルを最後まで落とせるかは確かめていない | f2 と g の 3 |
| 公開の後の確認 | Worker の要求数とエラーを見ていない | g の 4 |
| 復旧の準備 | 復旧用の秘密鍵の写しの保管と、書き戻しの指定の確認が済んでいない。NixOS の平文は残る | i の前 |
| NixOS の平文 | 本体の平文が残る | i |
| そのほか | NAS への写し、取得の 07PC への移設、NixOS に残る平文の記録の扱い | [添付](../attachments.md) §8 と §7「未決」 |
| 編集された投稿の区分 | 区分を付けた投稿が編集されると `availability` が空に戻り、理由が `metadata_missing` なら「情報がないファイル」になる | 直すかは未定 |
| 後で増える区分 | §11 の後に取得で分かった非表示と隔離には、区分が付かない | 一覧を作り直して §11 をもう一度行う |
| ひも付ける投稿の無い本体 | 投稿が DB に無い本体は `held_no_file_row` のままで、Web に出ない | 投稿を取り込む手段ができたら §11 を行う |

## 11. 保存済みの未解決の添付を開けるようにする

本体を保存済みなのに DB に `files` の行が無い添付を Web で開けるようにし、本体が無い添付に理由を表示する。仕組みは [添付](../attachments.md) §1。g の後に行う。本番の DB を変えるので、利用者の承認が要る。

順番を崩さない。**古い Web のままひも付けると、同じ添付が「ファイル」と未解決の 2 つの枠で出る。**

1. DB の暗号化ダンプを取り、照合する。
2. c の「build とバンドル」で、`slacklogger-web` と `slacklogger-attachments` の新しいバンドルを置く。
3. migration 0025 を、c の 3 と同じ方法で当てる。列を 1 つ足すだけで、今の Web と収集は動き続ける。表の排他のロックは 5 秒で取れないと中止する。
4. Web を新しいバンドルに切り替える（§4 の 2〜6。権限の SQL は不要。設定は変えない）。新しい Web は 0025 が無いと投稿を返せないので、3 より先に切り替えない。
5. 一覧を作る（NixOS）。出力は名前と file ID を含む。0600 で新しく作り、使い終わったら両方の機械で消す。`import.jsonl` は直近の暗号化の出力。

   ```sh
   python3 -I -B scripts/attachments/encrypted/make_link_list.py \
       --import-list ~/slack-attachments-encrypted/import.jsonl \
       --source ~/slack-attachments --out <一覧>
   rsync -t --chmod=F600 <一覧> slacklogger-wsl:/srv/slacklogger/attachments-incoming/link.jsonl
   ```

6. `attachments_link_grants.sql` を確認、適用の順で実行する。
7. 試し実行。DB は変わらない。件数が事前の見積もりと合うことを確かめる。`result=pass` でなければ進まない。

   ```sh
   <添付の新しいバンドル>/bin/slacklogger-attachments --config <importer.json> \
       link-unresolved --list /srv/slacklogger/attachments-incoming/link.jsonl
   ```

8. `--apply` を付けて実行する。添付 1 件ごとに確定するので、止まった場合はもう一度実行する。
9. 結果にかかわらず `attachments_link_revoke.sql` を確認、適用の順で実行し、両方の機械の一覧を消す。
10. 取り込みを実行して公開する。全件の一覧で取り込むと、保留していた本体が公開される。`ready` がひも付けた分だけ増え、`held_unresolved` が減ることを確かめる。
    - h の後は、NixOS の `send_and_import.sh`（日次の `send`）がこれを行う。
    - 暗号化・写しの置き場への移動・配信の記録の整理をせずに公開する場合は、`import.jsonl` の暗号文がすべて `sent.list` にあることを確かめ、`import.jsonl` だけを受け取り場所へ 0600 で送り、`import --source <受け取り場所>` を実行する。合格したら送った `import.jsonl` を消す。
11. 診断と、利用者の画面で確かめる。理由の表示は、g と同じ方法で Worker を反映すると出る。保存済みの添付は、Worker の反映の前から開ける。

戻し：

- ひも付けと区分：`attachments_link_revert.sql` を確認、適用の順で実行する。未解決の枠の表示に戻る。`files` の行、台帳、本体は残り、画面には出ない。適用の後に編集された投稿は、ひも付けが残る。
- Web：**先に**上の SQL でひも付けを外してから、前のバンドルに戻す。配信の記録の権限は変えない。
- 列 `availability` は残す。前の Web と収集は読まない。
