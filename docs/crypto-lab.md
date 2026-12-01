# ローカル暗号化検証（合成データ）

> **状態（2026-11-08）**：2026-09 の合成データでの試験の記録。本番の DB も PostgreSQL 17＋pg_tde＋OpenBao で、ここで見つけた制約（`pg_statistic`・一時 spill・論理 dump に平文が残る、G05 不合格）は本番にも当てはまる。現在のゲートの状態は [実装状況](status.md)。

2026-09-21、WSL内の `/srv/slacklogger/lab/` に、通常の開発DBとは独立した検証環境を作りました。実Slack、AWS、TPM、本番鍵は使用していません。

## 固定した版と配置

| 構成要素 | 版・識別子 | 配置 |
|---|---|---|
| Percona Server for PostgreSQL | 17.10.2、commit `115dfd21e5b58a60a69a819332b1dea6a3eff1f3` | `lab/postgres17`、port 55433 |
| pg_tde | ソース2.2.2、commit `60153fc9a76f28abead701469628be4fc2053f92` | 上記専用prefix。SQL extension版の表示は2.2 |
| pgvector | 0.8.6、commit `8ee86c96f0fd72390f890aa8a336fda6d3ab4c6c` | 上記専用prefix |
| OpenBao | 2.6.2、commit `dd9c19c37a878cf4a81b18efb8d6f0599c7da923` | `lab/bin/bao`、loopback 18200/18201 |

OpenBaoの公式checksum署名を検証し、公開鍵fingerprint `66D15FDD87287219C8E15478D200CD702853E6D0` と一致しました。配布物のSHA-256は `8dc11cc5fca0b539a9e352727dacb4e2d304daffcf9a66e0718ac325a20d05aa` です。手順の根拠は[公式インストール文書](https://openbao.org/docs/install/)です。

PG16の開発cluster（55432）を置き換えていません。共有PC・WSL全体を再起動せず、新しく作った実験用PG17だけを停止・起動しました。

## 実行結果

1. loopback OpenBaoのKV v2とpg_tdeの鍵providerを接続。
2. `default_table_access_method=tde_heap`、`pg_tde.enforce_encryption=on`、`pg_tde.wal_encrypt=on` を確認。
3. 合成100行を保存し、`pg_tde_is_encrypted` がtrue、pgvectorのcosine distance計算が正常。
4. 実験DBの正常停止中に整合したcold copyを作成。
5. コピーを別port 55434で起動し、正しい試験鍵で100行とvectorを読み出した後、コピー側を停止。
6. 同じsnapshotから作った別コピーを、鍵ファイルを不可視にしネットワークも隔離したプロセスで起動。tokenファイルへアクセスできず、終了コード1で起動を拒否した。別コピーの設定不良による失敗だけで暗号化を主張せず、先に鍵ありの対照を確認した。

この検証はcold copyの対照試験です。WALの継続archive/PITR、OpenBaoの災害復旧、KMS/TPMの認証、鍵の自動更新、本番の独立復旧を合格扱いにはしません。

追加のtoken試験では、同じ限定policyの試験tokenを作成してファイルをatomic置換し、旧tokenを失効させました。旧tokenのreadは403となり、PostgreSQLを再起動せずに新しい鍵の作成と既存表の読み取りが成功しました。これはローカルtokenファイルの再読み込みを確認した結果であり、TPM認証や自動更新の試験ではありません。

アプリのmigrationと実DBテストもこの環境で実行しました。さらに、合成20文を実ONNXモデルで埋め込み、別port 8081の認可APIから10検索を実行し、10件すべてで期待文が1位になりました。別workspaceの利用者からの検索は404でした。測定時の各検索は約80〜126msで、この小規模結果を実ログの精度や多数同時利用の保証とは扱いません。

## 実測した暗号化対象外

合成の識別文字列は暗号化した表ファイルとWALには見つかりませんでした。一方、値に偏りのある100行を`ANALYZE`した後、**`pg_statistic`のファイルに同じ識別文字列が平文で残りました**。

これは[pg_tdeの制限](https://docs.percona.com/pg-tde/index/tde-limitations.html)に沿った結果です。文字列が見つからなかったこと自体は暗号の安全性の証明ではなく、見つかった箇所は明確な保存範囲の漏れです。統計・カタログ・temp・swap・DB外ファイルを含むG05は未合格のままです。実データの投入にはこの範囲の保存保護が必要です。

## 固定版で判明した設定差

[OpenBao providerの文書](https://docs.percona.com/pg-tde/global-key-provider-configuration/openbao.html)の例と、取得したpg_tde 2.2.2ソースの挙動に差がありました。

- 関数にはCA引数を含む5引数が必要。ローカルHTTPの試験ではCAに`NULL`を渡した。
- この版のmount引数は`slacklogger`。内部で`/data/`を追加するため、`slacklogger/data`では失敗する。
- providerの登録時に`sys/mounts/slacklogger`のreadと、専用KVのmetadata listが必要。

実験用policyは専用mountのread/create/update/listに限定し、他mountや管理操作へ権限を広げませんでした。

## 試験秘密と運用の限界

試験秘密はrepo外の `lab/private/`（0700、各ファイル0600）にあります。値はログやこの文書へ出していません。OpenBaoはShamir 1-of-1のローカル試験設定で、pg_tde用tokenは12時間の試験tokenです。これはTPMの非exportable鍵や無人更新の代わりではありません。

同じ共有管理者が元ホストを操作できる脅威から守る構成ではありません。鍵を除いたコピーの対照試験と、元ホスト管理者に対する保護は別です。サービスはこの開発セッション用であり、Windows起動後の自動復旧はまだ検証していません。

## 2026-09-23：統計target 0の隔離合成実験（G05は未合格）

F1の「通常永続データ＋公開設定のコピー」という境界は変更しない。既存PG17/pg_tdeのバイナリのみ読み取り専用で利用し、新規PGDATA・試験用鍵・private socket・loopback port 54361の使い捨てクラスタで、合成100行／3種類の異なる識別文字列を試した。実測サーバーはPercona PostgreSQL 17.10.2、インストール済みpg_tdeのSQL/control版は2.2（ローカル構築記録はソース2.2.2）。投入前に暗号化表と`pg_tde.wal_encrypt=on`を確認した。この結果をPG16の既存開発DBに外挿しない。

| 文字列を含む列 | 初回ANALYZE後：SQL統計／`pg_statistic`生ファイル | 再ANALYZE後：SQL統計／生ファイル |
|---|---|---|
| 既定targetの列 | 1行／検出 | 1行／検出 |
| 最初から`STATISTICS 0`の列 | 0行／未検出 | 0行／未検出 |
| いったん通常ANALYZEした後に`STATISTICS 0`に変更した列 | 1行／検出 | **1行／検出** |

raw-byte scanは各段階でcheckpoint後に専用scratchだけを走査。最後の段階では暗号化表・WAL・他PGDATA・専用scratch内のPGDATA以外の試験用ファイルには3種類の文字列の一致がなく、`pg_statistic`には既定列で2回、既存統計を持つ列で1回の一致があった。「未検出」は暗号学的な安全性の証明ではなく、**`STATISTICS 0`は既存統計やその古いページを消す手順でもない**。PostgreSQL公式の[ANALYZE](https://www.postgresql.org/docs/17/sql-analyze.html)はtarget 0を「その列の統計収集を無効化する」と説明し、[pg_tdeの制限](https://docs.percona.com/pg-tde/index/tde-limitations.html)は統計を含むsystem tableとwork_mem超過のspill fileを暗号化対象外としている。今回の少量試験ではspill、swap、backup、ログ、索引、F1コピー自体を測っていない。

**保存経路の静的棚卸し（今回の実測とは別）：** 本文は`messages`と`message_revisions`だけでなく、受信イベントの`event_inbox.payload`にもJSONとして保存される（`migrations/0001_archive.sql`、`crates/archive-adapters/src/store.rs`）。添付のメタデータ、本文由来のhash・vector・索引も保存物に含めて考える。現行Slack sourceは添付の実バイト取得を実装していないため、実添付の保存保護を済みとは扱わない。現行literal検索は`body_text ILIKE`、semantic検索はvectorのcosine演算を使う。対象列を一律target 0にするとplan選択の精度・遅延への影響があり得るが、今回性能計測はしていない。製品ソースの変更やmigration適用は行っていない。

**判定と次工程：G05不合格、R0 NO-GOのまま。** pg_tde＋`STATISTICS 0`は新規統計漏えいを一部縮め得るが、既存統計、system catalog、spill、swap/pagefile、ログ、backup、DB外添付を保護する構成ではない。ホスト全体の暗号化だけでも解除済みホストからのfile-levelコピーというF1条件を満たせない。F1を維持する候補は、機密本文・受信payload・機密派生物を**平文としてDBへ書く前にアプリ側で暗号化し、通常鍵・復旧鍵・それらの解除秘密を含む復号能力をF1コピーから分離したうえで検索を再設計する方向**だが、これは構想であり未実装・未検証。DB内で復号して現行の`ILIKE`／vector演算を流用するだけでは、新しい統計・temp・索引等に再び平文が残る可能性がある。既存統計の論理削除と旧ページ・旧backupの物理的残存は別問題であり、再ANALYZEや単純な削除を消去手順とみなさない。既存統計・旧コピーの扱い、spillと索引の実測、鍵あり復元／鍵なし隔離コピー、検索性能と漏えい面の受入を次の合成試験・設計判断として切り分ける。実ログは投入しない。

証跡（repo外・合成文字列のみ）：`/Users/ryota/.hermes/cache/scratch/slacklogger-g05-c3f850aecd64/result.json`、`commands.jsonl`、段階別SQLとscanner。前者は集約結果、後者はコマンド別exit codeと元出力を保存。初期の設定誤りによる起動失敗2回とwrapper timeout 1回は記録し、修正・稼働確認後の成功のみを測定に用いた。専用クラスタと試験秘密は削除、試験portの閉鎖と既存port 55432/55433の維持を担当者が確認した。

## 2026-09-28：拡張F1コピー対照（G05/G11は不合格のまま）

### コピー境界と鍵の分類

主設計21.1のF1（通常永続データ＋公開設定）に従い、合成コピーへ含めたのは、新規PG17のPGDATA/WAL/カタログ、OpenBao file storage、固定合成アプリソースsnapshot `5deb0c`、公開設定、合成公開証明書、age公開recipient、age暗号文の添付と論理backupである。PGDATA、Bao store、objects、backup、appの二つのcold copyは、copy-localなBao storage path以外の永続データtree digestが一致した。コピー内に試験秘密directoryやtoken fileは含めていない。

設計K01〜K15との区別は次のとおり。K01/K02のTPM秘密鍵、K03のCA秘密鍵、K04のAWS KMS権限・鍵、K05のAWS一時資格情報、K10のSlack資格情報、K13の人間用管理資格情報、K14のRecovery shares、K15の独立復旧秘密鍵は作成・使用していない。コピーにはPGDATA側のK08相当の暗号化metadataと、Bao内のK06/K07相当の暗号化保存物を含めた。K09相当の限定試験token、ローカルShamir 1-of-1の合成unseal share、合成Bao root/test token、age添付用・backup用の秘密identity、合成TLS秘密鍵は、別の0700 `newtestkeys/` に置いてF1コピーから除外した。公開証明書・age recipientだけをコピーした。合成証明書は公開certificateのcopy対象を表すだけで、TLS接続には使用していない。ageによる添付／backup対照はK12/K15の実装統合を意味せず、TPM/KMS/本番鍵を模擬した合格とも扱わない。

「公開設定」の明確な定義には未決範囲がある。本試験では公開証明書と秘密値を含まない試験設定だけをコピーし、DB role credential、TLS秘密鍵、Bao token等の値はコピー対象外とした。実構成でのK11等の配布形態をこの試験だけで確定しない。既存設計のF1境界は変更していない。

### 実測した対照

- 既存PG17/pg_tde/OpenBao binaryは読み取り・実行だけとし、新しいPGDATA、Bao store、試験鍵、private socket、`PrivateNetwork=yes`・`PrivateTmp=yes` のtransient serviceを使った。実行前にuid/owner・mode、mount namespace inode、network namespace inode、filesystemを確認し、試験側namespaceが既存WSL namespaceと異なること、non-loopback routeが0であることを確認してから、そのnamespace内のloopbackだけを使用した。cgroup上限はmemory 2GiB、swap 0、CPU 100%、tasks 128、1GiB/file、PostgreSQL temp 64MiB。
- 合成100行で暗号化設定を確認し、table/index/TOASTの`pg_tde_is_encrypted`はtrue。checkpoint後の対象heap/index/TOAST relation filesとWALのmarker hitは0だった。これは当該fixtureとraw scanの限定結果であり暗号学的保証ではない。
- 統計対照：通常targetのmarkerはSQL統計1件・`pg_statistic` raw fileで検出。初回ANALYZE前からtarget 0にした列はSQL/rawとも0。通常統計を作成後にtarget 0へ変更して再ANALYZEした列は、SQL統計1件とraw file hitが残った。
- `work_mem=64kB`、`temp_file_limit=64MiB`のsort cursorで実spill fileを1件観測し、file scanで合成markerを検出した。plain `pg_dump` streamにも異なる合成marker値9種類を検出したが、平文dump fileは作成・保存していない。
- age暗号化添付と論理backupのciphertext copyではmarker hit 0。鍵ありの別cold copyではBao unseal後、messages/revisions/event_inbox/file metadata/vectorの期待件数（100/100/100/1/100）を読め、暗号化table判定true。添付・論理backup ciphertextの試験identityによる復号もexit 0で、復号bytesは保存していない。
- 鍵なしcopyでは`newtestkeys/`をtransient serviceの`InaccessiblePaths`で隠し、credentialを環境変数へ渡さなかった。Baoはinitialized/sealedのまま、添付／backupのage復号は各exit 1、PostgreSQL起動はexit 1だった（DB readは実施できず）。正対照と同じ永続copy内容で鍵利用可否だけを変えた試験である。PostgreSQL生エラーは保存・出力していないため、エラー文言そのものの照合は未実施。
- **F1全体の判定はFAIL。** 鍵なしcopyのraw scanでもPGDATAの1 fileから合成markerを3回検出した。正対照で該当する統計値を照合した結果、`pg_statistic`漏えいが残る。鍵なしで暗号化されたtableを開けないことだけでは、同じcopy内の平文漏えいを相殺しない。G05不合格、G11全体未合格、R0 NO-GOを維持する。

### 未実施と実装境界

このrunは合成fixtureだけのcold copyであり、実アプリprocess/log、全種類のPostgreSQL/OS log、swap/pagefile、crash dump、継続WAL archive/PITR、長期backup世代、実添付原本、TPM/KMS/Bao DR、暗号化backupからのPG17 restore、全保存物の網羅scanは未実施である。cgroupのswap上限0はWSL/Windows全体のswap/pagefile設定確認ではない。製品コード・migration・DB schema変更、本文hash保存変更、既存runtime/host DB操作、AWS/Slack接続は行っていない。

証跡はrepo外の `/home/slackdev/slacklogger-runtime-f1-20260928-02/evidence/` にある `f1-result.json`、`f1-positive-result.json`、`f1-negative-result.json`。中間helper失敗laneはresetせず別pathに保持した。既存crypto-lab本文にある5引数のOpenBao provider記述と、実験prefix内pg_tde 2.2 SQL定義の6引数（6番目のnamespaceはNULL）には版差があるように見えるため、履歴記述は書き換えず、本runは実機SQL定義に合わせた。版横断の正規手順は未決として残す。
