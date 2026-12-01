# 開発と試験

コードを変更し、試験するための正本。本番の操作は含まない（[docs/ops/README.md](ops/README.md)）。

## 要点

- 日常の開発は NixOS 機で `nix develop`（`flake.nix`）を使う。準備は [NixOS 開発拠点](ops/nixos-dev-setup.md)。
- 正式な検証（Percona PostgreSQL 17・pg_tde を含む build と試験）は 06PC の WSL で行う。本番の 07PC では build せず、配置で入れた実行ファイルの動作だけを確かめる。NixOS や Mac だけの成功を正式な検証済みとしない。
- 試験は合成データだけを使う。実 Slack の token、エクスポート、本文を試験やリポジトリへ入れない。
- Rust の build は [Rust ビルド容量](rust-build-storage.md) の規則に従う。

## 1. リポジトリの構成

| 場所 | 役割 |
|---|---|
| `crates/archive-core` | timestamp、メッセージ、認可の境界、計画（public collection）、Slack 方式の予算 |
| `crates/archive-adapters` | PostgreSQL（store、収集の状態、取り込み台帳、セッション、参加情報、directory） |
| `crates/archive-sources` | Slack 形式の parser、Web API、収集の状態遷移、旧ログ変換、XLSX |
| `crates/archive-auth` | Slack OIDC、ブラウザセッション、Web の認証 router |
| `crates/archive-objects` | age 暗号化オブジェクト（試作） |
| `apps/slacklogger` | CLI `slacklogger` と、`slacklogger-web`・`-directory`・`-membership`・`-avatars`・`-trial-admin` |
| `apps/slacklogger/web-ui` | 閲覧画面（binary に埋め込み、Cloudflare からも配信） |
| `services/embedding` | ローカル意味検索の推論サービス（本番未使用） |
| `migrations` | DB schema。適用済みの番号は変更しない |
| `contracts` | HTTP API の仕様 |
| `deploy` | Cloudflare Worker、unit の雛形、設定の例 |
| `scripts` | 計画・移行 SQL の生成、取り込み、運用（`scripts/ops`）、バックアップ（`scripts/recovery`） |
| `tests` | Python・Node・shell の契約試験と fixture |

## 2. 試験

```sh
cargo test --locked --offline --workspace           # Rust（DB 試験は opt-in で ignored）
python3 -B -m unittest discover -s tests/plan-migration -v
python3 -B -m unittest discover -s tests/owner-sql -v
python3 -B -m unittest discover -s tests/public-native -v
python3 -B -m unittest discover -s tests/public-plan -v
python3 -B -m unittest discover -s tests/ops -v
python3 -m unittest tests/recovery/test_recovery.py tests/recovery/test_k22_plain_backup.py
node --test deploy/cloudflare/worker.test.mjs
```

- PostgreSQL を使う Rust 試験は、専用の新しい試験 DB を要求する guard 付き。既存の DB や本番 DB では実行しない。
- `tests/plan-migration` などの DB 系 Python 試験は、隔離した PostgreSQL（Unix socket のみ）がない環境ではスキップされる。スキップを合格として数えない。
- 試験結果を記録するときは、実行先・対象の版・コマンド・終了結果・スキップを分けて書く。

## 3. 合成データの開発環境（D0）

初期の開発に使った、合成データだけの環境。06PC の WSL の `/srv/slacklogger/dev/` にあった開発 DB とデータは片付けてある。次の表は、この環境を使う CLI と台本が前提にする構成。

| 項目 | 値 |
|---|---|
| 開発 DB | PostgreSQL 16、`127.0.0.1:55432`、`slacklogger_dev`／`slacklogger_test` |
| 暗号化の試験 DB | PostgreSQL 17＋pg_tde、`127.0.0.1:55433`、`slacklogger_tde_dev`／`slacklogger_tde_test` |
| API | `slacklogger serve`、`127.0.0.1:8080`（Bearer token） |
| 推論 | `services/embedding`、`127.0.0.1:8091` |

- `SLACKLOGGER_MODE=d0` の CLI は、この接続先だけを受け付ける。migration は owner の `MIGRATION_DATABASE_URL`、それ以外は non-owner の `DATABASE_URL`。cursor の署名鍵は `CURSOR_SIGNING_KEY`（hex 64 桁）。
- 準備と投入：`scripts/dev-migrate.sh`、`dev-seed-demo.sh`、`dev-ingest-fixture.sh`、`dev-ingest-import-fixture.sh`、`dev-ingest-semantic-fixture.sh`、`dev-serve.sh`。
- 意味検索：`dev-register-model.sh`、`dev-reindex.sh`、`dev-worker-once.sh`（`--provider real|fake`）。モデルは [意味検索モデル](semantic-model.md)。
- 開発用 unit：`deploy/systemd/slacklogger-api-dev.service`・`slacklogger-embedding-dev.service`。配置と起動は `scripts/operations/{install,start,stop,health}-dev-services.sh`。
- 設定の例：`deploy/examples/`。秘密値の実ファイルはリポジトリ外に置く。
- 合成の負荷 smoke：`scripts/verification/load_smoke.py`（既定は dry-run、実行は `--run --synthetic-only`）。
- バックアップと隔離復元の合成試験：[バックアップと復元](recovery.md)。

D0 の環境を一から作る手順（旧 `docs/bootstrap.md`）と、開発用サービスの運用手順（旧 `docs/operations.md`）は git の履歴に残している。

## 4. 規約

- 実装の分担と公開 API の約束は [開発契約](development_contract.md)。
- SQL はパラメーターをバインドする。本文・検索語・token・接続文字列・外部サービスの生エラーをログに出さない。
- UI の文言と作業規則はリポジトリ直下の `AGENTS.md`。
