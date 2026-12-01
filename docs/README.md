# 文書の索引

主題ごとの正本を示す。運用手順（起動・停止・復旧・許可の延長・計画の移行など）は [docs/ops/README.md](ops/README.md) を参照する。

## まず読む

1. [構成と現行仕様](architecture.md)：本番の機械・unit・データの流れ。
2. [実装状況](status.md)：本番で動いているもの、main だけにあるもの、未実装、受入ゲート。
3. [今後の計画](plan/roadmap.md)：段階と期限（2026-12-18）。

## 主題 → 正本

| 主題 | 正本 |
|---|---|
| 収集（定期取得、計画と窓、観測と補完、blocked、Slack アプリの権限） | [collector.md](collector.md) |
| 過去ログの取り込み（エクスポート、台帳、parser、旧ログの棚卸し） | [import.md](import.md) |
| 添付（metadata、未解決の添付、本体の取得、暗号化保存、配信） | [attachments.md](attachments.md) |
| Slack ログイン・利用者登録・Web 入口・閲覧画面 | [slack-login.md](slack-login.md) |
| 参加情報の同期（閲覧権限） | [slack-membership-sync.md](slack-membership-sync.md) |
| 投稿者アイコン | [slack-avatar-cache.md](slack-avatar-cache.md) |
| 投稿者名・メンションの解決 | [user-resolution.md](user-resolution.md) |
| メンションの集計（参加していないチャンネルの名前を出す例外） | [mention-stats.md](mention-stats.md) |
| 公開経路（Cloudflare Worker・Tunnel） | [cloudflare.md](cloudflare.md) |
| バックアップと復元のツール | [recovery.md](recovery.md) |
| 暗号化 DB の試験と制約（G05） | [crypto-lab.md](crypto-lab.md) |
| 意味検索のモデル（本番未導入） | [semantic-model.md](semantic-model.md) |
| AI からの検索（MCP、本人用の試作） | [ai-search-mcp.md](ai-search-mcp.md) |
| 開発と試験 | [development.md](development.md) |
| 開発の分担と API の約束（初期） | [development_contract.md](development_contract.md) |
| Rust の build と容量 | [rust-build-storage.md](rust-build-storage.md) |
| 設計 v1.1・検討資料・計画 | [plan/README.md](plan/README.md) |
| 構成図 | [diagrams/](diagrams/)（目標構成の図。現状との差は各 README） |

## 置き場所の決まり

- `docs/` 直下：現行の仕様の正本。本番と食い違ったら、ここを直す。
- `docs/ops/`：運用手順（runbook）。
- `docs/plan/`：設計・検討資料・計画。当時の判断の記録を含む。
- 作業の経過や検証の生ログは製品文書に書かない（リポジトリ外のローカルメモに置く）。旧 `docs/verification-log.md` などの記録は git の履歴に残している。
- 秘密値、Slack の ID、チャンネル名、ユーザー名、メッセージ本文は書かない。

## 2026-11-08 の整理で統合・削除した文書

| 旧ファイル | 移った先 |
|---|---|
| collector-service.md、public-collector.md、collector-separated-lanes.md、collector-observation-checkpoint-proposal.md、slack-connector.md | [collector.md](collector.md) |
| slack-login-db-integration.md、slack-login-rust-integration.md、slack-login-setup.md、slack-login-web-runtime.md、slack-workspace-login.md、slack-trial-administration.md、slack-limited-trial-rollout.md | [slack-login.md](slack-login.md) |
| import-compatibility.md、import-format-assessment.md、import-readiness.md、offline-ingestion.md、legacy-conversion.md、excel-json-export.md、past-log-usability.md、ingestion-ledger.md | [import.md](import.md) |
| unresolved-attachments.md、encrypted-objects.md | [attachments.md](attachments.md) |
| cloudflare-edge-template.md、cloudflare-https-probe.md、plan/SlackLogger_Cloudflare_Prototype_Plan.md | [cloudflare.md](cloudflare.md) |
| progress.md、implementation_status.md、prototype.md、workspace-operations.md | [status.md](status.md) |
| bootstrap.md、operations.md、performance.md | [development.md](development.md) |
| plan/SlackLogger_Public_Launch_Roadmap.md | [plan/roadmap.md](plan/roadmap.md) |
| aws-cost-estimate.md、aws-key-management-comparison.md | [plan/](plan/README.md) へ移動 |
| verification-log.md、environment-audit.md、storage-usage-20261003.md、storage-cleanup-20261003.md、plan/SlackLogger_Next_Chat_Handoff.md、plan/CHANGELOG.md | 削除（記録。git の履歴に残る） |
