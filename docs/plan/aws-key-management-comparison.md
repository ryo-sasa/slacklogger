# AWS鍵管理方式の比較：KMSとParameter Store

> **状態**：未導入の検討資料。本番（07PC）は AWS を使っておらず、OpenBao の自動 unseal も導入していない。06PC の片付けの後に、改めて判断する。

確認日：2026-09-30

## 1. 結論と資料の位置づけ

| 比較 | A：KMS Auto Unseal | B：Parameter Store＋static seal |
|---|---|---|
| 鍵管理のAWS固定費 | **1 USD/鍵/月〜** | **0 USD/月**（Standard＋AWS管理鍵） |
| 対象KMS操作が月間無料枠内の月額 | **1 USD〜** | **0 USD** |
| 無料枠を使わない場合 | 固定費＋KMS操作料金 | KMS操作料金 |
| 最上位の鍵の扱い | KMS鍵そのものはPCへ取り出さない | 長期のstatic解除鍵をPCへ取得する |
| AWS連携 | OpenBaoの既存AWS KMS sealを使用 | 鍵取得・安全な受け渡しの起動用プログラムを追加 |
| 現在の位置づけ | 詳細設計v1.1の採用方針。統合動作は未検証 | **費用削減の比較候補。未採用・未実装・未検証** |

**Bも内部ではKMSを使う。違いは、OpenBaoがcustomer managed KMS keyを直接利用するか、Parameter StoreがAWS管理鍵`aws/ssm`で保護したstatic解除鍵をPCへ返すかである。**

本資料は比較・意思決定用であり、[詳細設計](SlackLogger_Detailed_Design.md)の採用方針を変更するものではない。AWSアカウント、無料枠残量、請求、実際のAPI回数は未確認。AWS資源の作成・本番鍵の利用・実機変更は行っていない。

既存の[KMS費用概算](aws-cost-estimate.md)を補完する。以下の金額は鍵管理部分の概算であり、SlackLogger全体の費用上限ではない。

## 2. 共通の前提

- 共有PCのWindowsにOpenBao、WSLにPostgreSQL＋pg_tde、Collector、API、検索処理を配置する。
- AWSにはEC2、RDS、Lambdaを置かない。Parameter Store利用のためのSSM Agent、Session Manager、Run Commandも使用しない。
- Windows TPM/CNGの非exportable認証秘密鍵とIAM Roles Anywhereで短期AWS資格情報を取得する。長期AWSアクセスキーをPCへ保存しない。
- Roles Anywhereは既存の組織CAまたは別管理の外部CAを使う。AWS Private CAは使用しない。CA秘密鍵は共有PCから分離する。
- 1リージョン、Aは対称customer managed KMS keyを1本、BはStandard SecureStringパラメーターを1個使用する。BのAPIは通常スループット。
- Aの初回比較は未rotation。rotation後の増額は別表に示す。
- Slack本文、添付、DBを鍵管理のためにAWSへ移す必要はない。
- 金額はUSD・税抜。説明用の為替を1 USD＝150円とし、実際の換算・課税は請求条件による。
- 新規アカウントの期限付きクレジットを使わずに比較する。継続運用には既存アカウントまたは継続可能なPaid planを前提とし、期限付きFree planへ自動解除を依存させない。

## 3. 構成図

### A：KMS Auto Unseal

```text
共有PC：Windows                                  AWS

TPM内の認証秘密鍵
       │ 署名
       ▼
aws_signing_helper ── 証明書・署名した要求 ────► IAM Roles Anywhere
       ▲                                          │
       └──────── 短期AWS資格情報 ◄─────────────────┘
       │ OpenBaoのSDKへ受け渡し
       ▼
OpenBao：AWS KMS seal ◄── Encrypt/Decrypt等 ───► AWS KMS
       │                                      ・customer managed key
       │ 保存済み内部鍵を解除                   ・KMS鍵自体はAWS内
       │ ※KMS鍵自体を取得するのではない
       ▼
OpenBao：Unsealed
       │
       │ DB鍵の取得：経路Bの認証が別途必要
       ▼
WSL：PostgreSQL＋pg_tde
       │
       ▼
Collector / API / Slack検索
```

OpenBaoのAWS SDKが`credential_process`経由でhelperを呼び、TPM認証後の短期資格情報を使ってKMS APIを実行する設計。選定するOpenBao・sealプラグイン・SDK・helperがこの経路を利用できることは実機検証が必要。[S5][S7]

**KMS鍵そのものはPCに返らないが、解除されたOpenBao内部鍵やDB鍵は稼働中のPCのメモリに存在する。PC上の平文秘密がゼロになる方式ではない。**

### B：Parameter Store＋static seal

```text
共有PC：Windows                                  AWS

TPM内の認証秘密鍵
       │ 署名
       ▼
aws_signing_helper ── 証明書・署名した要求 ────► IAM Roles Anywhere
       ▲                                          │
       └──────── 短期AWS資格情報 ◄─────────────────┘
       │ 起動用プログラムのSDKへ受け渡し
       ▼
起動用プログラム ── GetParameter ─────────────► Parameter Store
       │             WithDecryption=true        ・Standard SecureString
       │                                        ・static解除鍵を保存
       ◄──────── static解除鍵の平文 ─────────────┤
       │             TLSで返す                  │ 暗号化／復号
       │                                        ▼
       │ OpenBao専用のプロセス環境等に注入     AWS KMS
       │                                      ・AWS管理鍵 aws/ssm
       ▼
OpenBao：static sealで自動解除 → Unsealed
       │
       │ DB鍵の取得：経路Bの認証が別途必要
       ▼
WSL：PostgreSQL＋pg_tde
       │
       ▼
Collector / API / Slack検索
```

`aws/ssm`のKMS鍵自体がPCへ返るわけではない。返るのはParameter Storeに保存した**別の長期static解除鍵**である。[S3][S4]

図の「経路B」は詳細設計の「TPM → OpenBao → pg_tde」の認証経路を指す。比較方式Bの名称とは別であり、両方式とも維持する。AWS資格情報やstatic解除鍵をDB用OpenBao tokenの代わりに渡さない。

## 4. 料金単価・固定費（無料枠を適用する前）

この節は料金体系を示す。**月間無料枠による値引きは次節で分けて示す。** 「単価が0」「有料操作だが無料枠あり」「使わないため0」を混同しない。

### 4.1 基本構成の内訳

| 項目 | A：KMS案の基本料金 | B：Parameter Store案の基本料金 | 条件・補足 |
|---|---:|---:|---|
| customer managed KMS key保管 | **1.00 USD/鍵/月** | 使用しない | Aは1本・未rotation。時間按分。リクエスト無料枠では免除されない |
| Standardパラメーター保存 | 使用しない | **0 USD/パラメーター/月** | BはSecureString。保存が元々追加料金なし |
| Parameter Store API：Standard＋通常スループット | 使用しない | **0 USD/API interaction** | 元々追加料金なし。「月○回だけ無料」ではない |
| AWS管理鍵`aws/ssm`保管 | 使用しない | **0 USD/鍵/月** | AWS管理鍵には鍵保管固定費がない |
| 対称KMSの対象暗号操作 | **0.03 USD/10,000件** | **0.03 USD/10,000件** | 通常商用リージョンの概算単価。AのEncrypt/Decrypt、Bの登録・更新時のEncrypt／復号取得時のDecrypt。無料枠は未適用 |
| IAM Roles Anywhere | **0 USD** | **0 USD** | サービス自体の追加料金なし。呼出先サービスは別料金 |
| IAM role／policy | **0 USD** | **0 USD** | IAMの追加料金なし |
| CloudTrail Event history | **0 USD** | **0 USD** | 最近90日の管理イベント履歴。長期・独立保存ではない |
| EC2／RDS／Lambda | **0 USD：不使用** | **0 USD：不使用** | サービス単価が無料という意味ではない |
| **鍵管理の固定費合計** | **1.00 USD/月** | **0 USD/月** | 上記基本構成のみ。操作料金、追加サービス、税は別 |

API interactionは、Parameter Store APIが扱う個々のパラメーター単位。1回のAPI要求で10個取得すれば10 interaction。有料の場合も「10,000件ごとの切り上げ固定課金」として計算せず、件数比例で概算する。[S2]

KMS単価も対象の従量操作について件数比例で計算する。全AWS API呼出しを一律にこの単価で数えない。導入リージョン・対象操作の単価は本番前に確認する。[S1]

### 4.2 設定を変えた場合の料金

| 追加・変更 | 料金単価／固定費 | 今回の扱い |
|---|---:|---|
| A：同一KMS鍵の最初のrotation | **＋1.00 USD/鍵/月** | 基本1 USDが2 USDになる。時間按分 |
| A：同一KMS鍵の2回目のrotation | **さらに＋1.00 USD/鍵/月** | 合計3 USD。3回目以降の追加増額なし |
| A：multi-Region replica | **別の鍵として1.00 USD/鍵/月〜** | primary＋replicaは未rotationで2 USD/月 |
| B：Advancedパラメーター保存 | **0.05 USD/個/月** | 未採用。時間按分 |
| B：AdvancedのAPI | **0.05 USD/10,000 interaction** | 通常スループットでも有料。KMS操作料金は別 |
| B：Standardの高スループットAPI | **0.05 USD/10,000 interaction** | 未採用。KMS操作料金は別 |
| B：`aws/ssm`をcustomer managed keyに変更 | **1.00 USD/鍵/月〜** | 固定費が復活。鍵ポリシーを自分で管理したい場合の選択肢 |
| B：static解除鍵を更新し、新旧鍵をStandardで別名保存 | **保存固定費は0 USD** | 登録・取得のKMS操作は増える。安全な鍵更新の実装・検証は必要 |

`aws/ssm`のAWS側rotationと、Bのstatic解除鍵の更新は別の処理。`aws/ssm`が自動rotationしても、漏えいしたstatic解除鍵が使えなくなるわけではない。AWS管理鍵の保管固定費はrotation後も0 USD。[S1][S4]

## 5. 月間無料枠・元々無料の項目・クレジットの区別

### 5.1 有料操作に適用する月間無料枠

| 対象 | 毎月の無料枠 | 集計範囲 | 超過時／対象外 |
|---|---:|---|---|
| KMSの対象操作 | **20,000件/月** | **同一AWSアカウントの全リージョン合計**。A・B・他サービスの対象KMS利用で共有 | 対称対象操作は概算0.03 USD/10,000件。非対称鍵を参照する暗号操作やGenerateDataKeyPair等は無料枠対象外 |
| customer managed KMS key保管 | **月間無料枠なし** | 鍵ごと | 月1 USD〜の固定費は残る |
| Advanced保存／有料Parameter Store API | **本比較では月間無料枠を見込まない** | パラメーター数・interaction数 | 4.2の単価で予算化 |

**KMS無料枠はBにも必要。Parameter Storeの保存・取得が元々無料でも、SecureStringのEncrypt/DecryptはKMSの従量操作である。AWS管理鍵だから操作まで無制限無料、とはならない。**

### 5.2 「月間無料枠を消費する」のではない項目

| 項目 | 無料の理由 | 制限・注意 |
|---|---|---|
| Standardパラメーター保存 | 基本料金が追加料金なし | Standardは1値4,096バイトまで。個数制限などのサービスクォータあり |
| Standard＋通常スループットのAPI | 基本料金が追加料金なし | APIレート制限あり。無料の月間回数枠ではない。高スループット有効化は有料 |
| `aws/ssm`保管 | AWS管理鍵には保管固定費なし | 操作は別。鍵ポリシー・rotation・削除などを利用者が自由に変更できない |
| Roles Anywhere／IAM | サービス自体の追加料金なし | APIクォータ等は別。CA運用や呼出先料金は残る |
| CloudTrail Event history | 最近90日の管理イベント履歴が追加料金なし | 「月90日分の無料枠」ではなく、閲覧可能な履歴期間。全種類のイベントや長期監査を賄うものではない |
| EC2／RDS／Lambda | 今回使用しない | 各サービスの無料枠を使って0にしているわけではない |

サービスクォータは、利用量・速度・サイズの上限。無料料金枠とは別であり、上限を超えれば常に自動課金で利用できるわけではない。

### 5.3 新規アカウントのクレジット

新規資格がある場合の最大200 USDの期限付きクレジットは、基本料金・月間無料枠とは別の支払相殺。資格・残高・対象サービス・有効期限が未確認なので、**本資料の月額・年額には算入しない**。[S10]

## 6. 月額・年額の計算例

### 6.1 計算式

`R`は、その方式で発生する月間の対象KMS操作数。AとBの実際の回数が同じになるとは限らない。

他用途による無料枠消費がない場合：

```text
KMS操作料 = max(0, R - 20,000) × 0.03 / 10,000 USD

A：月額 = 1.00 USD + KMS操作料       （鍵1本・未rotation）
B：月額 = 0.00 USD + KMS操作料       （Standard・通常スループット・aws/ssm）
```

他用途が既に無料枠を使い切っている場合、SlackLogger追加分の概算は：

```text
A：月額追加分 = 1.00 USD + R × 0.03 / 10,000 USD
B：月額追加分 = 0.00 USD + R × 0.03 / 10,000 USD
```

他用途による対象操作が`U`件で無料枠を一部使っている場合、SlackLogger追加分のKMS操作料は次式で比較できる。

```text
追加KMS操作料 = [max(0, U + R - 20,000) - max(0, U - 20,000)] × 0.03 / 10,000 USD
```

### 6.2 無料枠適用前後を分けた比較

Aは未rotation。比較のため同じ`R`を仮置きする。無料枠適用後の列は他用途が枠を消費していない条件。

| 対象KMS操作/月 | 操作料：無料枠適用前 | A合計：無料枠適用前 | B合計：無料枠適用前 | A合計：月2万件無料枠適用後 | B合計：月2万件無料枠適用後 |
|---:|---:|---:|---:|---:|---:|
| 30 | 0.00009 USD | 1.00009 USD | 0.00009 USD | **1.00 USD** | **0 USD** |
| 1,000 | 0.003 USD | 1.003 USD | 0.003 USD | **1.00 USD** | **0 USD** |
| 10,000 | 0.03 USD | 1.03 USD | 0.03 USD | **1.00 USD** | **0 USD** |
| 20,000 | 0.06 USD | 1.06 USD | 0.06 USD | **1.00 USD** | **0 USD** |
| 100,000 | 0.30 USD | 1.30 USD | 0.30 USD | **1.24 USD** | **0.24 USD** |
| 1,000,000 | 3.00 USD | 4.00 USD | 3.00 USD | **3.94 USD** | **2.94 USD** |

少額の小数は単価からの概算値で、請求書の表示・端数処理を保証するものではない。

### 6.3 少量利用での固定費比較

全て対象KMS操作が無料枠内、各状態を12か月維持した場合の換算例。実際に年途中でrotationした年は時間按分となる。

| 状態 | 月額：USD・税抜 | 月額：円・税抜 | 年額：USD・税抜 | 年額：円・税抜 |
|---|---:|---:|---:|---:|
| A：未rotation・1本 | 1.00 | 150円 | 12.00 | 1,800円 |
| A：1回rotation後・1本 | 2.00 | 300円 | 24.00 | 3,600円 |
| A：2回以上rotation後・1本 | 3.00 | 450円 | 36.00 | 5,400円 |
| B：Standard＋通常スループット＋`aws/ssm` | 0 | 0円 | 0 | 0円 |

消費税10%を仮定すれば、Aの月1／2／3 USDは月165／330／495円。為替・課税は実請求条件による。セキュリティ要件に反してrotationを止めて節約することは勧めない。

## 7. アクセス頻度：利用者数と起動回数を混同しない

| 操作 | A：KMS案 | B：Parameter Store案 |
|---|---|---|
| PC／OpenBao起動・再解除 | AWS認証とKMS操作が主要タイミング | AWS認証、static解除鍵の取得、KMS復号が主要タイミング |
| PostgreSQLだけ再起動、OpenBaoは継続稼働 | 原則OpenBaoへの認証・DB鍵取得。これ自体をAWS通信とは数えない | 同左 |
| 200人のSlack検索・通常保存 | 各検索・SQLにKMSを挟まない | 各検索・SQLにParameter Storeを挟まない |
| 5分ごとのSlack取得 | 同回数のKMS操作として数えない | 同回数のParameter Store／KMS操作として数えない |
| 鍵管理・復元・seal設定変更 | KMS操作が増える場合あり | 登録・旧新鍵取得などで操作が増える場合あり |
| seal健全性確認・再試行・認証更新 | バージョン・設定・SDKに依存。起動時1回とは断定しない | 起動用プログラムの再試行・再取得方針に依存。全処理を毎回取得にしない |
| AWSバックアップ・監視・監査 | 別系統の利用量として見積もる | 同左 |

Bで1日1回起動、1回につき解除鍵1個を1度取得、30日なら、取得30回・KMS復号おおよそ30回。初期登録のEncrypt、新旧鍵の同時取得、再試行などは別途加算。Aは起動当たりの回数が未計測であり、「30起動＝30操作」と断定しない。

両方式とも本番導入前にCloudTrailと秘密を含まない実行ログでAPI種別・実回数を測る。

## 8. Bで追加する設計

### 8.1 保存と取得

- 32バイトのランダムstatic解除鍵を、OpenBaoが解釈できるhex／base64表現でStandard SecureStringに登録する。4,096バイト制限内に収まる。[S3][S8]
- 例の保存名は`/slacklogger/prod/openbao/seal/key-001`。パラメーター名・設定には秘密本文を含めない。
- 起動用プログラムは固定したリージョン・パラメーター名を使い、`GetParameter(WithDecryption=true)`で取得する。任意のパス・URLを受け付ける万能な秘密取得APIにしない。
- 取得後、OpenBao専用のプロセス環境に注入する案を検証する。static sealの`env://`参照は標準機能だが、Parameter Store取得・Windowsサービス起動との統合は別実装。[S8]
- 設定ファイル・コマンド引数・標準出力ログ・システム全体の永続環境変数・共有ディスクへ平文鍵を書かない。AWS資格情報を不要な子プロセスへ継承しない。
- 親子プロセスの秘密寿命、エラー処理、残存環境、Windowsページファイル・休止状態・クラッシュダンプを検証する。「環境変数／RAMだからディスクに絶対残らない」としない。

### 8.2 権限と障害時

- 実行用roleは必要なパラメーターの`ssm:GetParameter`に限定し、登録・上書き・削除・IAM変更を許可しない。広範な`GetParametersByPath`／履歴取得などを許可しない。
- `aws/ssm`は鍵ポリシーを自分で変更できず、customer managed keyのような独立した鍵ポリシー制御はできない。アカウント内の広いSSM権限も点検する。[S3][S4]
- 管理用roleと実行用roleを分ける。CA秘密鍵、復旧秘密を共有PCへ置かない。
- 起動時にAWS／ネットワークへ接続できなければOpenBaoを解除せず、DB・Collectorの起動を待機する。指数バックオフ等で再試行し、平文DBや平文鍵ファイルへの自動切替をしない。
- 稼働中のネット断で全処理が即停止するとは限らないが、次回起動・鍵更新が成功する保証とは分けて扱う。

### 8.3 鍵更新・復旧

- 新static鍵を別パラメーター名で登録し、OpenBaoの`current_key`／`previous_key`と鍵IDを整合させて更新する。保存値の単純上書きだけで移行完了としない。[S8]
- 旧鍵は旧スナップショットの復元などに必要となり得る。再起動・再wrap・バックアップ復元の試験なしに削除しない。Standard範囲内の旧鍵保存に固定費はない。
- TPM故障・端末交換は新TPMへの証明書再発行と権限付与で対処する。盗まれたstatic鍵はAWS権限失効だけで無効にはできない。
- AWSアカウント・パラメーター・鍵喪失に備え、詳細設計の独立復旧用暗号化論理バックアップを維持する。Recovery sharesだけをstatic鍵の代用品としない。
- 採用方式AからBへの変更はseal migrationを含む設計変更。稼働中の設定を単純に差し替える手順ではない。

## 9. 安全性・運用性の比較

| 観点 | A：KMS案 | B：Parameter Store案 |
|---|---|---|
| 保存物の単純コピー対策 | TPM認証・KMS権限・鍵の別保管で成立を狙う。統合検証が必要 | 平文static鍵を残さずTPM認証を通すことで成立を狙う。追加の鍵注入経路も検証が必要 |
| 最上位の鍵の持出し | KMS鍵自体は通常APIで平文エクスポートできない | static鍵は取得時に平文となり、コピーされ得る |
| PC上の管理者・メモリ侵害 | OpenBao内部鍵・DB鍵・短期資格情報などは取得され得る | 同左に加え、長期static解除鍵が取得され得る |
| 権限を失効した後 | 以後のKMS利用を止められるが、既に盗まれた内部鍵・平文は回収できない | 以後のSSM取得を止められるが、取得済みstatic鍵は回収できない |
| 鍵ポリシー | customer managed keyの鍵ポリシーを管理可能 | `aws/ssm`の鍵ポリシーは変更不可。主にSSMのIAM権限で制御 |
| 追加開発 | 既存KMS sealとTPM／SDK認証経路の統合、起動監督 | 左記の共通運用に加え、秘密取得・受け渡しプログラムを保守 |
| 鍵rotation | KMSの機能を利用。固定費増加あり | static鍵の更新手順を管理。保存固定費増加なし |
| AWS／ネットワーク依存 | 起動・解除・一部鍵管理に依存 | 起動時取得・一部鍵管理に依存 |
| 独立復旧 | 必要 | 必要 |

**Bは「Aと同じ安全性がそのまま無料になる方式」ではない。両方式とも稼働PCを支配する管理者から全データを完全に隠すことは保証対象外であり、鍵の非exportable性とホスト侵害対策を分ける。**

## 10. 比較額に含めない費用

| 項目 | 扱い・料金の注意 |
|---|---|
| AWS Private CA | 使用しない。採用するならgeneral-purpose 400 USD/CA/月、short-lived 50 USD/CA/月＋証明書発行料金。trialは恒久無料ではない |
| 外部CA／証明書運用 | 既存CAでも発行・更新・失効・秘密の別保管の人件費は残る。外部CAの契約費は未見積もり |
| 監査の長期・独立保存 | CloudTrail管理イベントのS3への最初の1コピーの配信は無料だが、S3保存／リクエスト等は別。追加コピーは2 USD/100,000管理イベント。90日履歴だけを長期監査済みと扱わない |
| DB／添付バックアップ | 保存容量・世代・PUT/GET・復元／転送量で別計算。AWSアカウント喪失に独立した保管も必要 |
| CloudWatch／Secrets Manager／PrivateLink／NAT／有料サポート等 | 基本構成には追加しない。採用時はサービス別に見積もる |
| 開発・保守・復旧試験 | Aも統合検証が必要。Bは鍵取得・注入・更新の追加開発がある。工数未見積もりで、0円とはしない |
| 共有PCの電気・ストレージ・更新・保守 | 両方式共通。AWS鍵管理費には含めない |

## 11. 判断の目安

- **標準KMS連携と最上位鍵の非exportable性を優先するならA。** 少量利用のAWS固定費は未rotationで年12 USD、同一鍵2回以上rotation後の状態では年36 USD。
- **AWSの固定費ゼロを優先し、static解除鍵の持出しリスクと追加保守を受け入れるならBを検証。** 通常利用で対象KMS操作が無料枠内なら鍵管理部分は月0 USD。
- Bは追加開発・検証の工数と、Aで節約できる年12〜36 USD程度を比較する。費用だけで安全性・復旧要件を落とさない。
- 採用判断前に、選定バージョンでTPM認証、無人起動、秘密非記録、ネット断、証明書期限切れ、鍵更新、端末交換、AWS喪失からの独立復旧、実API回数を確認する。

## 12. 根拠

- [S1：AWS KMS pricing](https://aws.amazon.com/kms/pricing/) — 鍵保管、rotation、multi-Region、対称操作の料金例、月20,000件無料枠。
- [S2：AWS Systems Manager pricing](https://aws.amazon.com/systems-manager/pricing/) — Standard／Advanced保存、通常／高スループットAPI、interactionの数え方。
- [S3：SecureStringのKMS暗号化](https://docs.aws.amazon.com/systems-manager/latest/userguide/secure-string-parameter-kms-encryption.html) — `aws/ssm`、Encrypt／Decrypt、平文取得、4,096バイト制限、鍵ポリシー制御の違い。
- [S4：AWS KMS key types](https://docs.aws.amazon.com/kms/latest/developerguide/concepts.html) — AWS管理鍵の固定費・操作費・年次rotation・管理制限。
- [S5：IAM Roles Anywhere](https://aws.amazon.com/iam/roles-anywhere/) — 外部CA・短期資格情報。料金は[公式発表](https://aws.amazon.com/about-aws/whats-new/2023/09/iam-roles-anywhere-govcloud-regions/)の追加料金なしを参照。
- [S6：AWS CloudTrail pricing](https://aws.amazon.com/cloudtrail/pricing/) — 90日管理イベント履歴、最初の管理イベントコピー、追加コピー、S3別料金。
- [S7：OpenBao AWS KMS seal](https://openbao.org/docs/configuration/seal/awskms/) — AWS KMS seal、必要権限、鍵rotation。
- [S8：OpenBao static seal](https://openbao.org/docs/configuration/seal/static/) — 32バイト鍵、`env://`／`file://`、安全な鍵注入の警告、新旧鍵の更新。
- [S9：AWS Private CA pricing](https://aws.amazon.com/private-ca/pricing/) — CA固定費、発行費、trial。
- [S10：AWS Free Tier FAQ](https://aws.amazon.com/free/free-tier-faqs/) — 新規クレジット、資格、Free plan期限、Paid plan。
- [S11：AWS IAM FAQ](https://aws.amazon.com/iam/faqs/) — IAM自体の追加料金なし。

OpenBaoの参照ページは2.7.x。利用する製品版・Windows対応・プラグイン・SDKの統合実証とは区別する。公開料金・無料枠・為替・税・組織の他用途によって実請求は変わる。
