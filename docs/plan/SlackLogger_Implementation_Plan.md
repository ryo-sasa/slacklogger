---
title: SlackLogger 先行実装計画
version: 1.1
as_of: 2026-09-20
status: 実装開始用の設計提案・未実装
primary_design: SlackLogger_Detailed_Design.md
---

# SlackLogger 先行実装計画 v1.1

> **状態（2026-11-08 追記）**：本書は 2026-09-20 の設計 v1.1 で、当時の計画として残す。その後、合成データの開発（D0）を経て、実 Slack からの収集と Slack ログインによる公開を本番で運用している。保存保護（G05・F1）、AWS KMS・TPM による自動 unseal、独立 DR は未達・未導入のまま。現行の構成は [構成と現行仕様](../architecture.md)、実装の状況は [実装状況](../status.md) を参照する。「次のチャット」「P0」などは当時の表現。


本書は[主設計](SlackLogger_Detailed_Design.md)第22章を実装タスクへ展開する。**UI／チャット基盤の選定は保留し、WSL2＋Rust＋PostgreSQL＋初期pgvectorの独立アーカイブ基盤を作る。** これはソフトウェアの実装済み一覧ではない。

## 1. 最初の到達点

最初のチャットで、P0の既存状態確認と、P1の小さな縦断sliceへ着手する。合成Slack fixtureを読み込み、重複なく保存し、親が後から来るスレッドを扱い、許可されたテスト利用者だけがAPIから取得できることを自動テストする。

本番環境・Slack token・AWS権限がなくても、domain、モック、契約、fixture、スキーマ案、CLIとテストは作れる。DB統合テストが実行できない場合は明確に未実行と記録し、in-memoryテストの合格で代用したと称さない。

**最初からしないこと**：Zulip/Mattermost/Matrix等のインストール・fork、完成UI、独立チャット投稿、全社ログ投入、AWS資源の無承認作成、本番DBの作り直し、実データの平文保存。

## 2. フェーズの依存関係

```text
P0: 既存repoと環境の確認
  └─ P1: 合成fixture → Store → 認可API／jobs（最小slice）
         ├─ P2A: 合成テスト用Slackで実取得能力の確認
         ├─ P2B: 固定版／pg_tde／OpenBao／TPM／復元検証
         └─ P2C: 通常検索＋Embedding Providerの実装・モデル評価
                    │
              実データ投入ゲートR0
                    ▼
P3: 少数の許可済みchannelで履歴＋新着＋添付＋通常／意味検索
                    │
P4: 無人再起動・失効・復元・更新・負荷／公開ゲートR1
                    │
P5: 必要が生じた時点でUI／チャット基盤を選定
```

P2AとP2Bは論理上並行できる。P2Aに会社の実データを使う場合は、R0を通るまで永続保存しない。通常は合成内容だけのテスト用workspace/channelを使う。P2Bの外部権限が未取得でもP1/P2Cを止めない。

「pgvector初期導入」と「初日の全テストで実モデルが必要」は同じではない。P1でテーブル・Provider・更新整合性を作り、P3完了と初期公開には実モデルでG15合格を要求する。

## 3. P0：現状確認と安全な作業場所

### 3.1 確認対象

| 対象 | 読み取るもの | 注意 |
|---|---|---|
| リポジトリ | 現在dir、Git root、branch、未commit変更、README、既存言語とtests | 既存変更をreset／上書きしない |
| Windows | ホスト、WSL版・distro、起動方法、TPM補助の有無 | 探索的に証明書や鍵を消さない |
| Linux | OS、ユーザー、CPU/RAM、空き容量、Rust／PG／サービス | 旧計画の空き容量を現在値と扱わない |
| DB | 実在するか、テスト／本番の識別、拡張版、schema | 本文照会・dump・migrationの自動実行をしない |
| Slack | app所有者、scope、allowlist、旧ログの有無 | token値やブラウザcookieをチャットへ出さない |
| 鍵管理 | 既存OpenBao／AWS設定の存在、承認主体 | `.env`、資格情報JSON等をそのまま表示しない |

安全な確認コマンド例（**この改訂時には実行していない**）：

```powershell
# Windows側。接続が許可されている実機上でのみ実施。
wsl.exe --version
wsl.exe --list --verbose
```

```bash
# まず既存repoがあることを確認し、そのdir内で実施。
pwd
git status --short
git rev-parse --show-toplevel
rustc --version
cargo --version
uname -a
df -h /
free -h
```

コマンドが利用できなければ、未導入／未接続として記録する。接続経路がないのに実機調査済みと書かない。`env`全件表示、設定一式の無差別cat、認証headerのverbose出力は避ける。

### 3.2 P0の成果物

`docs/status.md`（旧 implementation_status.md）に、既存実装、保持すべき変更、接続できた環境、未接続先、確認日を記録する。`docs/decisions/`にはQ01/Q03/Q04/Q14の技術的解消事項を残す。本計画と矛盾しない最小差分を決め、次のコード作成へ進む。解消済みの合意をユーザーへ繰り返し質問しない。

## 4. リポジトリと技術候補

### 4.1 最小のCargo workspace案

```text
slacklogger/
├── Cargo.toml
├── Cargo.lock
├── rust-toolchain.toml
├── apps/
│   └── slacklogger/             CLI / api / worker / serveの入口
├── crates/
│   ├── archive-core/            domain、use case、交換境界、認可規則
│   └── archive-adapters/        PostgreSQL、Slack、HTTP、秘密・暗号化・推論実装
├── migrations/                 D0と本番相当の適用条件を明記
├── contracts/
│   └── openapi.yaml            実装するv1 API契約
├── tests/
│   ├── fixtures/slack/         合成データのみ。実token・実本文は禁止
│   ├── contract/
│   ├── integration/
│   └── security/
├── config/
│   └── example.toml            秘密値なし
├── deploy/
│   ├── linux/                  systemd等。方式確定後に具体化
│   └── windows/                起動監督／TPM補助。未実証を完成扱いしない
├── docs/
│   ├── plan/                   本パッケージのMarkdown
│   ├── decisions/
│   └── implementation_status.md
└── scripts/                    テスト・版情報・復元検証。破壊操作は明示
```

既存リポジトリがあるなら、この木へ無理に全面移動しない。必要な責務分離だけ差分で導入する。最初から十数個のcrateや分散serviceを作ることは目的ではない。

依存方向は`entrypoint → adapters / core`、`adapters → core`とし、coreはSlack SDK・SQLx・UI製品の内部型を知らない。DB transactionの中で完了すべき保存単位は、Storeの原子的な操作として定義する。

### 4.2 技術選定の強さ

| 要素 | 方針 | 強さ |
|---|---|---|
| Rust、WSL2、PostgreSQL、pgvector | 基本構成 | 合意 |
| Percona PG＋pg_tde／OpenBao／TPM＋Roles Anywhere＋AWS KMS | 保存保護と無人解除 | 採用方針。統合は未検証 |
| Tokio、axum、reqwest、SQLx、serde、tracing | Rustの非同期、HTTP、DB、型変換、秘密を除いた運用ログ | 実装候補。P0/P1で互換版を固定 |
| PostgreSQL jobs | 初期の永続background queue | 設計提案。追加Redis／Kafkaは不要 |
| Embedding Provider | modelとruntimeの交換境界 | 初期に実装。具体モデルはQ15 |
| Linux packages／containers | DB等の配置方法 | Q14。Docker Desktopを既定にしない |
| pg_bigm、FTSの辞書・分かち書き | 日本語通常検索の追加方式 | Q16。最初はliteral検索を基準に比較 |

バージョン番号を本書から想像して固定しない。最初の構築時に公式の対応組み合わせ、署名、checksumを確認し、toolchain／lockfile／manifestへ記録する。固定は更新停止ではなく、試験した組み合わせを再現するためである。

### 4.3 保存場所

コードはWSL側の`/home/<wsl-user>/projects/slacklogger/`を新規候補とする。PGDATA・添付・rawなどのruntimeデータは`/srv/slacklogger/`以下に置き、repoへ混ぜない。秘密の一時受け渡しは`/run/slacklogger-secrets/`候補だが、tmpfs/swap等の検証が必要である。Windows側は起動・TPM補助等の設定を`C:\ProgramData\SlackLogger\`へ分離する。

これらはパスの提案であり、存在や暗号化を確認した記録ではない。Linuxで頻繁に扱うデータをWindows mount上へ置くのは避ける。[S42]

## 5. P1：最小縦断sliceの作業一覧

| ID | 実装するもの | 最小完了条件 | 依存 |
|---|---|---|---|
| I01 | workspace、設定、型付きエラー、運用ログ | build/testが可能。秘密なし設定、request ID、本文・tokenをログしない | P0 |
| I02 | 外部ID／内部ID・timestamp・message/thread型 | `ts`原文を保持、floatなし、別channelへの親参照なし | I01 |
| I03 | 合成Slack入力とFakeSlackSource | 親後着、bot投稿、編集、削除、duplicate、file、異常入力を生成 | I02 |
| I04 | Store、schema、inbox、jobs、cursor | 取得ページのcommitとcheckpointを原子的に更新 | I02 |
| I05 | Normalize / apply change | 再処理で同じ状態。古い履歴が新編集・削除を戻さない | I03/I04 |
| I06 | AuthContext／Policyとin-process API | 許可利用者だけ取得、他workspaceや失効済みは拒否 | I04/I05 |
| I07 | literal検索・Embedding Provider境界 | escape・条件・認可、fake生成jobと版追跡 | I04/I06 |
| I08 | CLI／状態表示、API契約tests | fixture投入・status・メッセージ照会の検証経路 | I05/I06 |

最初のチャットで全I01〜I08を完了する必要はない。まずI01〜I06の最小経路を作り、実行したテストと残作業を記録する。**計画だけ作って終了せず、外部許可不要のコード／fixture／テストへ着手する。**

### 5.1 自動テストの核

| ケース | 期待する状態 |
|---|---|
| 同じmessage/event/pageを再投入 | messageもjobも不必要に増えない |
| 親より先に返信を受信 | 返信を失わず、親到着後にthreadとして取得可能 |
| 新しいeditの後に古いhistoryが到着 | 現在本文が元に戻らない |
| deleteの後に旧importが到着 | 通常閲覧と検索で復活しない |
| DB commit失敗 | cursorと処理済みフラグだけ先へ進まない |
| lease中にworker停止 | lease期限後に回収でき、二重結果なし |
| A利用者がBのchannel/file/searchを指定 | どの入口でも未認可データを返さない |
| workspace IDの取り違え | 同じSlack user/channel IDでも混ざらない |
| 埋め込み計算中に本文編集／削除 | 旧vectorをreadyにしない |
| tokenや本文を含む外部エラー | 通常ログ・APIエラーに生値を出さない |

## 6. P2：外部接続と暗号化を合成データで試験

### 6.1 P2A：Slack接続能力

最小allowlistと必要scopeから始める。アプリ導入・対象channelへの参加は組織の承認が必要である。tokenはプロジェクトやチャットに貼らず、承認したsecret供給経路で注入する。

`history`、`replies`、メンバー情報、添付、新着イベントを別々に試験する。Socket Modeのapp-level tokenはWeb APIの読取tokenとは別である。現行の公式method仕様と実tokenを照合し、ブラウザcookie抽出や個人の強権限tokenを標準bootstrapにしない。[S31] [S34] [S35] [S40]

historyの走査窓とイベント受信開始の境界を記録し、重複と競合を再現する。API cursorの期限切れを時間窓から回復する。[S45]

### 6.2 P2B：保護・鍵管理・復旧

2026-09-30の利用者決定によりOpenBaoはWindows配置P1で進める。G02/G03/G04/G07でTPM認証・KMS自動解除・経路B・無人起動を実証する。配置決定は導入・検証済みを意味しない。AWS資源作成には課金・権限の承認が必要である。主設計の経路Aと経路Bを別々に試し、read/write権限やtoken再読込を実証する。定期Collectorの合成プロトタイプを先行し、WSL合成labの既存サービスはこの決定だけで変更しない。

G05/G11で、TDEテーブル・TOAST・WAL・索引だけでなく、統計・temp・ログ・添付・raw・swap等のコピー範囲を確認する。G08/G09で通常復旧とKMS独立復旧を通す。APIがない段階でも合成データで実施できる。

`pg_tde`のsystem tablesやquery tempの制限、およびOpenBao tokenファイルの要件を無視して「コンテナが起動したから完了」としない。[S06] [S08]

### 6.3 P2C：通常検索と実モデル評価

日本語の短語、記号、英数字、名前、期間、言い換えを含む合成datasetで評価する。実モデルのlicense、revision、次元、tokenizer、推論CPU/RAM、cache先を記録する。PG内のvectorテーブルと認可・更新jobをつなぐ。

小規模はexact searchでよい。HNSWなどのANNは権限filter下の候補数・recall・p95を測って採用する。モデルが未準備なら意味検索は明示的な未準備状態とし、keyword検索を返して成功に見せない。[S44]

## 7. P3：実データの限定運用

R0の投入条件を満たした後、許可された少数channelから始める。初回履歴・新着・編集／削除・membership・添付を扱い、backfillとイベントの重なりを確認する。

raw保持は承認した期間内、削除は本文／raw／vector／添付参照／backup復元まで整合させる。旧ログ形式が未確定でも新着取得を止めない。旧importは別jobとし、元hash、parser版、件数、失敗、coverageを持つ。

初期基盤の完了には、literalと実モデルsemanticの両方、データ版追跡、暗号化と通常／独立復旧が必要である。ハイブリッド検索の公開範囲はQ21で明示する。

## 8. P4：無人起動・利用者公開・運用受入

Windowsログイン画面のままで、distro起動、TPM認証、OpenBao、DB、worker、認可APIまで自動で戻るか試験する。WSLのsystemd有効化だけを無人復旧の証明にしない。[S43]

起動時ネット断、途中切断、certificate/token更新、ディスク残量低下、embedding高負荷、バックアップ復元、更新rollbackを試す。公開前にIdPとSlackの対応、権限失効伝播、キャッシュ、直リンク添付を確認する。

一般ユーザーの到達経路はQ18で選ぶ。Tailscaleは現在の管理接続に使える候補であり、約200人に新規アカウント導入が必須と決めたわけではない。DBやOpenBaoを一般向けポートへ公開しない。

## 9. P5：後でUI／チャットを選ぶときの境界

今のAPIを使う閲覧UIを作るか、既存製品と連携するかは後で比較する。チャットの保存・配送・未読などを既存基盤へ任せる場合、そのサーバーの正本DBは別に持てる。Slack Archive DBへ製品内部テーブルを混ぜない。

「統一UI」「共通SSO」は将来の作業であり、現在のアーカイブ完成条件へ追加しない。APIだけでは既存製品と無改造で接続できないこと、アカウント・権限mapping・必要なadapterの作業が残ることは明記する。

## 10. 各チャット終了時の報告

```text
今回の対象フェーズ／タスク:
変更ファイル:
実行したコマンドと結果:
実行できなかった試験と理由:
データ区分: D0 / D1 / R0 / R1
更新したQ/G/ADR:
確認した版・環境:
未検証の統合:
次に着手する具体的タスク:
```

実行結果を作り上げない。未接続のWindows／Slack／AWSに関する試験を合格にしない。単体テスト成功と200人への公開可否を混同しない。

## 11. 参照

要件は主設計第0〜7章、保護は第8〜11章、取得・検索は第12〜16章、復旧・ゲートは第19〜24章を参照。具体データ契約は[API分冊](SlackLogger_API_Data_Model.md)、保留と安全ゲートは[台帳](SlackLogger_Decisions_and_Validation.md)。Web・Markdownのため固定ページ番号なし。


<!-- 公式資料のIDは主設計26章と共通。Web資料のため固定ページ番号なし。 -->

[S06]: https://docs.percona.com/pg-tde/global-key-provider-configuration/openbao.html "Percona — Using OpenBao as a key provider"
[S08]: https://docs.percona.com/pg-tde/index/tde-limitations.html "Percona — Limitations of pg_tde"
[S31]: https://docs.slack.dev/apis/events-api/using-socket-mode/ "Slack — Using Socket Mode"
[S34]: https://docs.slack.dev/reference/methods/conversations.history/ "Slack — conversations.history"
[S35]: https://docs.slack.dev/reference/methods/conversations.replies/ "Slack — conversations.replies"
[S40]: https://docs.slack.dev/authentication/tokens "Slack — Tokens"
[S42]: https://learn.microsoft.com/en-us/windows/wsl/filesystems "Microsoft — Working across file systems"
[S43]: https://learn.microsoft.com/en-us/windows/wsl/systemd "Microsoft — Use systemd with WSL"
[S44]: https://github.com/pgvector/pgvector "pgvector — Official README"
[S45]: https://docs.slack.dev/apis/web-api/pagination/ "Slack — Pagination"

## 12. D0定期履歴Collector（合成データのみ）

### 12.1 状態と範囲

本節は定期履歴Collectorの実装作業を追加する（現行の仕様は[収集](../collector.md)）。**実装・受入は未完了（pending）**であり、collector code、CLI、API flags、DB schema/store APIの存在や検証成功を主張しない。A/B担当のsource／store契約と調整してから接続する。API／CLIの具体option名やSlack methodを未確定のまま固定しない。

通常実装はRustで行い、Python製collectorを前提にしない。CollectorはAPIとは独立したworker/process modeとし、合成source、clock、sleeper、Store境界を差し替えられる設計にする。汎用複数channel対応とし、初期受入には少なくとも2つの合成channelと2回以上のpoll cycleを使う。実Slackの対象、app/token、scope、API能力・境界条件は後の契約確認に留める。添付はmetadata onlyとし、byte列の取得は行わない。

初回bootstrapはUTCの暦上1か月前（30日固定とは別）から始め、継続取得はwatermarkに10分の重なりを持たせる。default poll intervalは5分、設定で1時間にできる。固定したbounded windowをページ単位に永続化し、retry/restartは同じwindowから冪等に再開する。**完全なpagination終端と全ページcommitが確認されたwindowでのみ、coverageとwatermarkをDBへ確定する。** partial／held／uncertain／失敗／disabledの状態を成功扱いしない。

AWS DR/F1検証はこの合成D0 Collector作業の前提にしない。ただし既存の暗号化・保存保護・R0/R1ゲートを緩和せず、Collectorの受入でG05/F1/G11や実データ投入条件を代替しない。

### 12.2 着手順と受入

| 順 | 作業 | 受入・状態 |
|---|---|---|
| C-1 | 設定・明示mapping・UTC clock・初回暦月計算・window境界 | invalid config/mappingはsource/DBより前にfail closed。C02/C03を合成で検証。**pending** |
| C-2 | Rust source adapter＋bounded pagination＋page transaction | pageデータとcursor/checkpointを原子的に保存し、cursor失効時は同じ固定windowを再走査。短いpage・held入力・上限超過をcompleteと誤認しない。**pending** |
| C-3 | target単位のwatermark／coverage／retry状態 | completeな連続windowだけをwatermarkへ反映。ページcommit後のfailureと、全import後・final watermark前のrestartでwatermark不変・再実行冪等。**pending** |
| C-4 | 5分既定／1時間設定のscheduler・複数instance lock | DB共有lease/fencing等により同一target/windowの並行実行とstale commitを防ぐ。429 Retry-Afterをfake sleeperで検証。**pending** |
| C-5 | APIとの起動・secret・DB境界 | API不在でもsynthetic workerを実行でき、APIにSlack tokenを渡さない。target disabled、metadata-only attachment、通常guard維持を検証。**pending** |
| C-6 | 受入matrix | Collector C01–C14（旧 `docs/collector.md` の合成受入マトリクス。git の履歴を参照）のうち関係する全項目を新規isolated環境で実行し、pass/fail/not runとsnapshot識別子を記録。実Slack／実DBの既存環境には接続しない。**pending** |

C01–C14の定義はcollector契約を正とする。最低限、clock pause、invalid config、channel-state isolation、two instances/session lock、failure after page commit、import success後かつwatermark前のrestart、coverage partial/no advancementを含む。テスト範囲を通常のAPI認証・loopback・D0 database restrictions・secret-safe logging等のguardを外して拡大しない。

### 12.3 WSL正式検証の実行条件

WSL正式検証は新しいfixed source snapshotを識別し、freshなisolated laneを用意してから別工程で行う。commit IDに加えて検証に含めるtracked差分・必要なuntracked fileを含めてsnapshotを固定し、検証途中に差し替えない。専用test DB／PGDATA／service／port／pathだけを対象にし、既存DB/serviceへ接続・migration・reset・start/stop/restartを行わない。隔離を確認できない場合は実行せずnot runと記録する。

本節の追加と文書差分確認は正式WSL検証、コード実行、Slack/API接続、DB試験の結果ではない。これらは実施後に対象snapshot・環境・コマンド・結果を別途記録する。実Slackの契約確認が済むまでcollectorはsynthetic-onlyであり、実接続を許可したりG13/G14を合格にしたりしない。

### 12.4 完全性の後続backlog

前方poll＋overlapだけでは、window外の古いmessageのedit/deleteおよび古いparentへの新replyを確実に捕捉できない。完全同期を称する前に、以下の項目を順序・制約付きで別タスクとして追跡する。

1. **P0 — Events API受信契約**：Socket Modeを含むtransportを後で選び、対象/app/token/scope/ACKを実環境で確認する。ACK前のdurable inbox、event/envelope重複、順序逆転、切断・再接続、gap coverageを試験する。history watermarkとは別checkpointにする。
2. **P0 — thread reconciliation**：既知の古いparentをboundedな頻度・rate budgetで再確認し、新reply・count mismatch・unavailableをcoverageへ残す。全threadの無制限な毎回scanはしない。
3. **P1 — 過去messageのedit/delete coverage**：APIが過去変更・削除を観測可能な範囲を確認する。イベントが届かず履歴APIにも削除が現れない場合、欠損を推測で埋めずuncertainとして残し、捕捉保証を主張しない。

いずれも今回の合成D0着手を止める前提ではないが、実データ運用・継続捕捉の完全性を主張する前に承認と検証が必要である。
