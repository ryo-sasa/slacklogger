# SlackLogger target architecture

このフォルダーは、SlackLogger の**目標構成**を編集可能な draw.io 図と閲覧用画像で示します。現行実装や本番稼働構成を表す図ではありません。

## 成果物

- `slacklogger-target-architecture.drawio` — 5ページの編集可能な構成図
- `page-01-overview.svg` / `.png` — 全体構成
- `page-02-ingestion.svg` / `.png` — 継続取得・過去ログ取込・整合性
- `page-03-access-search.svg` / `.png` — 認証・チャンネル認可・閲覧検索
- `page-04-startup-keys.svg` / `.png` — Windows/WSL2 起動と鍵管理経路 A/B
- `page-05-backup-dr.svg` / `.png` — 通常再起動・通常復元・独立DR
- `render_diagrams.py` — XMLの再生成、構造検査、ローカル描画
- `assets/aws/` — 出典確認用に同梱したAWS公式アイコン素材（draw.ioへ埋め込み・送信しません）

## 設計根拠と図の読み方

主設計 v1.1 の合意済み境界（WSL2上のRust/PostgreSQL/pgvector、通常処理とAWS鍵操作の分離、経路A/B、認可・保持・復旧）を基に、現ユーザー依頼に合わせて5ページへ分解しました。[主設計](../../plan/SlackLogger_Detailed_Design.md)、[API/Data Model](../../plan/SlackLogger_API_Data_Model.md)、[実装状況](../../status.md)、[バックアップと復元](../../recovery.md)を根拠にしています。

1ページ目はデータ配置と外部境界、2ページ目は入力からDB/workerまで、3ページ目は閲覧時の認証・認可順、4ページ目は起動依存順と二つの鍵経路、5ページ目は性質の異なる3つの復旧経路を表します。角を丸めない矩形、直交コネクター、辺中央からの接続、AWSサービス公式アイコンを基本とし、AWS本文保管先やSlackLogger用の未決定サービスを図へ追加していません。

参考記事: [Qiita — AI感のないAWS構成図をAIエージェントに描かせたい！](https://qiita.com/sagochiko/items/ef77b084ff2dee1f859c)（2026-09-25）。記事のAWS構成例は流用せず、図の整列・ラベル配置・線の扱いを参考にしています。

AWSサービスアイコンはインストール済みdraw.io 31.1.5の `aws4` stencilから描画します。出典はそのローカル `app.asar` 内の `drawio/src/main/webapp/stencils/aws4.xml` です。使用名は `identity_access_management_iam_roles_anywhere`、`sts`、`key_management_service`、`cloudtrail` で、ジェネレーターは実際のStencil定義と照合してから描画します。汎用矩形でAWSサービスを置き換えていません。

`assets/aws/` にはAWS Architecture Icons公式ページが配布する `Icon-package_07312026...zip`（2026-07-31版）から、IAM、KMS、CloudTrailの64px PNGとSVGを出典確認用に収録しています。AWS公式ページはアイコンをアーキテクチャ図に使える旨を案内しています。これらの素材はStencil表示との比較・出典確認用のローカル同梱物で、レンダー時に読まず外部へ送信もしません。

- [AWS Architecture Icons](https://aws.amazon.com/architecture/icons/)
- [配布アイコンパッケージ](https://d1.awsstatic.com/onedam/marketing-channels/website/public/shared/architecture-icon-release/Icon-package_07312026.5846e92413caa21490223536cc97f1269e44fa92.zip)

IAM Roles Anywhere → STS → KMSは、それぞれStencilのサービスアイコンと英語ラベルで示します。AWSへSlack本文・添付を送る経路はありません。

## 現実装との区別・残課題

この図は設計 v1.1 の目標構成で、`slacklogger-architecture-v2` の図が後継です。現在の状態：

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

現在の構成は [構成と現行仕様](../../architecture.md) を参照してください。

## 再生成と検証

macOSにインストール済みの draw.io desktop CLI と `rsvg-convert` が必要です。外部図サービスへ送信せず、追加インストールも不要です。

```sh
python3 docs/diagrams/slacklogger-target-architecture/render_diagrams.py --force
```

スクリプトは5ページ数、重複ID、辺の接続先・端点・経路座標、AWS4 stencil名、ページ内の頂点座標、SVG viewBox/寸法・外部参照、PNG署名・寸法を検査します。編集時は draw.io のXMLを直接変更し、プレビューを同じ方法で再出力してください。
