# 構成と現行仕様

本番で動いている SlackLogger の構成の正本。機能ごとの詳細は各正本、運用手順は [docs/ops/README.md](ops/README.md) を参照する。

## 要点

- 本番機は Windows 07PC の WSL2（SlackLogger 専用の `Ubuntu-24.04`、systemd 有効）。収集・DB・Web はすべて WSL 内で動く。
- 公開は Cloudflare（workers.dev ＋ Tunnel）経由。利用者は Slack アカウントでログインし、参加しているチャンネルだけを読める。例外として、一覧に載せた人だけが見る[メンションの集計](mention-stats.md)は、参加していないチャンネルの件数と名前を出し、本文は出さない。
- 開発と運用の拠点は NixOS 機。正本のリポジトリは NixOS の `~/src/slacklogger`。
- 本番操作（サービス・DB・設定の変更）は 1 つの担当が承認を得て行う。

## 1. 機械と役割

| 機械 | 役割 |
|---|---|
| Windows 07PC | 本番の WSL2 を載せる。別の人が同じ Windows アカウントで日常的に使う（WSL の `Ubuntu` と Docker Desktop）。Windows 側は Keepalive タスク 1 つ。SSH の入口 `slacklogger-win` |
| 07PC の WSL2（`Ubuntu-24.04`） | 本番。入口は `ssh slacklogger-wsl`。SlackLogger 専用で、同じ VM を別の人の `Ubuntu` と Docker Desktop が共有する |
| 06PC | WSL で Rust の build と正式な試験（pg_tde を含む）を行う。SlackLogger の unit とデータは片付けてあり、本番の戻し先ではない。build と試験の環境と、ICE マスタ（別アプリ）は残す。入口は `slacklogger06-win`・`slacklogger06-wsl` |
| NixOS 機 | 開発・build・試験、診断（`scripts/ops/slacklogger_health.py`）、通知（`slacklogger-notify` timer）、復旧の補助（`scripts/ops/slacklogger_recover.py`）、添付本体の取得 |
| Mac | 文書の閲覧・編集。旧ログ原本の置き場 |

NAS は未導入（[今後の計画](plan/roadmap.md)）。

## 2. 本番の unit

| 種類 | unit | 役割 |
|---|---|---|
| system | `slacklogger-k22-bao` | OpenBao（DB の暗号鍵を保持） |
| system | `slacklogger-k22-postgres` | PostgreSQL 17（pg_tde） |
| system | `slacklogger-k22-capacity` | C ドライブの空きなどを監視し、下限を割ると DB などを止める |
| system | `slacklogger-k22-public-collector` | 収集（[収集](collector.md)） |
| user | `slacklogger-team-directory` | 利用者登録 |
| user | `slacklogger-team-membership` | 参加情報の同期 |
| user | `slacklogger-trial-avatars` | 投稿者アイコンの取得 |
| user | `slacklogger-trial-web-team` | Web・API（127.0.0.1:8086） |
| user | `slacklogger-trial-tunnel` | cloudflared |

- system unit は上の順に依存して起動する。user unit は `slackdev` の linger で常駐し、web は tunnel より先に起動する。
- user timer：収集許可の自動延長（毎日 03:30）、新しいチャンネルの自動登録（10 分ごと）、資源ログ（毎分）。
- 各アプリは、固定した source から build した読み取り専用のバンドルの binary を使う。置き場の名前は、収集が `slacklogger-collector-runtime-<識別>`、Web が `slacklogger-web-runtime-<識別>`、directory・membership・avatars が `slacklogger-multi-runtime-<識別>`。識別は source の SHA で、git のコミットとは別。
- リポジトリの `deploy/linux/` にある unit（`slacklogger-k22-api`、`slacklogger-k22-collector`、`slacklogger-k22-membership-refresh`、`workspace/*@.service`、`slacklogger-collector-d0-synthetic`）は旧経路や未導入の雛形で、上の本番 unit の定義ではない。

## 3. データの流れ

```text
Slack Web API ──(bot token)──> 収集 ──> PostgreSQL（pg_tde、鍵は OpenBao）
Slack エクスポート ──(取り込み台帳)──────┘        │
                                                   ├─ 利用者登録・参加情報（Slack API）
ブラウザ ─> Cloudflare Worker ─> Tunnel ─> Web ──┘
添付本体：NixOS の取得処理 ─> WSL 経由で Slack から取得 ─> NixOS に保存 ─> age で暗号化して 07PC に保存 ─> Web が配信
```

## 4. データ

- DB：PostgreSQL 17 ＋ pg_tde、DB 名 `slacklogger_k22`、Unix socket で接続。表は pg_tde で暗号化するが、統計などに平文が残る既知の制約がある（[実装状況](status.md) の G05）。
- schema は `migrations/` の連番。適用済みの migration は変更せず、新しい番号で追加する。
- メッセージ：公開は 2024-03-21 以降（エクスポート＋収集）、非公開は 2026-08-01 以降（収集のみ）。
- 添付：DB には metadata と暗号化した本体の台帳。本体は NixOS の `~/slack-attachments/` と、age で暗号化した 07PC の `/srv/slacklogger/attachments/`（[添付](attachments.md)）。
- 秘密値（bot token、Slack ログインの Client Secret、DB 接続、cursor 鍵、tunnel token）はリポジトリ外の 0600 ファイルに置く。

## 5. Slack 側の前提

- ワークスペースは無料プラン。Slack 上で閲覧できるのは直近 90 日。応答の `is_limited` はこの制限の印と見られる（推定）。
- 既存の社内 Slack アプリ 1 つの bot token と、Sign in with Slack の Client ID・Client Secret を使う。
- 収集対象は bot が参加しているチャンネル。bot の参加は Slack 側の操作で、SlackLogger は自動で参加しない。

## 6. ソースと版

- 正本は NixOS の `~/src/slacklogger`（main）。WSL のソースは同期した写し。
- 本番の版は bundle の識別で管理する。ソースは [実装状況](status.md) の表。
- Rust の build はキャッシュの容量規則に従う（[Rust ビルド容量](rust-build-storage.md)）。

## 7. 未導入のもの

AWS（KMS・IAM Roles Anywhere）、TPM による OpenBao の自動 unseal、Events API、意味検索の本番運用は導入していない。詳細は [実装状況](status.md)。
