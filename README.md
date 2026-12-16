# SlackLogger

Slack のログを収集・保存し、Slack アカウントでログインした人に、その人が参加しているチャンネルのログだけを閲覧・検索させるシステム。例外は、一覧に載せた人だけが見る [メンションの集計](docs/mention-stats.md) で、参加していないチャンネルの件数と名前を出し、本文は出さない。

## 現在の状態

- 本番で運用している。Windows 07PC の WSL2（`Ubuntu-24.04`）で、公開・非公開チャンネル 172 件を周期 4 時間で収集している。
- 公開チャンネルの Slack エクスポート（2024-03-21〜2026-09-19）を投入済み。
- Cloudflare（workers.dev ＋ Tunnel）経由で公開し、Slack ログインで本人を確かめる。
- 本番の版はバンドルの SHA で管理している。
- 保存保護（G05・F1）、AWS 鍵管理、Events API は未達・未導入。

詳しくは [構成と現行仕様](docs/architecture.md) と [実装状況](docs/status.md)。

## 読む順序

1. [文書の索引](docs/README.md)：主題ごとの正本。
2. [運用手順](docs/ops/README.md)：診断・復旧・許可の延長・計画の移行など。
3. [開発と試験](docs/development.md)。
4. [今後の計画](docs/plan/roadmap.md)。
5. 作業の規則：[AGENTS.md](AGENTS.md)。

別のワークスペースを新しく動かす手順は [新しいワークスペースを VM で動かす](docs/ops/new-workspace-vm.md)。

## 開発と本番の場所

| 場所 | 役割 |
|---|---|
| NixOS 機の `~/src/slacklogger` | 正本のリポジトリ。開発・試験、診断・通知・復旧の補助 |
| 07PC の WSL（`ssh slacklogger-wsl`） | 本番。build はせず、配置で入れた実行ファイルの動作だけを確かめる |
| 06PC の WSL（`ssh slacklogger06-wsl`） | Rust の build と正式な試験 |
| Mac | 文書の閲覧・編集 |

本番の操作（サービス・DB・設定の変更）は、1 つの担当が承認を得て行う。

## コード

| 場所 | 役割 |
|---|---|
| `crates/archive-core` | timestamp、メッセージ、認可の境界、収集計画、Slack 方式の予算 |
| `crates/archive-adapters` | PostgreSQL（store、収集の状態、取り込み台帳、セッション、参加情報、利用者登録） |
| `crates/archive-sources` | Slack 形式の parser、Web API、収集の状態遷移、旧ログ変換 |
| `crates/archive-auth` | Slack OIDC とブラウザセッション |
| `crates/archive-objects` | age 暗号化オブジェクト（試作） |
| `apps/slacklogger` | CLI `slacklogger`（収集・取り込み・migration など）と `slacklogger-web`・`-directory`・`-membership`・`-avatars`・`-trial-admin` |
| `services/embedding` | ローカル意味検索の推論（本番未使用） |
| `migrations` | DB schema。適用済みの migration は変更せず、新しい番号で追加する |
| `contracts` | HTTP API の仕様 |
| `deploy` | Cloudflare Worker、unit の雛形、設定の例 |
| `scripts` | 計画・移行 SQL の生成、取り込み、運用（`scripts/ops`）、バックアップ（`scripts/recovery`） |

## このリポジトリに含めないもの

実 Slack のエクスポート・本文・添付・token、Slack ログインの Client Secret、DB の接続情報と中身、OpenBao の鍵、本番の計画・窓・設定ファイル、作業のローカルメモ（`.local-notes/`）。
