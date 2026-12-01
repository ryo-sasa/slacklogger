# SlackLogger — 完成形の構成図 v2

**新しいログと過去ログを集め、共有PCに保存し、許可された人が探して読める。**
この流れを主役に、全体構成と4つの詳細図を作り直しました。

## まず全体を見る

![全体構成](01-overview.png)

- **左から右**：入力 → 取り込み → 保存 → 閲覧。1枚目は主要なデータの流れを示します。
- **青い矢印**：利用者のアクセス。取得用のSlack tokenとは別の認証です。
- **下段**：再起動・バックアップを支える仕組み。日常の取得・検索経路から切り離して示します。
- 大きな背景枠が実行場所です。1枚目のアプリ・DB・検索はWindows上のWSL2に配置します。
- データフローの矢印は、ネットワーク要求／応答の両方向をすべて表すものではありません。

## 詳細図

| ページ | 伝えること | 閲覧用 |
|---|---|---|
| 01 全体 | 新着と旧ログが同じアーカイブへ合流する | [SVG](01-overview.svg) · [PNG](01-overview.png) |
| 02 取り込み | 入り口が違っても、同じ識別・版管理・確定処理を通す | [SVG](02-ingestion.svg) · [PNG](02-ingestion.png) |
| 03 閲覧・検索 | 本人と現在の閲覧範囲を確かめてからデータを返す | [SVG](03-access-search.svg) · [PNG](03-access-search.png) |
| 04 起動・鍵 | AWSによるOpenBao解除と、DBの鍵取得は別の経路 | [SVG](04-startup-keys.svg) · [PNG](04-startup-keys.png) |
| 05 復旧 | 再起動、通常復元、鍵喪失時の独立復旧を使い分ける | [SVG](05-recovery.svg) · [PNG](05-recovery.png) |

### 02 / 取り込み

![継続取得と過去ログ](02-ingestion.png)

実装上の境界はCollector、Importer、共通イベント、DB transaction、Workerです。複数のクラウドサービスを別途置く図ではなく、同一コードベースの役割分担を表しています。

過去ログは原本を残します。workspace/channelの対応は明示し、同一投稿キー・同一内容の再送と、編集版・不明な形式を区別します。対応不明のレコードを推測で正式データへ混ぜません。取り込み観測時刻を元投稿の版として使いません。

履歴APIだけでは削除の網羅的検知はできません。継続取得に加えて必要となるEvents／Socket Modeなどの受信方式は候補段階です。既存の削除・逆順対策があることと、実Slackから全イベントを取得できることは別です。

### 03 / 閲覧・検索

![認証・認可と検索](03-access-search.png)

アプリが認証したprincipal、現在のmembership、collection target、archive policyを照合し、許可した範囲で問い合わせます。図の認可はアプリ境界の保証であり、DBのRLSによる行単位隔離を実装済みと示すものではありません。

意味検索ではローカルの埋め込みモデルとpgvectorを使います。検索語・本文・添付を外部AIへ送る構成は追加していません。添付も閲覧権・状態・完全性を確認してから配信します。

### 04 / 起動・鍵

![起動と鍵管理](04-startup-keys.png)

**A：TPM → IAM Roles Anywhere → 一時AWS資格情報 → AWS KMS → OpenBao Auto Unseal**

IAM Roles Anywhereは証明書ベースで一時AWS資格情報を取得する経路で、AWS STSが短期資格情報の発行を担います。図は認証・解除の論理順序を表し、利用者アプリがこの順で各APIへ直接接続するシーケンス図ではありません。一時資格情報は呼出元SDKのメモリで利用し、AWS内にアプリを配置する意味ではありません。

**B：別用途のTPM鍵 → OpenBao cert auth → 短命Bao token → pg_tdeが許可された鍵を取得**

AでOpenBaoを解除しただけではBの認証を省略できません。通常のSQLの復号を毎回AWS KMSへ依頼する構成でもありません。資格情報の更新やseal健全性確認等では起動後もAWS通信が必要になる場合があり、「AWSは起動時の1回しか使わない」とは保証しません。

OpenBaoの物理配置は未確定です。**Windows側に置くP1、WSL側へ置くP2をOS境界の検証で決める**設計です。そのため、今回の全体図ではOpenBaoをWSL枠へ確定配置していません。TPM補助処理・サービス実行ID・WSL起動監督を含む無人起動は未実証です。

### 05 / 復旧

![通常再起動・通常復元・独立復旧](05-recovery.png)

- **通常再起動**：元データをそのまま使い、鍵・DB・サービスを立ち上げ直します。
- **通常復元 N**：整合した物理DB・WAL・添付・OpenBao snapshot・対応する鍵情報を、通常の鍵経路で復元します。稼働中のPGDATA単純コピーをバックアップとしません。
- **独立復旧 E**：元のKMS・TPM・OpenBaoに依存しない復旧秘密と、論理データ・添付の独立バックアップから新しい鍵で再構築する設計です。

OpenBao snapshotとrecovery sharesだけで、永久に失ったKMS鍵を代替することはできません。通常backupを外側だけ別の鍵で暗号化しても、内側のTDE鍵依存は消えません。Eは独立した論理export・添付の復旧方式を必要とします。

本番のoffsite保存先や独立復旧用の暗号形式は未確定です。S3などを採用済みとして図へ追加していません。復元後は最新の削除台帳を適用し、隔離・検証・明示的な対象確認を経て閲覧を再開します。

## 完成形と、今できていること

**この5枚は目標設計であり、現在の稼働構成を証明するものではありません。** 作業の優先順位は、新規ログの取得・過去ログの取り込み・閲覧ができるプロトタイプです。

| 範囲 | 現在（2026-11-08） |
|---|---|
| 定期の差分取得 | 本番で稼働（公開・非公開 170 チャンネル、周期 48 時間、観測と補完の 2 レーン） |
| Events API・Socket Mode | 未導入。古い投稿の編集・削除の網羅的な捕捉はできない |
| 過去ログの取り込み | 公開チャンネルのエクスポート（2024-03-21〜2026-09-19）を投入済み。Excel の旧ログは未投入 |
| 閲覧・検索 | Slack ログイン付きで公開（Cloudflare 経由）。文字列検索のみ、意味検索は本番未導入 |
| 添付 | DB には metadata のみ。本体は NixOS で一部取得済み、Web からは配信しない |
| 個人認証 | Sign in with Slack（OIDC）。ワークスペースの全員を登録し、参加チャンネルだけを閲覧可 |
| AWS KMS / OpenBao / TPM | OpenBao と pg_tde は本番で使用。AWS KMS・TPM による自動 unseal は未導入 |
| 保存保護 | G05・F1 は不合格のまま、所有者の判断で運用 |
| 復旧 | 定期バックアップ・本番 DB の復元試験・独立 DR は未実施 |

現在の構成は [構成と現行仕様](../../architecture.md)、詳細は [実装状況](../../status.md)。

DB保存前のアプリ暗号化・検索経路の再設計は追加対策の候補です。採用済みとしてこの図へ混ぜていません。図中の「暗号化」は、統計・temp・ログ・swapを含む全保存物の保護を保証する表記ではありません。

## 編集・再生成

- **編集用**：[slacklogger-architecture.drawio](slacklogger-architecture.drawio) — 5ページ。文字・図形・コネクターを個別編集できます。
- **閲覧用**：SVGは拡大向き、PNGは2400×1500 px。
- **生成元**：`build.py`の共有sceneからdraw.ioとSVGを生成しています。主にラベルを短くし、手動改行と余白で調整しています。
- **検証用**：`*-drawio.png`はdraw.io desktop自身からの書き出しです。`validation.json`は構造・経路・文字幅等の機械検査結果です。

```sh
python3 docs/diagrams/slacklogger-architecture-v2/build.py \
  --render --drawio-preview --check-typography
```

ローカルのdraw.io desktop、rsvg-convert、Chrome、Playwrightを使用します。AWSアイコンの生成元だけは、隣の旧図フォルダの`assets/aws/`を参照します。完成したdraw.io・SVGには画像を埋め込んでいるため、単体でも表示できます。外部図サービスや外部フォントを読み込みません。

再生成はこのフォルダ内の生成物を更新します。draw.ioを手で編集した場合は、先に別名保存してください。元データやアプリ実装は操作しません。

## 根拠・素材

- [主設計 v1.1](../../plan/SlackLogger_Detailed_Design.md)：役割と配置 §6–7、鍵階層・経路A/B §8–10、バックアップ §19。
- [取り込み](../../import.md)、[開発と試験](../../development.md)、[バックアップと復元](../../recovery.md)、[実装状況](../../status.md)。
- [Qiita参考記事](https://qiita.com/sagochiko/items/ef77b084ff2dee1f859c)：整列、アイコン、直交線、編集できる形式という方針を参考にしました。
- AWSのIAM／KMS／CloudTrailは[AWS Architecture Icons](https://aws.amazon.com/architecture/icons/)の公式素材。IAMアイコンはIAM Roles Anywhereを含む認証機能の視覚表現として使用し、個別リソースを描写するものではありません。
- その他はこの図用の汎用線画アイコンです。利用者・DB・フォルダ・TPM・検索などを表します。AWS以外の場所にある汎用アイコンはAWSサービスの採用を意味しません。
