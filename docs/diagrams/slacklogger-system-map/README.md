# SlackLogger システム構成・接続関係図

**プログラム・データストア・配置先・鍵管理の接続を、1枚で示す静的な構成図です。**
前の5枚の動作説明図とは異なり、処理の順番を矢印で追う図ではありません。

- **[拡大できる1枚図（SVG）](slacklogger-system-map.svg)**
- [高解像度PNG（3600×2880）](slacklogger-system-map.png)
- [編集用draw.io（1ページ）](slacklogger-system-map.drawio)

![構成図](slacklogger-system-map-preview.png)

## 調べた図の種類と、今回の選択

C4 modelの一次資料を確認しました。

| 図の種類 | 示すもの | 今回取り入れた点 |
|---|---|---|
| [Container diagram](https://c4model.com/diagrams/container) | アプリ・データストアの責務、技術、通信関係 | Rustアプリ、DB、モデル、ファイル保存先の接続 |
| [Deployment diagram](https://c4model.com/diagrams/deployment) | ソフトウェアをどのホスト・実行環境に配置するか | 共有PC、Windows、WSL2、AWS、端末外保管の枠 |
| [Notation](https://c4model.com/diagrams/notation) | 要素の種類、接続目的・技術、矢印、凡例を明示する指針 | SQLx、HTTPS、主鍵取得、token配布等のラベルと凡例 |

今回の名称は **「システム構成・接続関係図（配置図＋鍵管理関係）」**としました。厳密に一種類のC4図に限定したものではなく、配置図を土台にRustアプリ内部の責務と鍵の依存関係を併記した、プロジェクト用の統合構成図です。C4の「コンテナ」はアプリやデータストアを指し、Dockerコンテナの採用を意味しません。

[参考Qiita記事](https://qiita.com/sagochiko/items/ef77b084ff2dee1f859c)の、整列・アイコン・直交配線・編集可能な形式という方針も引き継いでいます。

## 図の読み方

- 大きい枠は配置先、内側の枠はアプリ・DB等です。Rust枠内のAPI／Collector／Importer／Workerは同じコードベースの実行モード・内部責務であり、それぞれ独立したサーバーが必要という意味ではありません。
- 緑はデータ操作、紫は認証、橙は鍵・秘密の取得、青はバックアップ、灰色の破線は起動監督・監視です。利用者のHTTPS接続は青で示します。
- 矢印はラベルに示す要求・依存・配布の方向です。要求に対する応答矢印は省略しています。「Collector → Slack」は履歴を要求する接続であり、Slackへログをアップロードする意味ではありません。
- アプリ枠からDBへのSQLx接続は各実行モードで共有するストア境界を示します。Web利用者がDBへ直接接続する経路はありません。
- 交差する線は接続点ではありません。接続は矢印の端点で判断します。
- OpenBaoだけは破線枠です。端末側で管理しますが、Windows配置P1／WSL配置P2は未選定なので、WSL内へ確定配置していません。WindowsからLinuxへの認証済み受け渡しも設計・実証対象です。

## DBと鍵のつながり

**KMS seal key → OpenBaoの内部鍵階層 → Baoに保管するDB主鍵 → pg_tde内部鍵 → DB保存データ**

これは鍵の保護関係を要約したものです。AWS KMSがDBの全ページを直接暗号化したり、通常のSQLごとにKMSへ復号を依頼したりする構成ではありません。

- **経路A**：Windows TPMの署名と証明書を使い、IAM Roles AnywhereからAWS STSの一時資格情報を取得します。OpenBaoのAWS SDKがそれを使ってKMSへアクセスし、Auto Unsealを行います。一時資格情報は通常ファイルに保存せず、SDKのメモリで利用する方針です。seal健全性確認等があり得るため、AWS通信を起動時の1回だけとは断定しません。
- **経路B**：別用途のTPM鍵でOpenBao cert authへ認証し、最小権限の短命Bao tokenを更新・配布します。pg_tdeは`secret_token_path`でtokenを読み、HTTPSで許可されたDB主鍵を取得します。AWS資格情報とBao tokenは別です。
- **添付**：DB鍵とは別用途の鍵を使用します。取得時はアプリが認可・完全性を確認して復号します。暗号形式・envelope方式の本番採用は未確定です。
- **独立復旧**：端末外に別保管するK15の復旧秘密鍵と、元のKMS・TPMに依存しない論理バックアップを使います。N（通常復元）では通常のKMS／Bao鍵の復旧経路も必要です。snapshotとrecovery sharesだけで永久喪失したKMS鍵を代替することはできません。

## 目標構成と現状の区別

図は設計v1.1の**目標構成**です。現在の本番がこの構成をすべて実装済みという意味ではありません。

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

- 経路 A（AWS KMS による自動解除）と経路 B の TPM 認証、端末外の独立復旧は未実装です。
- アプリ保存前暗号化と検索分離は対策候補であり、既定設計に採用済みとして追加していません。
- 現在の構成は [構成と現行仕様](../../architecture.md) を参照してください。

## 根拠・再生成

主な根拠は[設計v1.1](../../plan/SlackLogger_Detailed_Design.md) §6–11・§19、[開発契約](../../development_contract.md)、[取り込み](../../import.md)、[実装状況](../../status.md)、[バックアップと復元](../../recovery.md)です。

生成用の`build.py`は、隣の`slacklogger-architecture-v2/build.py`から描画プリミティブだけを再利用します。旧5ページは生成せず、新しい1ページだけを作成します。完成したSVG・draw.ioはアイコンを埋め込んであり、単体で閲覧できます。

```sh
python3 docs/diagrams/slacklogger-system-map/build.py
```

Mac上の既存Chrome／Playwright／rsvg-convert／draw.io desktopでローカル描画します。追加インストール・外部レンダラー・実ログ読取・DB操作・SSHは行いません。生成物を手で編集する場合は、再生成前に別名保存してください。

`validation.json`に1ページ数・23本の接続・座標・経路・実フォントの文字幅検証を記録します。`drawio-check.png`はdraw.io desktopによる実際の書き出しで、同じ1枚図の表示確認用です。

AWSのIAM／KMS／CloudTrailは[AWS Architecture Icons](https://aws.amazon.com/architecture/icons/)の素材、その他は既存v2の汎用アイコンです。IAMアイコンをRoles Anywhereの認証機能表示に使っています。汎用アイコンはAWSサービスの採用を意味しません。
