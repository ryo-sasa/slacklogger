# 設計と計画（docs/plan）

設計 v1.1（2026-09-20）と、その後の検討資料・計画を置く。現在の仕様は `docs/` 直下の正本（[文書の索引](../README.md)）が優先する。設計と現行が食い違う点は [実装状況](../status.md) にまとめている。

## 設計 v1.1

| 文書 | 内容 | 状態 |
|---|---|---|
| [SlackLogger_Detailed_Design.md](SlackLogger_Detailed_Design.md) | 主設計。目的、要件、脅威モデル、ADR、鍵管理、復旧、検証ゲート | 設計の正本。冒頭に現行との差を追記 |
| [SlackLogger_API_Data_Model.md](SlackLogger_API_Data_Model.md) | データモデル、取得の整合性、認可付き API の契約案 | 実装は `contracts/`・`migrations/`・コードが正 |
| [SlackLogger_Implementation_Plan.md](SlackLogger_Implementation_Plan.md) | P0〜P5 の実装順と完了条件 | 当時の計画。P1〜P3 相当は実装済み |
| [SlackLogger_Decisions_and_Validation.md](SlackLogger_Decisions_and_Validation.md) | 合意・未決（Q01〜Q21）、検証ゲート（G01〜G18）、R0/R1 の条件 | ゲートの現在値は [実装状況](../status.md) |

- 後から明示された利用者の要件が設計より優先する。設計を変えるときは関係する文書を合わせて直す。
- 設計 v1.1 の配布用 ZIP、HTML、`SOURCE_MANIFEST.json` などはリポジトリに含めていない。
- 旧 `SlackLogger_Next_Chat_Handoff.md`（実装開始時の依頼文）と `CHANGELOG.md`（v1.0→v1.1 の変更点）は 2026-11-08 に削除した。git の履歴に残る。

## 検討資料と計画

| 文書 | 内容 | 状態 |
|---|---|---|
| [roadmap.md](roadmap.md) | 今後の計画（段階 0〜6、2026-12-18 の期限） | 現行の計画 |
| [SlackLogger_Access_Options_Comparison_20261008.md](SlackLogger_Access_Options_Comparison_20261008.md) | Web の提供方式の比較 | 結論（Cloudflare）を採用済み |
| [aws-key-management-comparison.md](aws-key-management-comparison.md) | AWS KMS と Parameter Store の比較 | 未導入の検討資料 |
| [aws-cost-estimate.md](aws-cost-estimate.md) | AWS の費用の概算 | 未導入の検討資料 |

## 開発の段階（設計の用語）

| 段階 | 意味 | 現在 |
|---|---|---|
| D0 | 合成データだけの開発 | 終了 |
| D1 | 本番相当の暗号化・鍵・復旧の検証 | 一部（G05・F1 は不合格） |
| R0 | 承認済みの範囲で実データを継続保存 | 所有者の判断で運用中（設計上の条件は未達） |
| R1 | 利用者への公開 | Slack ログイン付きで公開中（設計上の条件は未達） |
