---
title: SlackLogger 詳細設計・技術選定・運用方針
version: 1.1
as_of: 2026-09-20
timezone: Asia/Tokyo
status: バックエンド先行実装基準版（実装開始用・本番未検証）
classification: 内部共有用／秘密値を含めない
primary_host: SEISAKUHP-06
companion: SlackLogger_Architecture.html
implementation_plan: SlackLogger_Implementation_Plan.md
handoff: SlackLogger_Next_Chat_Handoff.md
---

# SlackLogger 詳細設計・技術選定・運用方針 v1.1

> **状態（2026-11-08 追記）**：本書は 2026-09-20 の設計 v1.1 で、当時の計画として残す。その後、合成データの開発（D0）を経て、実 Slack からの収集と Slack ログインによる公開を本番で運用している。保存保護（G05・F1）、AWS KMS・TPM による自動 unseal、独立 DR は未達・未導入のまま。現行の構成は [構成と現行仕様](../architecture.md)、実装の状況は [実装状況](../status.md) を参照する。「次のチャット」「P0」などは当時の表現。


> **最初に読むこと**：本書は、この会話で合意した目的と選定方針を引き継ぐための設計書である。TPM鍵の生成・通常の秘密鍵エクスポート拒否は実機で確認済みだが、OpenBao・AWS・pg_tdeの統合動作は未確認である。「採用方針」と「実装済み」を混同しない。
>
> **最重要の要件**：共有Windows PCと既存管理者アカウントを維持し、新しい人間用Windowsログインユーザーを必須にしない。Slackログの検索を維持し、保存物を単純にコピーして別環境に持ち出しても復号材料がそろわない構成を作る。再起動後は人手でUnsealせず自動復旧する。


> **v1.1の決定**：UI・チャットOSSの選定を保留し、**WSL2＋Rust＋PostgreSQL＋初期導入pgvector**による独立したアーカイブAPI基盤を先行する。取得・保存・認可・通常検索／意味検索・バックグラウンド処理を、小さな縦断実装で作る。将来のチャット製品へDB構造や認証を固定しない。
>
> **今回の成果は設計書の改訂であり、ソフトウェア実装・サーバー操作・Slack/AWS接続試験ではない。** 既存コードの有無は次のチャットのP0で確認する。旧HTML・旧ZIP・旧会話中の案と食い違う場合は、後の利用者指示がない限りこのv1.1の決定を使用する。

## 0. 読み方・根拠・状態の区別

### 0.1 状態ラベル

| ラベル | 意味 |
|---|---|
| **合意** | この会話で利用者が選択・要求した方針。勝手に変更しない |
| **実機確認** | 利用者が貼ったコマンド出力から確認した事実。この文書の作成環境から実機を操作した結果ではない |
| **仕様確認** | 作成時に公式一次資料で確認した機能・制約 |
| **設計提案** | 合意内容を実装へ落とすため、本書で具体化した案。数値目標などを含む |
| **検証必須** | 実機試験・製品互換性・運用承認が必要で、成功を前提に本番化しない |
| **保留／不採用** | 現時点で必須にしない、または要件と合わない方式 |

### 0.2 根拠の優先順位

1. **U0：この会話の利用者の明示的な要件と実機出力**。後から明示された要件が以前の提案を上書きする。
2. **U1：添付「貼り付けたテキスト（1）.txt」**。共有PC・チャンネル別認可・Mattermost候補・旧ログ・運用上の懸念を示す。ただし、同ファイル内の「専用Windowsユーザー追加」の推奨は、その後の利用者の要件により必須案ではなくなった。
3. **S01〜S45：末尾の公式仕様資料**。旧版から継承した資料とv1.1で再確認した資料を区別する。旧会話の強すぎる説明を実装要件にしない。
4. 本書の具体案。既存実装の発見事実ではなく、未実装の推奨仕様として読む。

本改訂では旧計画ファイルを確認したが、既存リポジトリ・Slackアプリ設定・AWSアカウント・現在のDBスキーマは調査していない。コードやクラウド資源が既に存在すると推測しない。過去レポートの検索で確認できた収集・保存の方向性は補助的に参照したが、過去データを全量取得済みとは扱わない。

### 0.3 他のAIエージェントへの最短引き継ぎ

- 対象はバイト先のSlackアーカイブであり、個人MacのSQLite/Zvec知識管理アプリではない。
- 通常処理は**WSL2内のRust＋PostgreSQL＋pgvector**へ集約する。pgvectorを将来追加へ戻さない。
- UI・チャットOSSは保留。Zulip/Mattermost/Matrixの導入・fork・代替チャット実装は現在の作業範囲外。
- 鍵管理の論理構成は **PostgreSQL + pg_tde → OpenBao → AWS KMS**。AWS接続の初期認証には **Windows TPM鍵 + IAM Roles Anywhere** を使う方針である。
- **AWSによるOpenBaoの自動解除（経路A）**と、**pg_tdeがOpenBaoの鍵を取得する認証（経路B）**は別である。Bを省略しない。
- OpenBao Agentを使うこと自体は目的ではない。標準Agentのcert方式とWindows TPM鍵の接続は未確認であり、初期構成では必須にしない。
- 通常検索は維持する。本文全体のアプリ側暗号化＋Blind Indexへ勝手に切り替えない。
- 「管理者を全く信用しないシステム」「コピーした有効トークンでも絶対に使えないシステム」は、現在の達成済み事項ではない。
- `pg_tde`の統計・一時ファイル、Bearer Token、Windows/WSL境界、無人起動、KMS独立復旧を本番化ゲートとする。
- 不明なものは不明と記録し、ダミーデータで検証する。証明書の有効期限・鍵・バックアップを実際に確認してから展開する。

### 0.4 文書の役割と読む順序

| 文書 | 役割 | 状態 |
|---|---|---|
| [README.md](README.md) | パッケージの入口・旧版との関係 | 旧ZIPのREADMEを改訂 |
| 本書 | 目的、合意、脅威モデル、鍵管理、復旧の主設計 | 元の27章を維持して改訂 |
| [SlackLogger_Implementation_Plan.md](SlackLogger_Implementation_Plan.md) | 実装フェーズ、最初のタスク、リポジトリ配置、完了条件 | 新設 |
| [SlackLogger_API_Data_Model.md](SlackLogger_API_Data_Model.md) | データ不変条件・取得整合性・認可付きAPI契約 | 新設 |
| [SlackLogger_Decisions_and_Validation.md](SlackLogger_Decisions_and_Validation.md) | 合意／提案／未決、Q/G台帳、実データ・公開ゲート | 新設 |
| SlackLogger_Next_Chat_Handoff.md | 次の実装チャットへの貼り付け文と初回作業範囲 | 2026-11-08 に削除（git の履歴に残る） |
| CHANGELOG.md | 元ファイルの所在、変更理由、残した要件 | 2026-11-08 に削除（git の履歴に残る） |

本書を設計の正本とし、APIの具体仕様はAPI分冊、実装順は実装計画、未決・検証状態は台帳を参照する。分冊同士が矛盾したら勝手に解釈して進めず、設計変更として整合させる。ただし、外部権限が未決でも合成データによる実装・テストは進める。

## 1. 目的と利用イメージ

### 1.1 何を作るか

Slackの許可された会話・スレッド・添付を保存し、約200人の対象メンバーがWeb経由で参照できるアーカイブを構築する。最初は画面より、取得・保存・認可付きAPI・日本語の通常検索／意味検索を先行する。**pgvectorによる意味検索を初期構成に含め、文字列検索も維持する。** 完成版UIと将来の独立チャット基盤は後から選ぶ。

「約200人」は想定利用者数であり、同時接続数・チャンネル数・保存メッセージ数ではない。対象が1チャンネルか複数かは実channel IDのallowlistで確定する。ユーザーが所属する全チャンネル／全DMを自動収集する許可ではない。

想定する利用は「以前の作業手順」「あるチャンネルで議論した決定」「添付された資料」「ある語を含む過去メッセージ」を探すことである。検索結果からスレッド全体へ移動でき、元のSlack IDと取得元を追跡できるようにする。

### 1.2 なぜ通常の共有フォルダでは不十分か

画面だけをログインで保護しても、本文入りDB・JSON・添付を同じPCからコピーできれば迂回される。そこで、アプリの認証・認可に加え、永続データの暗号化と、復号に必要な認証情報の分離を設計する。ただし、共有PCの管理者が稼働中のDBやプログラムを操作する問題とは区別する。

### 1.3 収集の正当な範囲

Slackで認可されたAPI・公式エクスポート・組織が利用を認めた既存SlackLogger出力を使う。BotやAPIが取得できる範囲と、人間の閲覧許可は一致するとは限らない。DMは保存しない。非公開チャンネルはワークスペースの設定が有効なときだけ扱う。編集前の本文と削除されたメッセージは12.5の方針で残す。外部サービスへ本文を送る意味検索／生成AIは初期状態で無効とする。[S32] [S34] [S40]

### 1.4 今回の範囲と後からの接続

初期成果物は、独立したSlackアーカイブサービスである。将来のUIはそのAPIを使う。将来チャットサーバーを導入する場合も、チャット用の正本とSlackの記録を区別し、必要な接続アダプターを別途作る。既存チャット製品がこのDBをそのまま読めるとは保証しない。

現在はSlackへの投稿・編集・削除、ローカル投稿、既読・入力中・プッシュ通知・通話を実装しない。チャット用の`source=local`列を足すだけで本格チャットが完成する、という前提も置かない。出典IDと利用者IDの独立性を保ち、未確定の将来機能を今のスキーマへ過剰に作り込まない。

## 2. 要件と非目標

### 2.1 必須要件

| ID | 要件 | 状態／受入条件 |
|---|---|---|
| R01 | SEISAKUHP-06で運用する | 合意。いきなり全DBをクラウドへ移さない |
| R02 | 共有アカウントの管理者権限を維持する | 合意。権限削除を導入条件にしない |
| R03 | 新規の人間用Windowsログインユーザーを必須にしない | 合意。組み込みサービスIDの利用は別途具体化 |
| R04 | 保存物の単純な持ち出しに対する機密性 | 鍵なしの正常なコピーを別環境で復号できないことを試験 |
| R05 | 通常の全文・部分一致検索 | 日本語、短語、英数字、記号を含む検証データで確認 |
| R06 | 個人認証＋チャンネル別認可 | 本文・検索結果・件数・添付・スレッドへ同じ判定を適用 |
| R07 | 再起動後の無人復旧 | Windowsログイン画面のまま、ネット回復後に収集まで再開 |
| R08 | 復旧不能のリスクを事前に減らす | KMS/TPM/端末/担当者喪失別の復元手順と試験証跡 |
| R09 | 必要性に基づく部品選定 | AgentやVM等を「使えるから」で追加しない |
| R10 | 添付・旧JSON・索引も本文と同じ水準で保護 | 平文の別コピーを本番保管領域へ残さない |
| R11 | WSL2＋Rust中心の独立基盤 | 通常の取得・保存・検索・APIをLinux側へ集約 |
| R12 | pgvectorを初期構成へ含める | 実モデルの埋め込み・更新・認可付き意味検索まで初期受入で確認 |
| R13 | UI／チャット選定を先行実装の前提にしない | UIなしでCLI・API・自動試験による確認が可能 |
| R14 | 取得の冪等性・再開・欠損把握 | 再送、順序逆転、失効cursor、停止復帰を試験 |
| R15 | 保存・削除方針の一貫性 | raw、本文、添付、検索索引、埋め込み、backup／復元へ適用 |
| R16 | 外部接続がなくても着手可能 | 合成fixture・fake providerでP1を完了。実データ投入とは区別 |

### 2.2 非目標と保護の限界

**稼働PCを支配する管理者から、そこで自動復号する全データを完全に隠すことは保証対象外**とする。TPM鍵をエクスポートできないことと、同じPCでその鍵を使わせられないことは別である。OpenBaoの機能も侵害されたクライアント／ホストを全面的に保護するものではない。[S17] [S18]

単一PCであるため、停電・OS再起動中まで無停止になるわけではない。「無人運用」は停止からの自動再開を意味する。Slack側で既に取得不能になった記録や、停止中の編集・削除のすべてを再構成できるとは約束しない。

### 2.3 開発の前進と安全ゲート

**D0（合成データ開発）→D1（合成データで本番相当検証）→R0（承認済み実データの限定収集）→R1（利用者公開）**を区別する。D0はクラウド資源や本番tokenなしで開始できる。D0用の平文DB・固定テスト利用者・fake embeddingを本番へ昇格させない。必要なゲートは第21章と検証台帳に定義する。

## 3. 実機で確認した事実

基準日：2026年9月20日。以下は**v1.0に記録されたU0の利用者提示出力の継承**であり、本改訂では実機を再測定していない。空き容量・空きメモリ・サービス状態等は変動するためP0で再確認する。

| 項目 | 確認内容 |
|---|---|
| ホスト | `SEISAKUHP-06` |
| OS | Windows 11 Pro / 64 bit / `10.0.26200` |
| CPU | Intel Core i3-9100、4コア・4論理プロセッサ |
| メモリ | 約15.8 GiB、調査時の空き約7.6 GiB |
| ディスク | CT500BX500SSD1、SSD、C: NTFS、約464.6 GiB、空き約86.6 GiB |
| OSユーザー | `<共有の管理者アカウント>`、Administrators所属、WORKGROUP、ドメイン非参加 |
| 常駐サービス | Tailscale/sshd実行中・自動、Docker関連サービスは停止・手動 |
| 電源 | AC時の通常スリープ待機は0秒設定。停電後の自動電源投入は未確認 |
| TPM | TPM 2.0、Infineon、Present/Ready/Enabled/Activated = True |
| Secure Boot | True |
| VBS | Status = 2。個別SecurityServicesRunning = {0} |
| 仮想化 | HypervisorPresent=True、VirtualMachinePlatform/WSL=Enabled、boot hypervisor=Auto |
| Crypto Provider | Microsoft Platform Crypto Providerあり |
| 遠隔接続 | Tailscaleで疎通成功（アドレスは記載しない） |

`VirtualizationFirmwareEnabled=False`、SLAT=FalseというWMI値だけで「仮想化不可」と判定しない。ハイパーバイザー検出済みであり、実際のWSLディストリビューションの起動試験を別に行う。TPMメーカー・版番号の表示だけで脆弱性がないとは評価しない。

### 3.1 作成済みのテスト証明書

```text
Subject       : CN=SlackLogger-TPM-Test
Thumbprint    : 7BF21C6492FD1347F02AFAD5A610FEDD96824D45
Store         : Cert:\CurrentUser\My  （共有の管理者アカウントのユーザーストア）
Provider      : Microsoft Platform Crypto Provider
Algorithm     : RSA 2048
ExportPolicy  : None / NonExportable
HasPrivateKey : True
IsMachineKey  : False
NotAfter      : 2026-10-20 16:05:39 （提示されたローカル表示）
Public export : C:\Temp\SlackLoggerTPMTest\slacklogger-public.cer
```

通常のPFX秘密鍵エクスポートは「エクスポート不可の秘密キー」で拒否された。これは実機での**通常エクスポート防止の確認**であり、DB暗号化・OpenBao認証・AWS認証の統合試験ではない。PCPKEYパスにはTPMで保護された鍵関連データが存在し得るため、「秘密鍵に関するデータはディスク上に一切ない」とは書かない。[S18]

この証明書は自己署名・30日の試験用である。本番のAWS IAM Roles Anywhere用CA証明書の代わりに無検証で登録しない。有効期限前に本番証明書の発行・更新方式を決める。

### 3.2 未確認の実機項目

WSLバージョンと登録ディストリビューション、ログオン不要の起動、OpenBao/Perconaの導入状況、BitLocker実状態と回復キー退避、Windowsページファイル暗号化、WSL swap/VM保存状態、DB規模、添付規模、同時利用人数、現在のSlack app scopes、AWSアカウントと費用承認、既存コード／DB内容は未確認である。

### 3.3 v1.1改訂時に確認したファイル

元の`SlackLogger_Detailed_Design.md`と旧`SlackLogger_Design_Package.zip`内の同名ファイルはバイト一致した。ZIPには`README.md`とHTML、checksumも存在した。本改訂はこの主設計とREADMEを更新したものである。別の`AI_AGENT_HANDOFF.md`および`UI-design-notes.md`はKnowledge Dashboard向けであり、編集対象から除外した。Library全体の網羅性や未取得の他ファイルの不存在までは主張しない。出典ハッシュは`SOURCE_MANIFEST.json`に記録する。

## 4. 脅威モデル：何を防ぎ、何を別問題とするか

| ID | 相手が持つもの／できること | 狙う結果 |
|---|---|---|
| T01 | DB物理ファイルのコピーだけ | 対象本文・索引を復号できない |
| T02 | DB＋OpenBao保存領域＋設定・公開証明書のコピー | 元TPM鍵／KMS権限／別保管の復旧秘密がなければ復号できない |
| T03 | 添付・旧ログ・バックアップのコピー | 保護対象を暗号化済みにする。元データ平文が残っていれば不合格 |
| T04 | 有効なAWS一時資格情報またはOpenBao tokenを取得 | 期限内の再利用リスクが残る。短命化・最小権限・露出抑制・失効で軽減 |
| T05 | 同じ共有の管理者アカウントで任意プログラムを起動 | 試験用CurrentUser鍵を利用できる可能性。サービス境界の強化対象 |
| T06 | 意図的に管理者権限でサービス・コード・メモリを操作 | 完全防御は非目標。監査・最小権限は追加するが過信しない |
| T07 | SSD故障・TPM故障・KMS消失・アカウント喪失 | それぞれ対応する復旧経路を事前に試験する |

**TPMを導入しても、発行後のAWS資格情報やOpenBao tokenまでTPMに束縛されるわけではない。** 認証用秘密鍵の持ち出し防止と、短命Bearer資格情報の保護を別々に管理する。期限内のtokenをコピーされたケースを「絶対安全」に含めない。[S03] [S17] [S39]

## 5. 技術選定に至った過程（設計判断記録）

### ADR-01：Blind Indexを本文検索の主方式にしない

出発点は「DBを暗号化しても検索できるか」であった。完全一致用のBlind Indexや、n-gramの索引を事前生成する方法は候補になる。しかし今回必要なのは日本語部分一致、短い検索語、スレッド表示、権限付き検索であり、暗号化検索を主方式にすると独自設計範囲と漏えい評価が大きい。よって本文の通常検索を残すTDEを優先する。これはBlind Indexの一般的な否定ではない。DBサーバー自体へ平文を見せない要件へ変わった場合に再評価する。

### ADR-02：SQLite/SQLCipherではなくPostgreSQLを維持

利用者がPostgreSQL利用を予定していた。複数利用者・チャンネル・スレッド・関連メタデータ・初期構成のpgvectorを同じDBで管理する方向を維持する。SQLCipherはSQLite用であり、そのままPostgreSQLへ適用できる部品ではない。本文・索引をファイルコピーから保護する部分にpg_tdeを選定する。PostgreSQL自体の認証・認可は別途必要である。

### ADR-03：TDEを採用するが、保護範囲を試験条件にする

`pg_tde`は対象テーブル・索引などを保存時に暗号化し、DB内部では通常処理できるため検索要件と合う。一方、システムカタログ・統計・一時ファイルの対象外がある。**TDE有効化だけで全PGDATAを安全と宣言しない**。保護漏れの対策と平文検査を本番化の条件にする。[S08] [S09] [S10]

### ADR-04：専用Windowsログインユーザーを必須にしない

以前の資料ではアカウント分離が有力だったが、その後「既存の管理者を維持し、新規専用ユーザーなし」という条件が明確になった。現在の主目標はコピー耐性であり、TPMを利用する認証と暗号化で進める。組み込みサービスアカウント／サービスSIDで通常操作からの隔離を強めることは候補だが、新しい人間用ログインを強制しない。[S19]

### ADR-05：平文key.txtではなくOpenBaoを鍵管理に使う

暗号化した本文と鍵を同じコピー範囲に置けば、保存データ暗号化の意味が薄れる。OpenBaoで鍵を暗号化保管し、機械／人間の認証とポリシーを分ける。OpenBaoはDBの代わりでも暗号化そのものの代わりでもなく、pg_tde主鍵等の保管・提供を担当する。公式のpg_tde連携が存在する点を重視した。[S06] [S39]

### ADR-06：手動UnsealからAWS KMS Auto Unsealへ変更

手動解除は無人再起動と両立しないため不採用とした。OpenBaoの保存鍵をAWS KMSで自動解除する。手動Unsealを「最強」として機械的に採用するのではなく、機密性・可用性・運用性の三つで判断する。Recovery KeyはKMS鍵を失ったときの代用品ではない。[S01] [S02]

### ADR-07：別の共有PCよりAWS KMSを優先

別の共有PCに鍵管理を移すと、そのPCの管理者・故障・電源・初期解除を別途運用する必要がある。AWS KMSを採用し、鍵管理権限・削除猶予・監査・リージョン冗長化を設計する。ただし、ネット依存と費用、AWSアカウント復旧責任が増える。専用管理サーバーやHSMが既にある組織では結論が変わり得る。[S23] [S25]

### ADR-08：AWS長期アクセスキーを常置しない

IAM Roles AnywhereとTPMで保護したX.509秘密鍵を使い、必要時に一時AWS資格情報を得る。AWS公式helperのWindows CNG対応を利用する。`credential-process`を優先し、ディスクへ書く`update`や誰でも接続し得るローカル`serve`は初期案では使わない。helper/SDK/OpenBaoの実際の組み合わせは検証する。[S03] [S04] [S05]

### ADR-09：Agentは初期構成の必須部品にしない

Auto UnsealとAgent Auto-Authは別機能である。AgentがなくてもAWS KMSへの認証経路は成立し得る。さらに標準cert Auto-Authは秘密鍵ファイルを設定する方式で、Windows TPMの非exportable鍵をそのまま渡せるとは確認していない。必要なトークン更新を既製部品が安全に担当できると検証された場合だけ採用する。[S14] [S15]

### ADR-10：人間の管理認証と機械認証を分ける

人間には個人アカウント＋MFA、サービスには専用ポリシー付き機械認証を用意する。人間のパスワードを自動運転へ埋め込まない。管理は原則として担当者の個人端末から行い、共有ブラウザへ管理セッションを残さない。[S16] [S39]

### ADR-11：自動化と復旧を同時に設計する

TPMに鍵を固定するとコピーには強くなるが、端末故障時に同じ秘密鍵を移すことはできない。そこで「機械IDの再発行」と「同じデータ鍵へ正当な別経路でアクセスする復旧」を分ける。さらにAWS KMS自体が失われる場合の独立復旧バックアップを用意する。複雑化のためではなく、利用者が求める復旧可能性のための追加である。

### ADR-12（改訂）：UI選定は保留、pgvectorは初期構成へ

v1.0ではMattermostとpgvectorをともに候補とした。その後、利用者はベクトル検索を初期から組み込む方針を選択した。したがって**pgvectorは採用方針、UI／チャットOSSは保留**へ分ける。意味検索の採用とモデル・次元・近似索引の固定は別であり、後者は試験で決める。通常検索は削らない。

### ADR-13：通常処理はWSL2＋Rustへ集約

WindowsネイティブよりWSL2を利用する方式が選ばれた。Collector・Importer・API・ジョブ・PostgreSQL・検索／埋め込み処理をLinux側へ集める。Windows側は起動監督・TPM/CNG認証補助・ホスト保護とOpenBaoを担当する。2026-09-30の利用者決定によりOpenBaoは配置P1（Windows）で進める。配置方針の決定と、認証・無人起動の実証は区別する。頻繁なデータI/Oを`/mnt/c`へ往復させない。[S42]

### ADR-14：アーカイブ正本を既存チャット製品から分離

Zulip、Mattermost、Matrix、MSGA等を比較したが、現時点ではどれも採用しない。アーカイブは独立APIで提供し、製品内部テーブルへ合わせた保存やforkを先行しない。将来連携の開発がゼロになるわけではないが、取得・保存・認可の書き直しを局所化できる。

### ADR-15：バックエンドと取得を小さく同時に作る

DB/API全体を完成させてからSlack取得を始める順序ではなく、fixture→保存→認可API→検索という縦断実装と、許可されたSlackへの小さな取得能力検証を早期に行う。権限・データ形状・スレッドを確認してから範囲を広げる。

### ADR-16：単一リポジトリのモジュール設計から始める

初期は1つのRust Cargo workspaceと共有ドメインを持つ。外部DB・鍵管理は独立プロセスだが、アプリの全モジュールをマイクロサービス化しない。API／workerは同一実行物のモード分離を候補とし、障害分離が必要なら同じコードから別プロセスで動かす。Kafka・Redis・Kubernetes等を根拠なく追加しない。

### ADR-17：合成データで着手し、実データ投入を別ゲートにする

未決事項を理由に全開発を止めない。一方、鍵管理が未完成のまま実データを平文で貯めて後から暗号化する方式も採らない。実データ保存には組織承認・保護・復元試験が必要。

### ADR-18：保持原本と削除要求を両立させる

rawは再処理の根拠だが、無期限・削除不能な保存を意味しない。削除／編集前本文の保持方針をraw、添付、索引、backupにも適用する。欠損や取得不能は記録し、完全復元を保証しない。

### ADR-19：公開API契約と実装詳細を分ける

外向きの契約は`/api/v1`とOpenAPI・契約試験で管理する。利用者は製品横断の`principal_id`、Slack投稿者はSlack IDとして分離する。セッション・認可はUIやチャット製品の内部実装へ依存させない。

### ADR-20：意味検索も認可・整合性の対象

ベクトルだけ作って初期対応済みとはしない。実モデルによる日本語評価、編集後の再生成、削除と権限失効、TDE併用、復元後の再構築を受入条件にする。小規模ではpgvectorのexact searchを先に使え、ANNの導入自体を必須にしない。[S44]

## 6. 推奨する論理構成

```text
Slack Web API / Events(Socket Mode) / 承認済み旧ログ
                         │
                         ▼
              Rust Archive Service（WSL2）
       ┌─────────────────┼──────────────────┐
       │ 受信・backfill   │ 正規化・ジョブ     │ 認証・認可API
       │ durable inbox   │ 添付・embedding    │ 通常／意味検索
       └─────────────────┼──────────────────┘
                         ▼
           Percona PostgreSQL + pg_tde + pgvector
            正規化データ / 許可情報 / jobs / indexes
                 ＋ 暗号化した添付・旧原本

将来のWeb UI・連携先 ── 公開API ── Rust Archive Service
    ※UI/チャット製品は未選定。直接DB接続しない。

鍵取得（経路B）: pg_tde等 ─ 認証済みtoken ─ OpenBao
OpenBao解除（経路A）: OpenBao ─ AWS KMS
AWS認証: Windows TPM/CNG ─ Roles Anywhere ─ 短期AWS資格情報
    ※A/Bは別。OpenBaoはWindows配置P1を採用方針とし、認証・OS境界は未検証。
```

### 6.1 コンポーネントの責務

| コンポーネント | 担当 | 担当しないこと |
|---|---|---|
| Slack Connector | capability確認、履歴・返信・イベント・メンバー取得 | scope外データ取得、閲覧権の自動付与 |
| Importer | 旧原本の解析、出典hash、再処理 | 出典不明データの正式データへの推測混入 |
| Ingest Processor | 冪等更新、順序逆転対策、cursor／jobs整合性 | 古いsnapshotで新しい編集を戻す処理 |
| Worker | 添付、補完、索引、埋め込み、保持処理、backup | ACKまで重い処理を同期実行 |
| Archive API | 検証済みprincipal、チャンネル認可、検索、添付配信 | クライアント指定user_idを権限として信用すること |
| PostgreSQL＋pgvector | 正本・状態・意味検索、transaction | 検索エンジンだけで業務の認可判断 |
| pg_tde | 対象の保存時暗号化 | OS全体・system catalog・全tempの暗号化保証 |
| FileStore | 暗号化、完全性、途中失敗、参照関係 | 平文共有フォルダの公開 |
| Embedding Provider | ローカル推論の交換可能な境界 | 未承認外部AIへの本文送信 |
| OpenBao／TPM補助／AWS | 用途別秘密とA/B認証、鍵管理 | 全Slack本文のクラウド移送 |
| 起動監督 | ログインなし起動、readiness、再試行、監視 | 鍵がない場合の平文fallback |

### 6.2 実装の粒度

単一リポジトリで、domain・application・adapters・entrypointを分ける。単なるフォルダ分けではなく、domainをSlack SDK・SQLx・Web frameworkから独立させる。インターフェースはSlack、永続保存、FileStore、Identity/Secret/Embedding Provider、時刻へ設ける。全関数を抽象化するためではなく、fixtureと実環境を差し替えるためである。具体的なcrate案と依存方向は実装計画に定義する。

## 7. 物理配置：WindowsとLinuxの境界を曖昧にしない

### 7.1 合意済み配置と残る境界

**Collector／Importer／API／Worker／PostgreSQL／検索はWSL2内で動かす。** WSL distro・固定版・起動監督はP0で確認する。

Windows証明書ストア/CNGにあるTPM鍵は、Linuxコンテナから自動的に参照できるわけではない。`credential_process`は呼び出すSDKプロセスの実行環境で動く。**Linux内のOpenBaoへWindows版helperのパスを書けば完了、とはしない**。[S03] [S04]

また、公式helperの`--system-store-name`は、任意のLocalMachineストアへ切り替える指定として扱わない。今回確認した公式仕様ではCurrentUser文脈のストア名指定である。本番サービスの実行IDと鍵の所有者を先に確定する。[S03]

### 7.2 配置P1：OpenBaoをWindowsに置く採用方針（2026-09-30決定・統合未検証）

```text
Windows
  OpenBao server + AWS SDK credential_process
                       └─ Windows aws_signing_helper → CNG/TPM
  TPM認証Helper → Windows HTTPS/CNG → OpenBao cert auth
  起動監督・監視

WSL2内
  Percona PostgreSQL + pg_tde + pgvector
  Rust Collector / Importer / API / Worker / 添付・埋め込み処理
```

OpenBao公式はWindowsバイナリを提供している。AWS初期認証をWindows内で完結させ、OS境界でAWS資格情報を配る追加部品を減らすため、利用者はWindows配置を選択した。Windows常駐サービス化・実行ID・TPM/CNG・AWS SDK/helper・KMS自動解除・ストレージ・ページファイル保護は未検証である。WSLのpg_tdeへの経路Bの認証token受け渡しとHTTPS鍵取得は別途検証する。[S21]

### 7.3 配置P2：OpenBaoもWSL2へ集約する比較案（現時点では不採用）

Windows TPMへ認証処理を委譲する境界が必要になる。Windows側で署名／短期資格情報取得を行い、限定されたLinux側プロセスへ渡す方式を設計する。ただし、単純なlocalhostのHTTP資格情報サーバーを開く方法は採用しない。認証付きIPC、呼び出し元制限、資格情報非保存、再試行、失効を検証してから採用する。

**2026-09-30に利用者が配置P1（Windows）を選択した。G02/G03/G04/G07は採用方針を実証するための未完了ゲートとして維持する。** 検証で成立しない場合は問題を報告し、利用者と方針を再検討する。配置P2は比較資料として残す。通常処理をWSLへ集約する合意は維持する。この文書はOSをまたぐ認証が検証済みだと主張しない。新規ログインユーザーなしで実行IDを分ける場合は、組み込みサービスIDを候補とするが、helperのストア制約とWSLの登録ユーザーとの整合が必要である。現在のWSL上の合成OpenBao labはWindows構成の導入・移行完了を意味せず、今回の決定による既存サービス変更は行わない。定期Collectorプロトタイプを先行する。

### 7.4 常駐起動の条件

Docker Desktopの「ログイン時に起動」と、Windows起動直後のサービス復旧は同じではない。WSLディストリビューション、サービス実行文脈、Docker Engineの起動を明示的に検証する。自動ログイン、共有パスワードの平文埋め込み、既存TPMの初期化で解決してはならない。[S20]


### 7.5 Linuxファイルシステムとプロセス境界

開発コード、Cargo cache、PGDATA、WAL、添付、ジョブ状態はWSLのLinux filesystem上に置く。`/mnt/c`や`/mnt/d`をDB／大量I/Oの標準配置にしない。Windowsからの編集・SSH／Tailscale接続と、実行時にWindowsパスを往復することは別である。[S42]

WSL内のsystemdはサービス監督に利用できるが、それだけでWindows起動時に対象distroがログインなしで起動することは保証しない。Windows側の起動処理、登録ユーザー、証明書ストアとサービスID、distro停止後の再開を一体で試験する。[S20] [S43]

Docker Desktopを必須にしない。WSL内のパッケージ配置かLinux側containerかはQ14で固定し、どちらでも同じアプリ契約を維持する。秘密のWindows↔WSL受け渡しは第10章／第17章の要件を緩めない。

## 8. 鍵・認証情報の階層と管理責任

### 8.1 「すべて同じ鍵」にしない

```text
機械の身元を証明する鍵                        データを暗号化する鍵
────────────────────────                  ────────────────────
TPM内 AWS認証用秘密鍵                         AWS KMS seal key
  └─ CA発行のクライアント証明書                   └─ OpenBaoの解除に必要な鍵を保護
       └─ IAM Roles Anywhere                       └─ OpenBao内部の暗号鍵階層
            └─ 一時AWS資格情報                         └─ 保存されたpg_tde主鍵
                                                         └─ DB内部鍵
TPM内 OpenBao認証用秘密鍵                                     └─ 対象のテーブル・索引等
  └─ OpenBao cert auth
       └─ 短命OpenBao token                      添付用鍵（DB鍵とは用途を分離）
            └─ 許可された鍵の取得だけ               └─ ファイルごとの暗号化

独立復旧用の公開鍵 → 復旧用バックアップを暗号化
独立復旧用の秘密鍵 → 本体にもAWSにも依存しない保管・復旧手順
```

左側は「誰として利用するか」の認証、右側は「保存物をどう暗号化するか」である。TPM秘密鍵の更新と、データ暗号鍵のローテーションは別の処理となる。[S01] [S05] [S07] [S18]

### 8.2 秘密情報台帳

| ID | 情報 | 永続保管先の方針 | 自動利用／復旧の考え方 |
|---|---|---|---|
| K01 | AWS認証用TPM秘密鍵 | Windows Platform Crypto Providerで非exportable | CAが新しいTPM鍵へ再発行できることを別途保証 |
| K02 | OpenBao認証用TPM秘密鍵 | K01とは用途を分ける。ストア／実行IDはG02で決定 | OpenBao管理者が新証明書を承認・旧証明書を失効 |
| K03 | CAの秘密鍵 | 共有PCに置かない | 組織管理のCA。バックアップ／再発行手順を確保 |
| K04 | AWS KMS seal key | AWS KMS | 削除防止、複数リージョン案、独立復旧経路 |
| K05 | 一時AWS資格情報 | credential process出力→呼出元SDKのメモリ。通常ファイル保存しない | 期限到来時はTPMで再取得 |
| K06 | OpenBao内部の鍵階層 | OpenBaoの暗号化保存領域・稼働中メモリ | Auto UnsealがK04を利用。Recovery shareだけではK04を代替しない |
| K07 | pg_tde主鍵と旧バージョン | OpenBaoの専用パス | バックアップの保持期間中は必要な旧鍵も保持 |
| K08 | pg_tde内部鍵 | 製品の正式な暗号化メタデータ | 対応する主鍵・DBバックアップと整合して復元 |
| K09 | OpenBao runtime token | 期限付き・最小権限。DBとは別の制御された一時領域 | TPM認証Helperが更新。漏えい時に失効・再認証 |
| K10 | Slack Bot/User/App-level token | OpenBaoの専用パス等。用途ごとに分離 | Collectorに必要なものだけ配布。失効・再認可手順 |
| K11 | DBアプリ接続資格情報 | OpenBaoまたは同等の管理領域 | KMS解除用には使わない。DB起動後にアプリへ渡す |
| K12 | 添付用暗号鍵 | OpenBaoで管理する用途別鍵＋暗号化されたファイル鍵 | ファイル形式と鍵バージョンを追跡 |
| K13 | OpenBao人間用資格情報・MFA | 個人管理。共有ブラウザに保存しない | 管理担当者を複数化し、緊急用の個人別経路を用意 |
| K14 | Recovery shares | PC外・管理担当者間で分散 | 運用上の回復・緊急管理用。KMS鍵消失を救わない |
| K15 | 独立復旧用秘密鍵 | オフライン／別の管理領域 | 本体・OpenBao・AWSアカウントの喪失時にも利用可能 |

**保存を禁止する例**：本番リポジトリの`.env`、`docker-compose.yml`、PowerShell transcript、コマンド引数、平文バックアップ、ブラウザ保存パスワードにruntimeの秘密値を残さない。公開証明書・CA公開鍵・ARN・鍵の識別子・thumbprintは秘密鍵そのものではないが、不要な外部公開は避ける。

### 8.3 root key、root token、recovery sharesの区別

- **OpenBaoのroot key**：内部の保存暗号化に関わる鍵。利用者がログインに入力するパスワードではない。
- **root token**：OpenBao APIを広く操作できる管理資格情報。初期構築で必要な処理後は失効させ、平常運転には使わない。
- **recovery shares**：Auto Unseal構成の回復手続き等で使う情報。AWS KMSに代わって保存データを復号する「予備のマスターキー」ではない。
- **人間用パスワード＋MFA**：管理APIへのログイン経路。アプリの自動起動やデータ復旧用の暗号鍵と兼用しない。[S01] [S16] [S39]

## 9. 認証経路A：TPM → IAM Roles Anywhere → AWS KMS → Auto Unseal

### 9.1 目的

AWSへアクセスできる長期の秘密アクセスキーを本体に保存せず、元のTPMを使える機械だけが一時資格情報を取得する。KMSのデータ鍵そのものを共有PCへ平文ファイルとして配置しない。OpenBaoはAWS KMS sealを使って自動解除する。[S02] [S03]

### 9.2 初期設定と常時運用を分ける

初期設定では管理者がAWSアカウント、CA／Trust Anchor、Roles Anywhere profile、IAM role、KMS key、OpenBao初期化を行う。**初期設定が人手でも、毎回の起動を無人にする要件とは矛盾しない。**

常時運用では次の順になる。

1. OpenBaoのAWS SDKが、指定profileの資格情報を要求する。
2. `credential_process`がWindowsの公式`aws_signing_helper`を起動する。
3. helperは指定証明書に対応するTPM秘密鍵で認証要求を署名する。
4. IAM Roles AnywhereがCAチェーン・設定条件等を検証し、一時AWS資格情報を発行する。
5. SDKがその資格情報を使い、指定KMS鍵の必要なAPIを呼ぶ。
6. OpenBaoが保存済み情報を解除してUnsealedとなり、ローカルの通常処理が可能になる。[S01] [S02] [S03] [S04] [S05]

**検証必須**：OpenBaoで使用するAWS SDK／seal実装が、選定したprofileと`credential_process`を期待どおり利用することを実機で確認する。一般的なSDK対応を根拠に、そのまま統合済みとはしない。

### 9.3 IAMの最小権限

Runtime roleには対象のKMS key ARNへ必要な`kms:Encrypt`、`kms:Decrypt`、`kms:DescribeKey`だけを付与する。運用によって追加権限が必要になった場合は、理由とCloudTrail上の失敗を確認し、`kms:*`で解決しない。KMS管理用roleとruntime roleを分離し、runtimeに削除・無効化・鍵ポリシー書き換え・IAM変更を許可しない。[S02] [S24]

Roles Anywhereは「信頼するCAが発行した証明書なら何でも同一権限」としない。Trust Anchor、profile、roleの組み合わせを固定し、可能な証明書属性条件やAWSが案内する信頼制約を設定する。CAの秘密鍵を本体に置けば任意の身元を発行できるため、TPMのコピー耐性だけでは成立しない。[S05]

### 9.4 通信が発生するタイミング

| 操作 | IAM Roles Anywhere／KMSとの関係 |
|---|---|
| OpenBao起動・再起動・再解除 | 資格情報取得とKMS利用が必要となる主要タイミング |
| PostgreSQLだけ再起動、OpenBaoは稼働継続 | 原則は経路Bの再認証・鍵取得。これ自体を毎回AWS認証と同一視しない |
| 通常のSlack検索・保存 | KMSを各SQLの復号処理に挟まない |
| OpenBaoから通常のsecret読出し | 内部暗号鍵で処理。各取得で必ずKMSへ問い合わせる設計ではない |
| seal設定変更・鍵管理・復元等 | KMSアクセスが必要になる操作がある |
| sealの定期健全性確認 | 製品バージョン／設定に依存。起動時限定と断定しない |
| AWSバックアップ、監査、監視 | 別系統の通信。Auto Unsealの頻度とは分けて計測 |

OpenBaoの開発版ドキュメントにはseal health checkの記載がある。一方、固定リリースの説明と、開発版の将来機能を混在させない。v1.0の2.6.x参照は本番版の決定ではない。選定バージョンでCloudTrailと実行ログを確認し、実際のAPI発生時刻・回数を記録する。[S01] [S02] [S37] [S38]

一時AWS資格情報が失効しても、既にUnsealedのOpenBaoの内部鍵がその瞬間に消えるわけではない。次にAWS APIが必要になったときの資格情報再取得はSDK／helperの実動作で確認する。固定の通信間隔や「AWSは起動時の1回だけ」といった運用前提を置かない。[S04]

### 9.5 接続できない場合

起動時にAWSへ接続できない場合、OpenBaoをsealedのまま再試行し、DBやCollectorを平文で起動しない。ネット復旧後は人手を待たずに再開する。既に稼働している場合は、既存のローカル処理が続くことと、鍵管理操作・次回再起動が成功することを区別して監視する。[S01]

### 9.6 証明書更新

本番の証明書期間・更新方法はCA運用と合わせて決める。初期目標案は「期限の30日前から更新、14日・7日前に追加通知」である。新旧証明書の重複有効期間を設け、新証明書でAWS認証・OpenBao認証・再起動まで通った後に旧証明書を失効する。既存のテスト証明書は2026年10月20日に失効するため、これを本番の恒久IDにしない。

## 10. 認証経路B：TPM → OpenBao → pg_tdeの鍵取得

### 10.1 Aが動いてもBは必要

OpenBaoがUnsealedになっても、PostgreSQLが無認証で主鍵を取得できてはならない。公式のpg_tde連携は、OpenBaoに提示するtokenを`secret_token_path`で読み込む。**AWS資格情報をこのtokenの代わりに渡してはいけない。**[S06]

### 10.2 TPM認証Helperの責務（設計提案）

Windows証明書ストア/CNGを利用できる小さなHelperを実装・検証する。役割を次に限定する。

| 入力 | 処理 | 出力 |
|---|---|---|
| 固定したOpenBao URL、信頼CA、証明書thumbprint、auth role | TLSサーバー検証を有効にし、TPM証明書でcert login | 許可範囲を絞った短命OpenBao token |
| tokenの期限・更新状態 | 更新可能ならrenew、不可なら再認証 | tokenの安全な置換と健全性情報 |
| 限定された起動依頼 | 到達性・readiness待ち、指数バックオフ＋揺らぎ | 秘密を含まない成功／失敗ステータス |

任意のURL、任意の証明書、任意のsecret pathを利用者から受け取る万能な署名／秘密取得APIは作らない。TLS検証無効化、任意コマンド実行、tokenを標準出力ログへ流す動作は本番禁止とする。

初期のtoken寿命は**例として15分、更新／再認証の試験対象**とするが、これは確定値ではない。ネット一時断やDBの鍵再取得に耐える範囲を測って決める。短命化で運用が頻繁に停止する設定は採用しない。

### 10.3 OpenBao policy

用途別のpathとroleを分ける。

```text
secret/slacklogger/prod/tde/...         DB主鍵
secret/slacklogger/prod/attachments/... 添付用鍵
secret/slacklogger/prod/slack/...       Slack APIの秘密情報
secret/slacklogger/prod/database/...    アプリのDB接続資格情報
```

上記は**論理パス案**であり、KV v2 APIの`data/`、`metadata/`等の実pathや権限は採用製品のAPIに合わせる。コードへそのまま貼る設定ではない。

DB通常運転用tokenに、人間の管理機能・別環境の鍵・CA秘密鍵・バックアップ復旧秘密鍵を許可しない。初期鍵生成やローテーションでwrite権限が必要なら、常時読み取り用roleと一時管理用roleの分離が製品フロー上可能か確認する。**公式サンプルからwrite権限を消して動作未確認のまま運用しない。**[S06] [S07]

### 10.4 tokenファイルの扱い

目標は、DB保存領域や通常バックアップへtokenを含めず、必要なDBプロセスだけが読むことである。Linux側の限定したメモリファイルシステムを候補にするが、次を必ず検証する。

- `tmpfs`はswapへ書き出され得る。WSLのswap、Windowsページファイル、休止状態、クラッシュダンプも別に確認する。「RAMに置いたからディスクに絶対残らない」と記載しない。[S20] [S21] [S22]
- 二つのコンテナにそれぞれ`tmpfs`を指定しても、同じファイルを共有するわけではない。共有すべき一時領域を一つ作り、許可したプロセスだけへ渡す。
- token更新は同じ一時ディレクトリ内の新規ファイルに完全書き込み後、atomic rename等で置換する。短い空ファイルや途中の文字列をDBに読ませない。
- owner・permission・読み取り専用mount・受け渡しIPCを確認する。`chmod 600`だけで同じOSユーザーやホスト管理者から絶対守れるとはしない。
- pg_tdeがtoken更新をいつ再読込するか、期限切れ・失効・鍵キャッシュ・DB再起動・同時処理でどう振る舞うかを試験する。
- OpenBao、AWS、Slackのtokenを同じファイルに混在させない。外部へ送るtokenを誤る実装を防ぐ。

**重要な残余リスク**：有効なOpenBao tokenがコピーされ、攻撃者が主鍵を取得すれば、そのtokenが後で失効しても取得済み主鍵は取り消せない。TTLは露出時間を狭める対策であり、主鍵窃取後の機密性を回復する保証ではない。[S17]

### 10.5 Agent採用の条件

Agentの採用理由は「認証・更新・配布を既存機能で安全に減らせること」である。現在の標準cert Auto-AuthはPEM秘密鍵ファイルを取るため、今回のWindows TPM鍵をそのまま指定する前提にはしない。[S14] [S15]

採用するなら、(1) Windows TPM/CNG接続、(2) bootstrapのコピー耐性、(3) tokenを扱う境界、(4)失効時の再認証、(5)追加プロセスの必要性が、独自Helperより明確に改善することを示す。Agentを追加してもAuto Unsealの代わりにはならない。

### 10.6 人間用の管理経路C

人間は個人別のOpenBao管理ログインを持ち、パスワード＋MFAまたは組織IdP＋MFAを使う。自動運転の認証情報を人間へ配らず、人間のパスワードをHelperへ保存しない。root tokenは日常用にしない。MFA設定・回復コード・緊急管理roleも監査し、単独担当者の退職や紛失で復旧不能にしない。[S16] [S39]

共有の管理者アカウントのブラウザで管理者がログイン状態を残さない。管理は可能なら本人の端末から、Tailscale等で制限した管理経路を使う。通常のアーカイブ利用者のログインと、OpenBao管理者ログインは別である。

## 11. 保存データの暗号化範囲

### 11.1 TDEを入れるだけで全体が暗号化されるわけではない

| 保存物 | 方針／検証 |
|---|---|
| メッセージ・チャンネル・ユーザー・受信イベント | 対象テーブルが正式な暗号化storageを使用することを自動検査 |
| TOAST・検索索引・ベクトル索引 | pg_tdeの対応範囲と実保存物を検証。拡張の組合せを独立試験 |
| WAL・アーカイブWAL | 選定版のWAL暗号化を有効化し、バックアップ・PITRまで検証 |
| システムカタログ・統計 | 暗号化対象外がある。元の本文値が入り得るため対策必須 |
| ソート等の一時ファイル | 対象外がある。上限付き一時領域、spillを考慮した運用が必要 |
| DBログ・アプリログ | SQL全文、bind値、本文、tokenを通常出力しない |
| 添付・raw JSON・旧出力 | DB外のため独立して暗号化／取り込み後の扱いを決める |
| メモリ・pagefile・swap・dump | TDEの対象外。OSと実行環境の設定を検証 |
| pg_dump等の論理バックアップ | TDEが引き継がれないため、生成時に別方式で暗号化 |

pg_tdeの公式制限では、システムテーブルと一部の一時ファイルが暗号化されない。PostgreSQLの統計には列の実値を持つ項目がある。この二つを組み合わせると、本文テーブルの暗号化だけではコピー対策の受入条件を満たさない可能性がある。[S08] [S09] [S10]

### 11.2 統計情報の対策

機密本文・raw JSON・ファイル名等について、統計に何が残るかを試験する。機密列の統計収集を制限する設定や、拡張統計を作らない方針は候補であるが、性能・既存統計・古い物理ページ・拡張内部情報まで含めた検証が必要である。`SET STATISTICS 0`を実行した事実だけで、既存ディスク上から本文が消えたと扱わない。

可能なら新規暗号化クラスタへダミー→本番移行する。移行元の平文DB、dump、旧volumeを放置しない。システムカタログへの独自書換えや未検証の破壊的コマンドで対処しない。対策が不足する場合は、本番化を止め、保存領域の追加保護か別のTDE実装を設計変更として承認する。

### 11.3 添付ファイル

原本フォルダを平文で共有しない。ファイルごとに認証付き暗号化を行い、ファイル識別子・暗号形式の版・鍵ID・暗号化nonce等をメタデータとして管理する。AES-GCM等の標準方式を実績あるライブラリ経由で利用し、独自暗号方式・独自nonce規則を作らない。大容量ファイルではライブラリが提供する安全なストリーミング形式を選び、破損検知・途中切断・部分取得を試験する。

設計候補は、ファイルごとのランダムDEKを用途別の鍵で保護するenvelope方式である。DBの主鍵と添付用鍵を用途分離し、保存済みファイルを開くのに必要な旧鍵を保持する。形式の採用は既存言語・ライブラリを確認してから確定する。

復号は認可済みの配信処理で行い、共有フォルダへ展開しない。必要な一時ファイルは容量・寿命・暗号化を管理し、処理終了時だけでなく異常終了後も清掃できるようにする。添付URLには人間の読みやすい機密ファイル名を露出させず、推測困難なIDを使う。ただしURLが推測困難なだけで認可を省略しない。

### 11.4 BitLockerの役割

BitLockerはSSDのオフライン持ち出し、swap等への追加防御として併用を検討する。ただし、起動して解除されたボリュームから普通に読めるファイルのコピーが暗号化されるわけではない。TPM自動解除と無人起動の方針、回復キーのPC外保管を合わせて確認する。BitLockerの状態と回復キーの保管は、この会話では未確認である。

### 11.5 rawとベクトルも機密データとして扱う

`event_inbox`、旧ログ原本、blocks／attachments JSON、本文hash、埋め込み、検索用複製に保存期間・アクセス制御を適用する。hashやvectorになったことを匿名化と扱わない。D0のダミーDBは使い捨てとし、D1/R0は選定済み暗号化クラスタを新設する。`pgvector`のtable／index／build tempと`pg_tde`の併用はG05/G15で試験する。[S08] [S44]

## 12. Slackデータの取得・取り込み設計

### 12.1 三つの入力経路

| 経路 | 主な用途 | 方針 |
|---|---|---|
| 旧SlackLogger出力／公式エクスポート | 初期データ | ファイルの出所・形式・範囲・hashを記録し、再実行可能にする |
| Web API history/replies | 初回取得・差分補完 | 権限・レート制限・ページングを守り、永続cursorで再開 |
| Events API＋Socket Mode | 新着・編集・削除等 | 外向き接続で受信し、重複と切断を前提に処理 |

**接続方式の第一検証候補**としてSocket Modeを採る。UI選定とは無関係に実装できる。公開HTTP受信エンドポイントを用意せずにイベントを受け取れるため、共有PCの外部公開を増やさずに済む。App-level tokenとBot/User tokenは用途が違うので混同しない。[S31] [S32] [S40]

### 12.2 信頼性とACK

受信イベントは、ID・受信時刻・workspace・取得元を付けて暗号化されたdurable inboxへ保存する。ACKは耐久保存の成功後に行う方針とし、Slackの応答期限内に間に合うよう、受信保存と重い添付・索引処理を分離する。保存できない状態でACKだけ返して破棄しない。採用ライブラリの自動ACK挙動も調べる。[S31] [S32]

重い処理はinboxから非同期workerが行う。正規化更新と処理済み状態を同じDBトランザクションで扱い、停止後の再処理で重複しない。Events APIのevent ID、Socket Modeのenvelope ID、メッセージのtsは用途を分けて記録する。

### 12.3 履歴・スレッド取得

`conversations.history`と`conversations.replies`の権限・利用可能tokenを実ワークスペースで確認する。Botがすべてのprivate channelやDMを読めると仮定しない。アプリ種別によってレート制限が違うため、商用配布向けの制限値を内部アプリへ無条件に適用しない。429は`Retry-After`を尊重し、workspace・method単位に制限する。[S33] [S34] [S35]

履歴cursorは取得ページの保存完了後に進める。**Slackのcursorを永続的に有効な再開キーとは扱わない。** 走査の時間窓、確定済み区間、重なり幅も保存し、失効時はその窓から冪等に再走査する。[S45]期間を少し重ねて再取得しても重複しないようにし、最後の取得時刻だけで取りこぼしがないと扱わない。削除や編集の追跡は、欠損している期間が分かる状態にする。

### 12.4 旧ログのインポート

旧ファイルは、まず形式・文字コード・改行・日付・タイムゾーン・スレッド構造・添付参照を分析する。「7-Zipで展開すると化けにくい」という会話情報を、すべてのファイル形式が確定した仕様として扱わない。展開・変換は原本を保全した検証コピーで行う。

取り込み単位に`source_id`、原本hash、インポータ版、件数、失敗行、開始／完了日時を残す。原本を本番フォルダへ平文保管しない。既に過去履歴が失われている可能性を記録し、未取得期間をUIで確認できるようにする。

### 12.5 削除・編集履歴の方針

当面は、Slackで削除されたメッセージと添付も残し続ける。本番は削除を反映せず、保存済みの本文と添付を画面と検索に出す。返信の付いた親が削除されたときのSlackの記録（`subtype: tombstone`）は、保存済みのメッセージを置き換えない。後から削除された添付も、記録と保存済みの本体を残す。

編集されたメッセージは、画面と検索に最新の本文を出す。編集で消した部分も画面と検索には出さない。編集前の本文はDBの内部に残し、方針を変えられるようにする。版が同じで内容の違う記録は保存済みの本文を残し、写しを内部に並べて残す。編集で参照が外れた添付は、記録と保存済みの本体を残す。

削除の機能は、合成データ用のD0モード（`SLACKLOGGER_MODE=d0`）でだけ動かす。この文書の削除の反映とpurgeの記述は、D0の削除の機能に当てはまる。DMの保存は自動で広げない。正式なretention／削除要求の扱いは組織が決定する。削除要求で消す場合は、バックアップから復元しても再公開されない仕組みを設ける。

削除の機能を使わない本番のモードでは、次のとおり扱う。

- Slackの削除は事実だけを`deletion_tombstones`に記録する（`purge_state = blocked`、`purge_error_code = deletion_disabled`）。本文・状態・添付・生の事象はそのまま残し、後から届いた写しも保存する。purgeの仕事は実行しない。
- 同じ版で内容の食い違う記録は、保存済みの本文を残したまま`message_revisions`に並べて残し、`reconcile_message`の仕事を積む。
- 編集で参照が外れた添付は、リンクだけを外し、ファイルの記録・取得の仕事・保存済みの本体は残す。
- 返信の付いた親が消されたときにSlackが残す記録（`subtype: tombstone`）は公開収集のparser v7以降で保存し、既に保存しているメッセージを置き換えない（[過去ログの取り込み](../import.md)）。

### 12.6 取得能力を先に確認する

許可されたworkspace／channel IDをallowlistとして明示する。capability記録には、token種別（秘密値なし）、scope、対象、method、確認日時、成功／失敗コードを保存する。`history`成功だけで`replies`・添付・membershipも可能とはしない。現行の`conversations.replies`資料のBot/User scope欄と実トークンを照合し、古い資料だけで「Bot不可」または「Botで全部可」と固定しない。[S34] [S35] [S40]

新着受信のdurable inboxを確立してから初回backfillの境界時刻T0を記録する方式を初期提案とする。両方のデータが重なっても冪等に処理し、切断期間はcoverageに残す。Slackが配送しなかったイベントや取得不能な履歴を復元できると約束しない。

### 12.7 編集・削除・遅延イベント

同じメッセージの処理はtransaction／行ロック等で直列化する。投稿時刻`ts`と編集・削除の版時刻、受信時刻、取得リクエスト時刻を分け、古いhistoryレスポンスで新しい編集を戻さない。順序が確定できなければ再照合ジョブへ送り、単純な「最後に受信したものを採用」で決めない。D0では、削除tombstoneを古いimport/backfillで復活させない。本番は削除の記録があっても、後から届いた写しを保存する。具体的な規則とテストはAPI分冊第3章を参照する。

### 12.8 rawの保持と最小取得

raw payloadの耐久保存は、承認済み保持期間の範囲内で行う。allowlist外の内容が配信された場合は、その本文を恒久保存しない。必要最小限の重複排除metadataと廃棄理由だけを残す。編集前の本文と削除された本文は12.5の方針で残す。検証は合成データで続ける。

### 12.9 D0定期履歴Collectorの具体契約（合成Rust実装・限定WSL検証あり）

Rustの汎用Collector workerで、明示したtargetを定期pollする。core／DB stateはtargetごとに分離し、現行CLIは1 processで1 targetを扱う。既定poll間隔は5分、設定で1時間にできる。9/30に合成Rust実装と限定WSL検証を完了したが、runtimeの証拠はtest-binary経路であり、配布用実行ファイルのHTTP経路・実Slack継続運用の受入ではない。実Slack adapterは承認済みの固定channelに限定し、target・token・scope・API method・境界semanticsは個別確認する。API processとCollector workerを独立させ、APIへSlack tokenを渡さない。詳細なstate machine・受入matrix・安全境界は[Collector契約](../collector.md)、現在の実装状況は[実装状況](../status.md)を参照する。以下の設計要件すべてが実装済み・受入済みという意味ではない。

初回bootstrapの開始候補は実行開始時刻から**UTC暦上1か月前**であり、30日前固定ではない。暦月差し引き時に対象日が存在しない場合は前月末へclampする。継続取得は最後に完了したcoverage end watermarkから10分overlapし、自然キーによる冪等処理を行う。windowはUTCで固定し、再試行・再起動時に境界を変えない。大きいwindowを有限のspanへ分割することは後続要件で、現行runtimeは初回窓を自動分割しない。coverage gapを越えて後続watermarkへ進まない。

API page、record、byte、処理時間とDB batchをboundedにする。各ページのデータとpage checkpointは同じDB transactionで保存し、処理上限、上流失敗、held／uncertain record、pagination終端不明はpartial／uncertain coverageとして保持する。短いpageや空応答だけを終端とみなさない。**watermarkは、source終端を確認し、全pageの永続化とcoverage completeを確認した後の最終transactionでのみ進める。** page commit後のfailureやfinal transaction前のrestartは、同じpending windowを冪等に再開する。cursorは期限切れに備えた短期page位置であり、watermarkではない。

429は`Retry-After`を尊重する。workspace／method共有のrate limitと指数backoff＋jitterは後続要件で、現行runtimeでは未実装。target/window排他はPostgreSQL session advisory lockと永続fence epochで実装し、古いepochの結果commitを拒否する。これは期限付きlease／failover timerではない。現行CLI・固定page上限・schemaは[Collector契約](../collector.md)を参照し、実Slackでの値・運用は別途確定する。invalid config／mapping・権限拒否はsourceへ接続せずfail closedまたはblocked、target disabledは新規取得を停止してwatermarkを維持する。秘密はrepo外owner限定token file等の供給経路を推奨し、token・本文・raw response・cursor・完全URL・生errorを通常ログへ出さない。添付はmetadata onlyとしbyte列をfetchしない。

polling window外にある過去messageのedit/delete、および古いparentへの新replyをhistory＋overlapだけで確実に捕捉できるとはしない。完全性を主張する前のP0として、後続のEvents API durable受信（Socket Modeは候補・未選定）と既知threadのbounded reconciliationを設計・検証し、P1として過去messageのedit/delete coverageを確認する。配送・履歴取得不能のgapはcoverageに残し、完全成功を偽らない。合成D0 Collectorの作業はAWS DR/F1試験を新たな前提にしないが、既存の保存保護・G05/F1/R0/R1ゲートは緩和しない。

## 13. 論理データモデル（実装前の提案）

実テーブル名や既存スキーマは未確認である。下表は責務と不変条件を定めるもので、既存DBへ無条件に実行するマイグレーションではない。

| エンティティ | 主な項目 | 不変条件・補足 |
|---|---|---|
| workspaces | workspace_id、表示名、設定、状態 | tenant境界の起点 |
| principals / identity_links | principal_id、issuer、subject、状態 | アーカイブ利用者とIdPの検証済みID。emailだけで自動照合しない |
| users / slack_identity_links | workspace_id、slack_user_id、表示名、状態、principal対応 | 投稿者とログイン利用者を分離。履歴投稿者を自動でログイン可能にしない |
| channels | workspace_id、channel_id、種別、private、archived | public/private/DMを明示し、unknownは非公開扱い |
| memberships | workspace_id、channel_id、user_id、状態、確認時刻、取得元 | 推測による閲覧権付与をしない |
| messages | workspace_id、channel_id、ts、thread_ts、sender、body、edited_at、deleted_at | UNIQUE(workspace_id,channel_id,ts) |
| message_revisions | message key、revision、本文、取得元、適用時刻 | 保存は組織方針に従う |
| event_inbox | workspace_id、event_id、envelope_id、raw payload、received_at、state、attempts | 重複処理を識別、raw本文も機密データ |
| files | file_id、暗号化storage_id、mime、サイズ、hash、key_id、state | 保存成功前はreadyにしない |
| message_files | message key、file_id | 添付は関連メッセージの認可も確認 |
| ingest_cursors | workspace、channel、method、cursor、high_watermark、updated_at | データcommit後に前進 |
| import_sources | source_id、原本hash、形式、インポータ版、件数 | 原本との追跡可能性 |
| jobs | job_type、対象ID、状態、lease、再試行時刻、失敗理由 | worker再起動で回収可能 |
| audit_events | actor、action、対象ID、結果、時刻 | 本文・tokenは通常ログに含めない |
| key_references | provider、key_id、version、用途、state | 秘密鍵そのものを平文格納しない |
| embeddings / embedding_models | message key、chunk_id、model/revision、dimension、vector、source_hash | **初期構成**。原文版・モデル版・権限を追跡 |
| archive_policies / deletion_tombstones | 対象、policy version、保持期限、削除状態 | raw／backup復元を含め、削除済み本文の再公開を防ぐ |
| source_capabilities / sync_coverage | source、対象、method、試験結果、走査区間、欠損理由 | 取得完了と取得不能を区別する |
| source_refs | 内部ID、source種別、外部ID、取得元 | 将来のUIやチャット製品IDに主キーを依存させない |

Slackの`ts`はfloatで扱わない。原文の文字列表現または精度を保てる形式で保持し、文字列IDと人間向け日時を分離する。thread親の取得が後になるケースを許容し、親不在で本文を捨てない。workspace IDを省いた一意制約にしない。

添付のダウンロードとDBトランザクションは一体にできないため、`pending → downloaded/encrypted → ready`を管理する。暗号化ファイルが完成し、その完全性を確認してからDBでreadyにする。残った未参照ファイルはIDベースの回収jobで扱う。

API分冊の第2章で不変条件を詳述する。上表はテーブル数の強制ではなく論理責務であり、P1でmigrationを作る際に結合・分離の理由を記録する。`thread_ts`の親不在を許す一方、別workspace／channelへの誤った親参照は拒否する。

## 14. 閲覧認証・チャンネル認可・API

### 14.1 保存権限と閲覧権限を分ける

Collectorが読める全チャンネルを、すべてのアーカイブ利用者に公開してはならない。個人のSlack IDとアーカイブ利用者IDの対応を検証し、現時点のメンバーシップを基準とする方式を初期案とする。「過去に所属していたから永久に閲覧可能」などの扱いは別途承認が必要である。[S32] [S36]

private channelやDMの権限が取得できない／不明な場合は、許可を推測しない。同期の経路・頻度・失効の伝播期限を定め、期限超過時のprivateデータの取り扱いはfail closedを基本にする。public扱いもworkspaceの公開範囲を越えない。

### 14.2 すべての経路へ同じ認可を適用

チャンネル一覧、メッセージ一覧、スレッド、検索、検索候補、件数、ハイライト、添付preview、ダウンロード、exportに同じ認可を適用する。権限のない検索候補を取得してからブラウザで隠すのではなく、サーバー側の検索候補生成段階で除外する。

初期構成のベクトル検索でも同じであり、許可されていない本文をrerankerやLLMへ渡してから表示だけを隠してはならない。外部の埋め込み生成サービス利用は、データ送信先と契約・ポリシーの承認後に別途判断する。

### 14.3 API境界の提案

```text
GET  /api/v1/me
GET  /api/v1/workspaces/{workspace_id}/channels
GET  /api/v1/workspaces/{workspace_id}/channels/{channel_id}/messages
GET  /api/v1/workspaces/{workspace_id}/messages/{message_id}
GET  /api/v1/workspaces/{workspace_id}/messages/{message_id}/thread
POST /api/v1/workspaces/{workspace_id}/search
GET  /api/v1/workspaces/{workspace_id}/files/{file_id}/content
GET  /api/v1/workspaces/{workspace_id}/status
GET  /internal/health/live
GET  /internal/health/ready
```

workspace/user/channelの組合せを毎回検証する。クライアントが送った`user_id`や`allowed_channels`を権限の根拠にしない。cursorは署名またはサーバー側検証により、別ユーザーの検索条件へ流用されても認可を越えないようにする。本文中のリンク・HTML・ファイル名はXSS対策を行う。

### 14.4 PostgreSQLのroleとRLS

`ingest_writer`、`archive_reader`、`migration_owner`等を用途分離し、通常アプリはsuperuser・BYPASSRLS・テーブル所有者で動かさない。RLSは追加防御の候補であり、接続poolを使う場合は信頼できる認証文脈をトランザクション内で設定し、返却時に漏らさない。利用者が自由に書き換えられるDB session変数を唯一の権限根拠にしない。[S11]

Mattermost等の既存サービスを選んだ場合、独自RLSを後付けすればSlack権限が同期するわけではない。製品本来の権限モデル・DB接続方式・別コピーを確認してから、この設計との統合可否を判定する。

### 14.5 API契約と公開前の認証

上記の`channel_id`・`message_id`はアーカイブ内部IDで、Slack IDはレスポンスのsource情報として保持する。API仕様・エラー・ページング・返却例は[API分冊](SlackLogger_API_Data_Model.md)を正とする。API仕様は次のチャットでOpenAPIへ落とし、契約テストを作る。現時点で実在するendpointではない。

検索本文をURLへ含めないようPOSTを初期契約とする。request body・query・認証headerを通常ログへ出さない。未公開段階でも認可を作り、固定テスト利用者の注入はテストビルド専用にする。IdP、無効化、セッション失効、管理経路と一般公開経路はQ13/Q18で確定する。SSO認証成功だけではSlackの閲覧権を与えない。

## 15. 検索方式と性能方針

### 15.1 通常検索と意味検索を初期から両立する

利用者は正確な語句・名前・日付と、言い換えを含む意味の両方で探す。したがって通常検索とpgvectorを初期から実装し、片方で代替しない。TDE、認可、原文版追跡を同じ受入条件にする。

| 検索 | 初期方針 |
|---|---|
| チャンネル・送信者・期間 | 通常の索引と認可条件 |
| 文字どおりの部分一致 | パラメータ化LIKE/ILIKEを基準、`%`・`_`等をliteral escape |
| 日本語の短語／部分一致 | pg_trgmを検証、pg_bigmや分かち書きFTSは比較して固定 |
| 意味検索 | **pgvector＋実モデルの埋め込みを初期必須**。モデルはQ15で選定 |
| ハイブリッド | literal／意味検索の両方が安定後、順位統合のPoCを同じ初期開発系列で評価。初回公開の必須範囲は台帳で明記 |

pg_trgm／pg_bigmの得意不得意を英語／日本語だけで二分しない。短語・記号・大小文字・名前・日本語フレーズを評価fixtureにする。単にPostgreSQL FTSを有効にして日本語検索完成とは扱わない。[S12] [S13]

### 15.2 意味検索のパイプライン

本文を正規化→chunk化→ローカルEmbedding Provider→モデル名・revision・次元・原文hash付きでpgvectorへ保存→認可付き検索、とする。プロバイダー境界は交換可能にするが、初期完了にはfakeではない実モデルが必要。外部API利用は別途組織承認がない限り無効。推論プロセスにPython等が必要かはモデル選定時に決め、Rustアプリ全体をPythonへ戻さない。

メッセージ編集・削除時に旧vectorを直ちに検索対象外にし、非同期生成のcommit時にも原文版と削除状態を再確認する。モデル未準備・次元不一致・生成失敗をkeyword検索成功に見せかけない。状態・エラー・再試行を返す。

小規模の初回はpgvectorのexact searchで意味検索を実装できる。HNSW/IVFFlatの構築は件数と負荷を測って決める。モデルごとに次元が違う場合、同じ距離空間へ混在させず、model revision単位に検索対象と索引を分ける。[S44]

### 15.3 認可とANNの注意

認可条件をSQL／RLS等のサーバー側へ入れ、許可されない本文・snippet・件数をクライアント、reranker、LLMに渡さない。pgvectorの近似索引では内部scan後にfilterが適用されて結果件数が減ることがある。これは検索品質／計画の論点であり、APIが未認可行を返してよい理由にはならない。初期はexactを基準に、ANN導入時はfilter下の再現率・件数・レイテンシをG15で比較する。[S44]

### 15.4 性能と保存保護

通常SQLはパラメータ化し、期間・件数・timeout・statement costを制限する。統計・temp・索引構築・埋め込みの一時データへ平文が残らないか確認する。`pg_tde＋pgvector`が同時インストールできただけで運用可能と判定しない。[S08]

登録約200人は同時200接続の実測値ではない。共有PCのメモリ約16GiB・4コアという旧記録をP0で再確認し、平常時負荷を計測する。最初はembedding workerを1並列の試験設定とし、同時数・モデル常駐時間・CPU／RAM上限はQ11/Q15/G18で決める。GPUや巨大LLMは必須にしない。

#### 初期意味検索の完了条件

1. 実モデルで合成日本語の言い換え検索を実行し、評価queryと期待例を記録する。
2. 本文の編集後に旧vectorが返らず、新版の再生成が完了する。
3. 脱退・停止ユーザーを本文／件数／snippet／vector検索へ反映する。削除の扱いは12.5による。
4. 再起動・再実行で重複せず、検索索引を原文とモデルmetadataから再構築できる。
5. TDEの保護、バックアップ復元、CPU／RAM測定を終える。fake vectorだけのテストは1の代わりにならない。

## 16. 無人起動・停止・再試行の状態機械

### 16.1 起動の依存順序

| 順番 | 状態 | 完了条件 | 失敗時 |
|---|---|---|---|
| 0 | BOOT | Windows起動、ネット・時刻同期・TPM利用準備 | OS／ネット監視。認証エラーを時刻ずれと区別 |
| 1 | RUNTIME_READY | 必要なWindowsサービスとWSL/Linux実行環境が利用可能 | 再試行。人間のデスクトップログインを要求しない |
| 2 | AWS_AUTH_READY | TPMでRoles Anywhere認証、一時AWS資格情報を取得 | 証明書期限／CA／IAM／DNS／ネットを区別して通知 |
| 3 | BAO_UNSEALED | OpenBaoがAWS KMSで解除、APIの健全性確認成功 | sealedのまま待機。平文構成へfallbackしない |
| 4 | BAO_CLIENT_AUTH_READY | 経路BでOpenBao tokenを取得し、有効な一時ファイルへ配置 | tokenなしでDBを起動しない |
| 5 | DB_READY | PG起動、必要な鍵・WALが利用可能、SELECTによる健全性確認 | 対応する鍵バージョン・token・DB状態を調査 |
| 6 | APP_SECRETS_READY | Slack token／DB接続情報／添付鍵を必要な処理へ限定配布 | APIを公開しない／Collectorを接続しない |
| 7 | ARCHIVE_READY | migration版確認、APIが認可付きで稼働 | 不一致なら管理通知し停止 |
| 8 | COLLECTOR_READY | Socket Mode接続、未処理inboxと補完jobの回収 | 受信できない期間を記録し再接続 |
| 9 | RUNNING | 収集遅延・検索・バックアップ・鍵期限の監視 | 部分故障を記録し対象だけ再試行 |

停止時は逆方向を基本とし、Collectorの新規受信を止めて保存済みjobを確定し、API／DB／OpenBaoを停止する。停電ではこの順に停止できないため、DBの耐久性・添付の途中ファイル・jobのleaseを検証する。

### 16.2 循環依存を作らない

**OpenBaoの保存backendとして、そのOpenBaoが解除しないと起動できないPostgreSQLを使わない。** 本構成ではOpenBaoのIntegrated Storage（Raft）の独立保存領域を候補とする。[S26]

AWS認証に必要な公開CA、証明書識別子、ARN、role設定、TLS信頼設定は、OpenBao起動前に利用可能にする。ただし秘密値を平文化するのではなく、TPMと公開設定でbootstrapできる形にする。

Helperのログ出力先や起動監督の設定も、DBが起動しないとアクセスできない場所へ置かない。証明書更新サービスが、失効した証明書でしか認証できない循環を作らない。

### 16.3 本当に無人かを確認する試験

Windowsを実際に再起動し、**サインイン画面のまま**、他端末からreadiness・受信時刻・検索を確認する。自動ログイン、UAC確認の手動クリック、OpenBaoの手動Unsealが残っていればR07未達である。

ネットを起動後しばらく切断してから復帰させる試験も行う。有限回で諦めたままになる設定を避け、再試行には上限間隔と通知を設ける。毎秒の再認証でAWSやSlackへ負荷をかけない。

### 16.4 背景処理の実行規則

初期はPostgreSQLの永続jobsテーブルを使う。`queued → running → succeeded`を基本に、`retry_wait / blocked / failed / cancelled`を区別する。lease失効後は別workerが回収でき、同じ仕事を再実行しても結果が重複しない。job生成と元データ更新を同一transactionに含める。

受信永続化・権限更新を、embedding・大きな添付・旧ログ変換より優先する。外部API rate limitはmethod／workspace単位に共有し、workerごとの独立制限で総量が超過しないようにする。401/失効token等の恒久失敗と429/一時断を分け、秘密値なしで運用担当へ通知する。

APIが停止しても受信永続化を不要に停止させない。DB／鍵の未準備では永続保存を伴うCollectorを起動しない。APIとworkerは起動モードを分離できるが、初期に別コードベースや別業務DBへ分けない。

## 17. 接続・公開範囲・配置ファイルの方針

### 17.1 接続表（設計上の許可関係）

| 接続元→接続先 | 用途 | 公開方針 |
|---|---|---|
| 個人端末→Archive UI/API | ログ閲覧 | 公開前にQ18で経路を決定。HTTPS＋アプリ個人認証。Tailscaleを200人全員必須とは未決定 |
| 管理担当端末→OpenBao管理API | 管理 | 一般利用者の公開経路と分離、MFA、監査 |
| Windows helper→Roles Anywhere | 一時AWS資格情報 | 外向きHTTPS。CA／IAMで認証 |
| OpenBao→AWS KMS | Auto Unseal等 | 外向きHTTPS。runtime IAM最小権限 |
| TPM認証Helper→OpenBao | cert login／renew | TLSサーバー検証＋クライアント認証 |
| pg_tde→OpenBao | 主鍵取得 | 接続元・経路を制限、必要tokenを要求 |
| Collector/API→PostgreSQL | 保存／検索 | 一般利用者にDBポートを公開しない |
| Collector→Slack | イベント／履歴／添付取得 | 外向きTLS、scope最小化 |
| backup処理→offsite保存 | 暗号化済みバックアップ | backup専用資格情報。通常runtimeと分離 |

`localhost`やDocker network内であることを認証の代わりにしない。Tailscaleの接続成功はDB／OpenBaoの閲覧許可を意味しない。AWS helperの`serve`による資格情報endpointは、同じホストの他プロセスが取得できるリスクを避けるため初期案では使用しない。[S03]

### 17.2 ディレクトリ構造の概念案

```text
Windows: C:\ProgramData\SlackLogger\
  config/               公開設定、ARN、URL、thumbprint、版情報
  bin/                  署名／hash検証済み実行物
  bao-data/             OpenBao自身が暗号化した永続storage
  logs/                 秘密・本文を除いた運用ログ
  state/                起動状態（秘密を含めない）

Windows証明書ストア / TPM
  AWS認証鍵、OpenBao認証鍵（実行IDとの整合は検証）

Linux runtime（WSLのLinux filesystem上）:
  /home/<wsl-user>/projects/slacklogger/  開発ソース案。既存repoがあればそちらを優先
  /etc/slacklogger/                     秘密値を含まない設定
  /srv/slacklogger/pgdata/       pg_tdeの対象データ＋対象外metadata
  /srv/slacklogger/attachments/  暗号化された添付
  /srv/slacklogger/imports/      保持方針付きの暗号化旧資料
  /srv/slacklogger/models/       検証済みモデル・tokenizer。本文cacheは別途保護
  /run/slacklogger-secrets/      制御された一時領域（swap等を検証）
  /run/slacklogger-temp/         上限付きの一時処理領域

offsite:
  operational-backups/          通常復旧用
  independent-recovery/         本番KMSに依存しない復旧用
```

これは配置名の提案であり、暗号化済みを意味するフォルダ名ではない。`pgdata`の全内容がTDEで暗号化済みとは扱わない。プロジェクトのZIPや`docker save`へ、runtime token・OpenBao初期root token・復旧秘密鍵を含めない。

### 17.3 Windows↔Linuxの受け渡し

経路Bのtoken渡しは、許可された起動Helperから限定された受信処理へ、認証付きIPC等で行う。ファイルに永続保存してからWSLへコピーするだけの実装を、最終版にしない。パスワード付きHTTP endpointを無認証でlocalhost公開するような迂回も避ける。

どのIPCを採用するかは既存コード／起動方式を確認して確定する。候補比較では、秘密の永続化がないこと、相手の識別、プロセス停止時の破棄、標準出力の記録、Windows/WSLの再起動順、権限の差を確認する。証明できない部分はG04/G07未達として残す。

### 17.4 デプロイ時の境界

P0/P1では外部ポートを開放しない。開発APIのlocalhost限定もアプリ認証を省く理由にしない。PostgreSQLとOpenBaoを一般利用者へ直接公開しない。WSLネットワークモードやWindows firewallは実環境確認後に固定する。ファイルダウンロードは任意URLをサーバーに取得させる形にせず、Slackの許可されたURL、redirect先、Authorization headerの転送範囲を検証する。

## 18. 運用・更新・監視

### 18.1 版を固定する

v1.0にはOpenBao 2.6.xと開発版の参照があるが、本番版は未選定である。sealの提供形態も採用する固定リリースで再確認する。開発版文書の機能を現行バイナリの機能として扱わない。選定版のOpenBao本体・sealプラグイン・Percona PG・pg_tde・検索拡張・AWS helper・ライブラリを記録し、署名／digestを検証する。[S02] [S21] [S37] [S38] [S41]

本番で`latest`タグを自動pullして置き換えない。新バージョンはコピー対策・鍵更新・無人再起動・復元の回帰試験後に展開する。CI/CDは希望としてあるが、実装の必要性と実行権限を明確にする。共有PCに強権限のself-hosted runnerを置く場合のリスクを別途レビューする。

### 18.2 初期監視項目

| 分類 | 見るもの | 秘密を出さない工夫 |
|---|---|---|
| 収集 | 最後のイベント、最終補完、遅延、429、未処理数 | 本文ではなくID・件数・状態 |
| DB | 生存、容量、WAL、バックアップ位置、遅いクエリ | bind値／SQL全文の無条件ログを避ける |
| OpenBao | sealed状態、認証失敗、policy拒否、鍵取得失敗 | token・鍵値を記録しない |
| TPM/証明書 | 有効期限、更新成功、署名失敗 | 公開thumbprintで追跡 |
| AWS | KMS失敗、IAM拒否、鍵Disable/削除申請、role変更 | CloudTrail等の監査を共有PC外へ |
| OS | 空き容量、メモリ、swap、再起動、時刻ずれ | ダンプ収集は機密性をレビュー |
| backup | 最終成功、サイズ異常、復元試験、offsite到達 | 「ジョブ成功」だけで完全性確認済みにしない |

メモリ・CPUの初期上限値は本番件数不明のため確定しない。空きSSD約86.6GiBの範囲では、添付と複数世代バックアップが急増し得る。受信停止に至る前の容量アラートを設け、削除する対象は組織方針で決める。

### 18.3 鍵ローテーションとbackupの順序

新しいpg_tde主鍵／添付鍵を有効化した後、その鍵を含むOpenBao snapshotが確実に保管される前に「復元できる」と判定しない。新旧の鍵ID、適用時刻、対応するDB/添付backupをmanifestに残す。古いbackupの保持期間中に旧鍵を削除しない。[S07] [S27] [S28]

CA・TPM証明書、AWS role、OpenBao token、TDE主鍵、添付鍵は別々のローテーション台帳を持つ。同じ日に全種類を同時更新せず、原因を切り分けられる手順にする。

### 18.4 実装成果の記録

`Cargo.lock`、Rust toolchain、OS／WSL、PostgreSQL／pg_tde／pgvector、OpenBao／AWS helper、モデルrevision／licenseを固定し、秘密値なしのversion manifestに記録する。P1のモック成功、D1の統合試験、R0の実データ動作を別の証跡にする。リポジトリのCIはfixture・契約・migration・認可試験から開始し、本番の常駐管理権限をCIへ渡さない。

## 19. バックアップ：通常復旧と独立復旧の二系統

### 19.1 なぜsnapshotだけでは足りないか

OpenBao snapshotは重要だが、Auto Unsealに使うKMS鍵を永久に失った場合、snapshotとrecovery sharesだけで解除できるわけではない。またpg_tde物理backupは対応するデータ暗号鍵が必要であり、外側を別方式で暗号化しただけでは内側のTDE鍵依存を消せない。[S01] [S26] [S28]

したがって次の二系統を設ける。**独立復旧系は、利用者の「復旧対策を先に入れる」という要件を具体化した本書の設計提案**である。

### 19.2 系統N：通常復旧用

```text
暗号化DBの整合したphysical backup ＋ 必要なWAL
暗号化添付 ＋ manifest
対応するOpenBao snapshot／key version情報
  ↓
共有PC外へ世代保存
  ↓
通常のAWS/OpenBao鍵を使って復元
```

Perconaが案内するWAL暗号化対応手順・復元手順を固定版で検証する。物理ファイルを稼働中に単純コピーしてbackupと呼ばない。整合したsnapshot／backup方式を使い、WALと鍵メタデータの整合を確認する。[S27] [S28]

### 19.3 系統E：KMSや元TPMを失ってもデータを再構築する独立復旧用

```text
権限を限定したbackup処理
  ├─ DBの論理export（復号された論理データ）
  ├─ 添付の復旧用ストリーム
  └─ mapping・schema・retention状態・manifest
          ↓ 平文を通常ファイルへ保存せず即時暗号化
      復旧用公開鍵で暗号化（age等を候補）
          ↓
      独立したoffsite保管

復旧時：PC外の復旧秘密鍵で解除
          ↓
      新しい鍵を持つ新規DB/OpenBaoへ再構築
```

本番PCには復旧用**公開鍵だけ**を置く。秘密鍵はPC外に保管し、その保管庫まで本番AWSアカウントやOpenBaoに依存させない。DBdumpの暗号化にはage等のストリーム暗号化ツールを候補にする。複数recipientを設定すると通常は「いずれかの秘密鍵で解除できるOR条件」であり、2-of-3のしきい値方式にはならない。[S29]

このbackupを作る処理は稼働時の平文を扱えるため、強い権限を持つ。担当者・実行ID・出力先を限定し、公開鍵の差し替えや送信先変更を監査する。stderr／圧縮の一時領域へ平文が残らないか、実際のパイプラインを試験する。

**妥協点を明示する**：この系統は復旧可能性を上げる代わりに、復旧秘密鍵を持つ人へ独立した復号権限を与える。復旧秘密鍵の漏えいは重大事故である。二人承認が必要なら鍵の保管・取り出し手順や検証済みの仕組みで実現し、単なる「二人に鍵を配る」構成を二人必須と称しない。

### 19.4 保管と削除防止

通常backupと独立復旧backupは、少なくとも原本PCと故障領域を分ける。AWSへ置くbackupだけではAWSアカウント喪失から独立しないため、独立復旧系には別の保管経路を確保する。

S3 Object Lock等の変更・削除防止は候補である。ただしCompliance mode等は後から簡単に削除できないため、Slackログの削除方針・保存期間を承認してから使う。保存したい期間と法令／組織の削除要求を先に整理する。[S30]

### 19.5 初期のRPO/RTO目標案

| 障害 | RPO案（失ってよい最大データ期間） | RTO案（復旧までの目標） |
|---|---|---|
| 通常の再起動 | durable inboxへcommit済みデータを失わない | 前提サービス回復後15分以内 |
| PC/SSD故障、通常backup利用 | 15分以内を目標。WAL／添付backup実測で確定 | 4時間以内を初期目標 |
| 本番KMS等の永久喪失、独立復旧系 | 24時間以内を初期目標 | 1営業日以内を初期目標 |

上記は**提案値であり、実測・合意済みSLAではない**。Slack側の再取得可能範囲、保存量、担当者、ネット速度を含めて確定する。単一PCでは再起動中まで受信無停止にはできない。

### 19.6 v1.1で追加する復元対象

通常／独立復旧の両方でprincipal mapping、保持policy version、削除tombstone、import出典、sync coverage、model revisionを扱う。索引は再生成可能でも、モデル・tokenizerの版と原文がなければ同じ検索状態を復元できない。復元先は初期状態で公開を止め、最新の許可と削除台帳を再適用してから公開する。最新削除状態を確認できない場合、旧本文の自動再公開をしない。

## 20. 障害別の復旧手順

### 20.1 AWSの一時障害／インターネット断

稼働中とcold startを分ける。稼働中はローカル処理の実態を監視し、鍵取得不能だからとDBを無条件再起動しない。cold startはsealed状態で再試行し、復旧後自動再開する。Slack接続も同じネット障害の影響を受けるので、バックフィル範囲と欠損を記録する。

### 20.2 KMS鍵の誤Disable／削除予約

runtime roleに禁止操作を付けず、管理roleにも必要時だけ権限を与える。削除予約・Disable・policy変更の通知は共有PC外の複数担当者へ送る。KMS削除待機は最大30日を設計値とするが、**PendingDeletionに入った時点で暗号処理に使えなくなる**。30日間そのまま通常運用できるわけではない。[S25]

誤操作時は許可された管理者が削除を取り消し、状態を確認し、必要に応じてenableして認証・復号を試す。鍵ポリシーの誤設定、請求／アカウント問題、担当者MFA喪失も別原因として切り分ける。

### 20.3 リージョン障害とMulti-Region Key

同じ鍵素材を持つKMS replicaを別リージョンに持つ案を採る。ただし、region endpoint、key ARN、policy、grant、Roles Anywhereの構成、CA情報はリージョンごとに準備・検証が必要である。**MR keyを作ればOpenBaoが自動的に別リージョンへ切り替わる、とはしない。**[S23] [S24]

さらにOpenBaoのseal wrapperが保存済みciphertextに元のkey ARN等をどう保持するかを確認する。**主リージョンに到達できない条件で、実際のOpenBao snapshotがreplica側の設定で復元できること**を試験する。単に同じ鍵素材で一般のKMS暗号文を復号できた、では統合の証明にならない。通らなければ別のDR案を選び、この項目を「実装済みの耐障害性」に数えない。

### 20.4 PC／TPM／証明書の喪失

新しいPCで新しいTPM鍵を生成し、組織のCAが新証明書を発行し、Roles Anywhereの承認を行う。AWS/OpenBaoへ到達できる状態を回復した後、通常backupを復元する。旧TPM鍵をexportして復元する手順は存在しない前提で設計する。

本人確認・CA管理・OpenBao管理に使う資格情報が壊れたPCにしかない、という循環を避ける。旧機械のCA証明書やOpenBao認証は失効させる。新機械の登録が終わるまで旧証明書の有効性を残す運用が必要な場合、期間と担当者を明示する。

### 20.5 AWS KMSの永久喪失／AWSアカウント全体の喪失

recovery sharesで代替できると考えない。系統Eの独立復旧backupを、PC外の復旧秘密鍵で解除し、新しい鍵・DB・OpenBao構成へ論理データを復元する。旧KMS依存の暗号化物理backupだけではこの手順を満たさない。[S01] [S28]

復元時は最新の削除／閲覧権限方針を再適用し、取り込み済みの旧データを全員へ公開しない。検索索引は再構築可能なものとして扱い、公開前に権限試験と件数照合を行う。

### 20.6 復旧用秘密鍵・管理者の喪失

復旧秘密鍵を一人の端末だけに保管しない。組織が承認する別保管場所と引継ぎ責任者を設け、秘密をこの設計書やGitへ書かない。保管場所・取り出し条件・担当者・最終試験日を秘密値なしの台帳へ記録する。

いかなる事故でも復旧を保証する、とは約束しない。想定した障害と復旧条件を文書化し、定期試験で確認することでリスクを減らす。

## 21. 本番化までの検証ゲート

以下の未検証事項を飛ばして「TPMがあるので安全」と判定しない。試験データは特徴的なダミー本文・添付を用い、証明書／token／復旧秘密鍵を試験記録に貼らない。

| ID | 試験 | 合格条件 | 現在の状態 |
|---|---|---|---|
| G01 | TPM生成・通常export拒否 | Platform Crypto Provider、非exportable、通常PFX export拒否 | **実機確認済み（テスト鍵のみ）** |
| G02 | 本番サービスIDとWindows鍵 | ログインなしで対象helperが署名でき、不要な一般経路からは使用を制限。ストア制約を解消 | 未検証 |
| G03 | TPM→Roles Anywhere→KMS→OpenBao | static AWS secretなし、正しいIAM最小権限でcold startが成功 | 未検証 |
| G04 | TPM→OpenBao→token→pg_tde | 認証、期限、更新、失効、atomic置換、DB再読込み、OS境界が動作 | 未検証 |
| G05 | 暗号化漏れ | tables/index/WALだけでなく統計、temp、raw JSON、添付、ログ、旧backupを検査 | 未検証 |
| G06 | 検索と認可 | 通常／意味検索、日本語短語、件数、snippet、添付、threadで越権なし | 未検証 |
| G07 | 無人起動 | Windowsログイン画面のまま、ネット回復後に全処理が自動再開 | 未検証 |
| G08 | 通常のbackup復元 | snapshot・DB・WAL・添付・旧鍵の整合が取れる | 未検証 |
| G09 | KMS喪失から独立復旧 | 本番KMS・旧TPM・OpenBaoなしで系統Eから再構築できる | 未検証 |
| G10 | MR切替 | 主リージョン不通で実OpenBao保存物を別リージョンで解除可能 | 未検証 |
| G11 | コピー攻撃の試験 | 正常な保存物コピー＋公開設定では別PCから復号できない。失敗理由が鍵不足である | 未検証 |
| G12 | 可用性と更新 | 証明書更新、通信断、容量不足、再接続、版更新、ロールバックを検証 | 未検証 |
| G13 | Slack取得能力と承認 | allowlist、token種別、scope、history/replies/files/membershipを実確認。内容はログへ出さない | 未検証 |
| G14 | 取り込み整合性 | 再送、順序逆転、historyとの競合、invalid_cursor、クラッシュ、欠損記録を試験 | 未検証 |
| G15 | 初期ベクトル検索 | 実モデル、pg_tde併用、版更新、認可、exact／必要ならANN、再構築、負荷 | 未検証 |
| G16 | 保持・削除・復元 | raw／本文／添付／vector／backupからの復元までpolicy適用。復活なし | 未検証 |
| G17 | Web公開の認証・入力防御 | session失効、認可cache、直接添付、XSS、SSRF、CSRF、request制限 | 未検証 |
| G18 | 想定規模と業務影響 | 登録数と同時数を区別し、実容量・p95・CPU/RAM・受信遅延を記録 | 未検証 |

### 21.1 コピー試験を正しく行う

暗号化DBを不整合にコピーして起動失敗しただけでは、暗号化の効果を証明できない。公式の整合したbackupから復元し、**正しい鍵があれば復元でき、鍵を与えない対照環境では復元できない**ことを確認する。

コピー範囲を三段階で定義する。

- **F1：通常永続データ＋公開設定**。主要な受入対象。DB、OpenBao保存物、アプリ、公開証明書、構成情報。
- **F2：F1＋有効なruntime token**。コピーできたtokenによるアクセス可能性と被害を評価する。安全だと決めつけない。
- **F3：元PCの管理者操作／メモリ／同一機械のTPM利用**。残余リスクの確認対象であり、完全防御の受入条件にはしない。

F1でもカタログやtempから一部の本文が見つかった場合は未合格である。一方、単純な文字列検索で見つからなかった事実だけでは暗号学的保証にはならない。製品仕様、生成される保存物の全列挙、鍵を使わない復元試験を組み合わせる。

### 21.2 試験証跡のテンプレート

```text
test_id:
build_versions_and_digests:
host_and_runtime_identity:
dataset_id:        # ダミーデータを識別。秘密なし
preconditions:
steps:
expected_result:
actual_result:
evidence_paths:    # 秘密値を除去したログ／スクリーンショット
pass_or_fail:
remaining_risks:
reviewer_and_date:
```

### 21.3 開発／投入／公開のゲート

| 段階 | 進められること | 進む条件 |
|---|---|---|
| D0 | 合成fixture、Rust基盤、契約・冪等性・認可、fake providerのテスト | P0で対象repoを確認。秘密なし、実データなし、公開なし |
| D1 | 本番相当構成を合成データで試験、組織承認済みテスト用Slackの接続検証 | 使うテストtoken・資源の承認。実会社ログを持ち込まない |
| R0 | 許可された少数channelの実データを非公開状態で継続保存 | Q07/Q08/Q09/Q10/Q17の必要範囲を確定、G02/G03/G04/G05/G08/G09/G11/G13合格、G14/G16の投入必須ケース合格 |
| R1 | 対象メンバーへ認可付きWeb/APIを提供 | R0に加えQ13/Q18を確定、G06/G07/G12/G14/G15/G16/G17/G18合格。MR構成を本番要件に残す限りG10も必須 |

MR切替の不成立や固定版互換性の失敗を、勝手に「今回は不要」として消さない。該当要件を変える場合は理由・代替復旧・承認をADRと台帳に記録する。基盤の初期受入に実モデルの意味検索を含める。鍵統合が未完でもD0のコード作成は続けてよい。

## 22. 実装フェーズと他のAIエージェントへの作業指示

詳細は[実装計画](SlackLogger_Implementation_Plan.md)を参照する。UI／チャットOSS選定を開始条件にしない。旧Phase 0〜5は以下のP0〜P5へ置き換える。

| フェーズ | 内容 | 完了の判断 |
|---|---|---|
| P0 | 既存repo・実行環境・秘密なし設定を確認 | 現状記録、変更差分、対象dir、未決台帳を作成 |
| P1 | 合成データで取得→保存→認可APIの最小縦断実装 | fixture再取り込み、thread親後着、越権拒否、jobs再開の自動試験 |
| P2 | Slack取得能力検証と暗号化／鍵管理の並行検証 | G02〜G05/G08/G09/G11/G13を合成環境で進め、R0条件を満たす |
| P3 | 限定channelで収集・補完・添付・通常／意味検索 | 実モデル・冪等・編集／削除・coverage・認可付き検索 |
| P4 | 無人起動・復元・失効・更新・負荷の受入 | G07/G10/G12/G14〜G18とR1条件 |
| P5 | 取得基盤を維持しながらUI／チャット選定を再開 | 明示的な次の意思決定。P0〜P4の必須前提ではない |

**最初の実装チャットの目標はP0＋P1の最小sliceであり、全体本番化ではない。** サーバー接続や承認がなければ合成fixtureとfake providerでコード・テストを作る。一般的な質問を並べて全作業を止めない。一方、未許可のSlack接続・AWS作成・本番DB変更は行わない。

### 実装エージェントへの禁止事項

1. UI製品の再比較やZulip/Mattermostのforkを、現在のタスクへ戻さない。
2. pgvectorを後続機能へ降格させない。ただしfake embeddingと実モデルの受入を区別する。
3. Agent、専用Windowsログイン、全クラウド移行、別のベクトルDB、大型基盤を理由なく追加しない。
4. `latest`の無条件利用、TLS検証無効、秘密鍵export、TPM clear、本番DB初期化、平文fallbackで問題を迂回しない。
5. 共有PCの管理者を完全防御できないことを理由にF1コピー対策を捨てず、逆にTPM／tmpfs／短命tokenを完全防御と称しない。
6. 本番token・本文・鍵・復旧秘密をGit、設計、チャット、テストログへ貼らない。
7. 実機未検証、モック成功、未実装を混同しない。完了時は変更ファイル・実行した試験・未実施試験・次の作業を記録する。

## 23. 過去の説明から明確化・修正した点

| 以前の表現／受け取られ方 | 本書での扱い |
|---|---|
| SQLCipher／専用Windowsユーザーが必須 | 最初の別案。現在はPostgreSQLと新規人間用ユーザー不要を維持 |
| 手動Unsealが最も強いので採用 | 無人再起動要件によりAuto Unsealへ変更。手動shares常時入力は不採用 |
| Agentが自動解除してくれる | Auto-AuthとAuto Unsealは別。Agentは任意 |
| OpenBaoが開けばPGも自動認証できる | 経路Bが必要。AWSの一時資格情報とは別 |
| AWSへは再起動の瞬間しかアクセスしない | 通常SQLの都度ではないが、鍵操作・復元・版に依存する健全性確認も考慮 |
| TPM秘密鍵が非exportableなら構成全体がコピー不能 | 認証後のAWS/Bao token、取得済み主鍵、統計やdumpは別問題 |
| 同じPCの金庫は意味がない | コピー可能な解除情報を同梱するのが問題。TPMとの組合せには意味がある |
| TPM秘密鍵は一切ファイルが存在しない | 保護されたblob等が保存され得る。一般的な秘密鍵exportが拒否された事実で表現 |
| service SID＋LocalMachine指定で公式AWS helperへ直結 | CurrentUserストア対応と実行IDの整合を検証する必要がある |
| tmpfsならtokenは絶対ディスクに残らない | swap・WSL・hostのpagefile／hibernation／dumpも確認 |
| pg_tdeですべての保存物が暗号化 | システムカタログ・統計・temp・DB外ファイルに対象外がある |
| MR KMSなら自動でリージョン切替できる | policy/endpoint/ARN/実ciphertextとwrapperを含む統合試験が必要 |
| Recovery sharesとsnapshotがあればKMS喪失から復元できる | できない場合がある。独立復旧用の論理データbackupを別に用意 |
| 外部KMSを置けば元PCの管理者からも秘密を隠せる | 稼働中の正規復号経路を操作されるリスクは残る |


| v1.0／直近会話の表現 | v1.1での扱い |
|---|---|
| pgvectorは将来追加、Mattermostと同じ未定候補 | pgvectorは初期採用。UI／チャット製品だけ保留 |
| バックエンドを全て作った後にSlack取得 | 最小取得・保存・APIを早期に縦断検証 |
| Zulip改造を第一候補として進める | 採用を撤回して保留。独立アーカイブAPIから先行 |
| 一つの共通DBで後からどのチャット製品でもそのまま動く | 既存製品の専用DBは別。将来は公開APIで連携 |
| source=localとPOSTを追加すればチャットが簡単に完成 | 信頼性・未読・配送等は別の基盤課題。今は実装対象外 |
| 永続cursorを保存すれば常にそこから再開できる | cursor失効を前提に時間窓・確定区間で再走査 |
| raw原本は絶対に消さず永久保存 | 承認した保持／削除方針をrawにも適用 |
| systemdを有効化すればWindowsログインなし起動も完成 | Windows→WSL起動・サービスID・TPM・再接続を別に実証 |
| 自作なら自動的にセキュリティ保守が楽 | 認証・認可・依存更新・復元試験の責任は自分たちに残る |

## 24. 未決事項の台帳

Q01〜Q12を継承し、更新・追加した。詳細な担当種別、暫定方針、解消方法、作業への影響は[検証台帳](SlackLogger_Decisions_and_Validation.md)を参照する。技術案を黙って合意へ格上げしない。

| ID | 未決事項 | 期限／判断材料 |
|---|---|---|
| Q01 | 現行repo・既存実装・接続可能環境 | P0。ファイルとREADMEを実読。新実装のRust方針は合意済み |
| Q02 | OpenBaoはWindows配置P1で進める（2026-09-30決定）。TPM補助境界は未実証 | D1。G02/G03/G04/G07、OS境界と実行ID |
| Q03 | WSL distro・サービス監督・無人起動 | D1→R1。WSL採用自体は再選定しない |
| Q04 | PG／pg_tde／pgvector／OpenBao等の固定版 | 最初の統合試験前。署名・digest・同時互換性 |
| Q05 | TDE対象外、swap、dump等の最終対策 | R0前。G05/G11 |
| Q06 | 完成版UI／チャット基盤 | **保留**。P5で再開、P0〜P4を止めない |
| Q07 | Slackのallowlist・token・scope・承認 | 実接続前。約200人＝全workspace取得許可ではない |
| Q08 | raw／編集・削除／添付／backupのretention | 実データの継続保存前。組織が決定 |
| Q09 | AWS所有者・CA・予算・有料資源の承認 | 資源作成前。runtimeはTPM由来短期資格情報 |
| Q10 | 復旧秘密の保管責任者と取出し条件 | R0前。KMSに依存しない復元試験 |
| Q11 | 容量・同時数・RPO/RTO・CPU/RAM予算 | R0前の容量目安、R1前の測定／受入 |
| Q12 | MR KMSの実切替方法 | R1前。G10。未実証の冗長化を保証しない |
| Q13 | 個人認証／IdP／Slackとの対応／権限失効 | R1前。実装のAuthContext境界はP1から作る |
| Q14 | WSL内の配置方式：native packages／containers | D1前。Docker Desktopを必須にしない |
| Q15 | 埋め込みモデル・revision・次元・実行方法 | P1で交換境界、P3完了前に実モデルとG15 |
| Q16 | 日本語検索：pg_trgm／pg_bigm／FTS | P3完了前。短語・記号・権限・負荷で比較 |
| Q17 | 添付／raw暗号形式・一時領域・復元 | R0前。既存ライブラリの認証付き形式を試験 |
| Q18 | 一般Web公開範囲、TLS、IdP接続、管理経路 | R1前。200人にTailscale必須とはまだ決めない |
| Q19 | 旧SlackLogger出力の形式・権利・保存期間 | 旧実データimport前。新着取得の実装は待たない |
| Q20 | 継続運用の担当・通知先・アップデート承認 | R1前。引継ぎ／退職時対応も含める |
| Q21 | API初期上限・公開する検索modeの範囲 | P1は提案値で試験、P3/R1で固定。literalとsemanticは初期必須 |

## 25. 用語集

| 用語 | この文書での意味 |
|---|---|
| TDE | DBが内部で平文処理しつつ対象の保存データを暗号化する仕組み |
| Blind Index | 暗号化本文とは別に検索用の秘密鍵付き索引を作る方式。今回の本文検索の第一候補ではない |
| OpenBao | 鍵・token等の管理、認証、認可を行う秘密情報管理サービス |
| Seal / Unseal | OpenBaoが保存秘密を扱えない／扱える状態へ切り替わること |
| Auto Unseal | KMS等を用いてOpenBao自身を人手なしに解除すること |
| Auto-Auth | 既に利用可能なOpenBaoへアプリが自動ログインしtokenを得ること |
| TPM / CNG | 機械にひも付く秘密鍵保護と、Windowsからの暗号操作の仕組み |
| IAM Roles Anywhere | AWS外の機械がX.509証明書で一時AWS資格情報を得る仕組み |
| Bearer Token | それを提示できる相手が権限を利用できる資格情報。発行元のTPMとは別に保護が必要 |
| Principal key / DEK | 内部のデータ鍵を保護する主鍵／実際のデータ暗号化鍵 |
| RPO / RTO | 失ってよいデータ期間の目標／復旧までにかけられる時間の目標 |
| Fail closed | 認証や鍵が使えないときに、無認証・平文で代用せず拒否／待機すること |
| ADR | 技術選定の理由と棄却案を残す意思決定記録 |
| 検証ゲート | 実証に成功するまで本番化を進めない条件 |


| 追加用語 | この文書での意味 |
|---|---|
| 縦断slice | 取得から保存・API・検索までを小さな対象で通す実装 |
| principal | アーカイブへログインする主体。Slackの投稿者IDとは区別 |
| durable inbox | ACK前に受信を耐久保存し、後で正規化・再試行する領域 |
| coverage | 取得済み区間、欠損、取得不能理由を記録する情報 |
| tombstone | 削除の記録。D0では、古いデータの再取り込みで復活しないためにも使う |
| fake provider | 合成試験用の代替部品。本番能力の証明ではない |
| exact／ANN | 厳密な近傍検索／近似近傍検索。ベクトル検索の有無とは別 |

## 26. 資料・出典・文書の保守

### 26.1 会話・添付の出典

**U0**：本会話（2026年9月20日）の利用者要件およびPowerShell出力。TPM、証明書のPFX export拒否、Windows/WSL/CPU/ストレージ確認を含む。秘密情報や復旧秘密鍵は含めない。

**U1**：利用者添付「貼り付けたテキスト（1）.txt」。資料の冒頭6–15行に当初構成、78–94行に検索と二重保存の論点、184–246行にチームでの検討、433–490行に共有ユーザー・管理者権限の議論がある。プレーンテキストのためページ番号はない。その後のU0で、新規人間用ユーザー不要・AWS Auto Unseal等へ方針が具体化した。

以下のS01〜S41はv1.0の参照一覧を継承したもの。v1.1では特にS02/S03/S06/S08/S11/S31/S33/S35と追加S42〜S45を再確認した。**全41件を今回再検証したとは主張しない。** 参照日：2026年9月20日。Web版のためページ番号はなく、文書タイトル・章／機能名で参照する。バージョンが変わる仕様は実装時に固定版で再確認する。

### 26.2 公式仕様の参照一覧

| ID | 公式資料 | 確認した内容 |
|---|---|---|
| S01 | [OpenBao — Seal/Unseal](https://openbao.org/docs/concepts/seal/) | 自動解除、鍵階層、Recovery Keyの限界。2.6.x文書。 |
| S02 | [OpenBao — AWS KMS seal](https://openbao.org/docs/configuration/seal/awskms/) | AWS SDKの認証、必要なKMS権限、バージョンによるプラグイン化。 |
| S03 | [AWS — IAM Roles Anywhere credential helper](https://docs.aws.amazon.com/rolesanywhere/latest/userguide/credential-helper.html) | Windows CNG/証明書ストア、credential-process、serve、短期資格情報。 |
| S04 | [AWS — Process credential provider](https://docs.aws.amazon.com/sdkref/latest/guide/feature-process-credentials.html) | credential_processのJSON受け渡しとSDKによる資格情報取得。 |
| S05 | [AWS — IAM Roles Anywhere trust model](https://docs.aws.amazon.com/rolesanywhere/latest/userguide/trust-model.html) | CA、証明書、Trust Anchor、IAMロールの信頼制約。 |
| S06 | [Percona — Using OpenBao as a key provider](https://docs.percona.com/pg-tde/global-key-provider-configuration/openbao.html) | pg_tdeのOpenBao連携とsecret_token_path。 |
| S07 | [Percona — Key and provider management](https://docs.percona.com/pg-tde/architecture/key-provider-management.html) | 主鍵・内部鍵、キャッシュ、ローテーション、旧鍵とバックアップ。 |
| S08 | [Percona — Limitations of pg_tde](https://docs.percona.com/pg-tde/index/tde-limitations.html) | 固定版で再確認すべきシステムカタログ・統計・一時ファイルの対象外。v1.1で開いた本文は2.2.1表記。 |
| S09 | [Percona — Encrypted data scope](https://docs.percona.com/pg-tde/index/tde-encrypts.html) | テーブル・索引・WAL等の保護範囲。 |
| S10 | [PostgreSQL 18 — pg_statistic (§52.51)](https://www.postgresql.org/docs/18/catalog-pg-statistic.html) | 統計情報に元の列の値が含まれ得る。 |
| S11 | [PostgreSQL 18 — Row Security Policies (§5.9)](https://www.postgresql.org/docs/18/ddl-rowsecurity.html) | RLS、default deny、superuser/BYPASSRLS/所有者の扱い。 |
| S12 | [PostgreSQL 18 — pg_trgm (F.35)](https://www.postgresql.org/docs/18/pgtrgm.html) | 部分一致検索、GIN/GiST、短い検索語での制限。 |
| S13 | [pg_bigm — Documentation](https://pgbigm.github.io/pg_bigm/pg_bigm_en.html) | 2-gramとLIKE検索。古い比較表を現在のpg_trgm一般論に転用しない。 |
| S14 | [OpenBao — Auto-Auth](https://openbao.org/docs/agent-and-proxy/autoauth/) | Agent/Proxyの自動認証・更新の担当範囲。 |
| S15 | [OpenBao — Auto-Auth cert method](https://openbao.org/docs/agent-and-proxy/autoauth/methods/cert/) | 標準のcert設定は証明書・秘密鍵のファイルパスを取る。 |
| S16 | [OpenBao — Login MFA](https://openbao.org/docs/auth/login-mfa/) | 人間向けMFA。適用・レート制限は実際のバージョンで確認。 |
| S17 | [OpenBao — Security model](https://openbao.org/docs/internals/security/) | クライアント資格情報、実行環境の侵害と保護の限界。 |
| S18 | [Microsoft — How Windows uses the TPM](https://learn.microsoft.com/en-us/windows/security/hardware-security/tpm/how-windows-uses-the-tpm) | TPM鍵の生成・利用、持ち出しに対する保護。 |
| S19 | [Microsoft — SERVICE_SID_INFO](https://learn.microsoft.com/en-us/windows/win32/api/winsvc/ns-winsvc-service_sid_info) | サービスSIDによるアクセス制御。 |
| S20 | [Microsoft — Advanced settings configuration in WSL](https://learn.microsoft.com/en-us/windows/wsl/wsl-config) | WSLのメモリ・swap・起動関連設定。 |
| S21 | [OpenBao — Installing OpenBao](https://openbao.org/docs/install/) | Windowsバイナリ、署名検証、Windowsページファイル暗号化の注意。 |
| S22 | [Docker — tmpfs mounts](https://docs.docker.com/engine/storage/tmpfs/) | tmpfsのswapへの書き出し、コンテナ間共有の制限。 |
| S23 | [AWS — Multi-Region keys](https://docs.aws.amazon.com/kms/latest/developerguide/multi-region-keys-overview.html) | 鍵素材の共有、リージョンごとの管理、自動フェイルオーバーとの違い。 |
| S24 | [AWS — Control access to multi-Region keys](https://docs.aws.amazon.com/kms/latest/developerguide/multi-region-keys-auth.html) | リージョンごとの鍵ポリシー・権限管理。 |
| S25 | [AWS — Delete an AWS KMS key](https://docs.aws.amazon.com/kms/latest/developerguide/deleting-keys.html) | 7〜30日の削除猶予、PendingDeletionと不可逆な鍵消失。 |
| S26 | [OpenBao — operator raft](https://openbao.org/docs/commands/operator/raft/) | Integrated Storageのスナップショット保存・復元。 |
| S27 | [Percona — Backup with WAL encryption enabled](https://docs.percona.com/pg-tde/how-to/backup-wal-enabled.html) | 暗号化WALを含むバックアップ手順。 |
| S28 | [Percona — Restore an encrypted pg_tde backup](https://docs.percona.com/pg-tde/how-to/restore-backups.html) | TDE物理バックアップの復元要件。 |
| S29 | [age — Official project](https://github.com/FiloSottile/age) | 公開鍵宛てのストリーム暗号化、複数recipientはOR条件。 |
| S30 | [AWS — S3 Object Lock](https://docs.aws.amazon.com/AmazonS3/latest/userguide/object-lock.html) | バージョニング、Governance/Complianceの違い。 |
| S31 | [Slack — Using Socket Mode](https://docs.slack.dev/apis/events-api/using-socket-mode/) | 公開HTTP受信口を持たないイベント取得、切断・再接続・ACK。 |
| S32 | [Slack — Events API](https://docs.slack.dev/apis/events-api/) | イベント、可視範囲、再送を考慮した受信。 |
| S33 | [Slack — Web API rate limits](https://docs.slack.dev/apis/web-api/rate-limits/) | アプリ区分別制限、429とRetry-After。 |
| S34 | [Slack — conversations.history](https://docs.slack.dev/reference/methods/conversations.history/) | 履歴取得、token/scope/会話へのアクセス範囲、ページング。 |
| S35 | [Slack — conversations.replies](https://docs.slack.dev/reference/methods/conversations.replies/) | スレッド取得とアプリ区分別制限。実トークンで権限検証する。 |
| S36 | [Slack — users.conversations](https://docs.slack.dev/reference/methods/users.conversations/) | メンバーシップ情報の取得可能範囲。 |
| S37 | [OpenBao — seal stanza (2.6.x)](https://openbao.org/docs/configuration/seal/) | Auto Unseal機構、2.7でのプラグイン移行の予告。 |
| S38 | [OpenBao — seal stanza (Development)](https://openbao.org/docs/next/configuration/seal/) | 定期seal health checkの記載。開発版であり本番固定仕様としては扱わない。 |
| S39 | [OpenBao — Authentication](https://openbao.org/docs/concepts/auth/) | 認証とポリシー付きトークンの関係。 |
| S40 | [Slack — Tokens](https://docs.slack.dev/authentication/tokens) | Bot/User/App-levelトークンの違い。 |
| S41 | [Percona — pg_tde project documentation](https://docs.percona.com/pg-tde/) | Percona版PostgreSQLを要するTDE。公式配布・互換性を確認する入口。 |
| S42 | [Microsoft — Working across file systems](https://learn.microsoft.com/en-us/windows/wsl/filesystems) | WSL内で動く処理のデータをLinux filesystemへ配置する推奨。 |
| S43 | [Microsoft — Use systemd with WSL](https://learn.microsoft.com/en-us/windows/wsl/systemd) | WSL内のサービス監督。Windowsログイン前の起動保証とは別。 |
| S44 | [pgvector — Official README](https://github.com/pgvector/pgvector) | exact／ANN、filter下の候補減少、モデル次元と索引。 |
| S45 | [Slack — Pagination](https://docs.slack.dev/apis/web-api/pagination/) | cursorの期限とinvalid_cursor、ページ終端の扱い。 |

### 26.3 更新規則

要件・配置・鍵管理・backup方式を変更したら、該当ADRと検証ゲート、本書・分冊・HTMLを同時に更新する。HTMLはv1.1のMarkdown正本から再生成する読み取り用表示であり、旧7画面の図を未更新のまま同梱しない。版番号・変更日・確認済み／未確認の区別を維持する。実証結果のない項目を緑の「完了」にしない。

[S01]: https://openbao.org/docs/concepts/seal/ "OpenBao — Seal/Unseal"
[S02]: https://openbao.org/docs/configuration/seal/awskms/ "OpenBao — AWS KMS seal"
[S03]: https://docs.aws.amazon.com/rolesanywhere/latest/userguide/credential-helper.html "AWS — IAM Roles Anywhere credential helper"
[S04]: https://docs.aws.amazon.com/sdkref/latest/guide/feature-process-credentials.html "AWS — Process credential provider"
[S05]: https://docs.aws.amazon.com/rolesanywhere/latest/userguide/trust-model.html "AWS — IAM Roles Anywhere trust model"
[S06]: https://docs.percona.com/pg-tde/global-key-provider-configuration/openbao.html "Percona — Using OpenBao as a key provider"
[S07]: https://docs.percona.com/pg-tde/architecture/key-provider-management.html "Percona — Key and provider management"
[S08]: https://docs.percona.com/pg-tde/index/tde-limitations.html "Percona — Limitations of pg_tde"
[S09]: https://docs.percona.com/pg-tde/index/tde-encrypts.html "Percona — Encrypted data scope"
[S10]: https://www.postgresql.org/docs/18/catalog-pg-statistic.html "PostgreSQL 18 — pg_statistic (§52.51)"
[S11]: https://www.postgresql.org/docs/18/ddl-rowsecurity.html "PostgreSQL 18 — Row Security Policies (§5.9)"
[S12]: https://www.postgresql.org/docs/18/pgtrgm.html "PostgreSQL 18 — pg_trgm (F.35)"
[S13]: https://pgbigm.github.io/pg_bigm/pg_bigm_en.html "pg_bigm — Documentation"
[S14]: https://openbao.org/docs/agent-and-proxy/autoauth/ "OpenBao — Auto-Auth"
[S15]: https://openbao.org/docs/agent-and-proxy/autoauth/methods/cert/ "OpenBao — Auto-Auth cert method"
[S16]: https://openbao.org/docs/auth/login-mfa/ "OpenBao — Login MFA"
[S17]: https://openbao.org/docs/internals/security/ "OpenBao — Security model"
[S18]: https://learn.microsoft.com/en-us/windows/security/hardware-security/tpm/how-windows-uses-the-tpm "Microsoft — How Windows uses the TPM"
[S19]: https://learn.microsoft.com/en-us/windows/win32/api/winsvc/ns-winsvc-service_sid_info "Microsoft — SERVICE_SID_INFO"
[S20]: https://learn.microsoft.com/en-us/windows/wsl/wsl-config "Microsoft — Advanced settings configuration in WSL"
[S21]: https://openbao.org/docs/install/ "OpenBao — Installing OpenBao"
[S22]: https://docs.docker.com/engine/storage/tmpfs/ "Docker — tmpfs mounts"
[S23]: https://docs.aws.amazon.com/kms/latest/developerguide/multi-region-keys-overview.html "AWS — Multi-Region keys"
[S24]: https://docs.aws.amazon.com/kms/latest/developerguide/multi-region-keys-auth.html "AWS — Control access to multi-Region keys"
[S25]: https://docs.aws.amazon.com/kms/latest/developerguide/deleting-keys.html "AWS — Delete an AWS KMS key"
[S26]: https://openbao.org/docs/commands/operator/raft/ "OpenBao — operator raft"
[S27]: https://docs.percona.com/pg-tde/how-to/backup-wal-enabled.html "Percona — Backup with WAL encryption enabled"
[S28]: https://docs.percona.com/pg-tde/how-to/restore-backups.html "Percona — Restore an encrypted pg_tde backup"
[S29]: https://github.com/FiloSottile/age "age — Official project"
[S30]: https://docs.aws.amazon.com/AmazonS3/latest/userguide/object-lock.html "AWS — S3 Object Lock"
[S31]: https://docs.slack.dev/apis/events-api/using-socket-mode/ "Slack — Using Socket Mode"
[S32]: https://docs.slack.dev/apis/events-api/ "Slack — Events API"
[S33]: https://docs.slack.dev/apis/web-api/rate-limits/ "Slack — Web API rate limits"
[S34]: https://docs.slack.dev/reference/methods/conversations.history/ "Slack — conversations.history"
[S35]: https://docs.slack.dev/reference/methods/conversations.replies/ "Slack — conversations.replies"
[S36]: https://docs.slack.dev/reference/methods/users.conversations/ "Slack — users.conversations"
[S37]: https://openbao.org/docs/configuration/seal/ "OpenBao — seal stanza (2.6.x)"
[S38]: https://openbao.org/docs/next/configuration/seal/ "OpenBao — seal stanza (Development)"
[S39]: https://openbao.org/docs/concepts/auth/ "OpenBao — Authentication"
[S40]: https://docs.slack.dev/authentication/tokens "Slack — Tokens"
[S41]: https://docs.percona.com/pg-tde/ "Percona — pg_tde project documentation"

[S42]: https://learn.microsoft.com/en-us/windows/wsl/filesystems "Microsoft — Working across file systems"
[S43]: https://learn.microsoft.com/en-us/windows/wsl/systemd "Microsoft — Use systemd with WSL"
[S44]: https://github.com/pgvector/pgvector "pgvector — Official README"
[S45]: https://docs.slack.dev/apis/web-api/pagination/ "Slack — Pagination"
