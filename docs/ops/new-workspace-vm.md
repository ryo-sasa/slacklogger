# 新しいワークスペースをクラウドの VM で動かす

自分の Slack ワークスペースのメッセージを収集し、参加者が Slack でログインして閲覧・検索できるようにする手順。VM 1 台に DB（Percona PostgreSQL 17＋pg_tde）、収集、Web、利用者登録、参加情報、アイコンをまとめて置き、Caddy で HTTPS 公開する。

部品は `deploy/workspace-vm/` と `scripts/workspace_bootstrap.py`。

## 前提

- Ubuntu 24.04 の VM。build も VM で行うなら 2 vCPU・メモリ 4 GB 以上。
- 固定のグローバル IP と、80・443 番を開けたファイアウォール。
- ホスト名。独自ドメインが無い場合は、IP から作る名前（例: `203-0-113-5.sslip.io`）を使える。ログインは HTTPS と実在のホスト名が必須（IP、`.local` は不可）。
- Slack ワークスペースでアプリを作れる権限。

以下の `YOUR-HOST` はこのホスト名に置き換える。

## 1. Slack アプリを作る

1. https://api.slack.com/apps で「Create New App」→「From a manifest」→ ワークスペースを選び、`config/slack-app-manifest.workspace.json` の中身を貼る。`YOUR-HOST` を置き換えてから作る。
2. 「Install to Workspace」でインストールする。
3. 控えるもの（画面に出すだけで、チャットやファイルに書き写さない）:
   - OAuth & Permissions の **Bot User OAuth Token**（`xoxb-…`）
   - Basic Information の **Client ID** と **Client Secret**
4. 収集したいチャンネルで `/invite @slacklogger` を実行して bot を招待する。非公開チャンネルも招待したものだけが対象になる。

| bot の scope | 使う処理 |
|---|---|
| `channels:history`・`channels:read` | 公開チャンネルの収集 |
| `groups:history`・`groups:read` | 非公開チャンネルの収集 |
| `users:read` | 利用者登録・参加情報・アイコン |

ログイン（Sign in with Slack）は利用者の `openid`・`profile` を使う。

## 2. パッケージを入れる（root）

```bash
apt-get update && apt-get install -y curl git build-essential python3 openssl caddy
```

```bash
curl -fsSLO https://repo.percona.com/apt/percona-release_latest.generic_all.deb && apt-get install -y ./percona-release_latest.generic_all.deb
```

```bash
echo "deb [signed-by=/usr/share/keyrings/percona-keyring.gpg] https://repo.percona.com/ppg-17/apt noble main" > /etc/apt/sources.list.d/percona-ppg-17.list
```

```bash
apt-get update && apt-get install -y percona-postgresql-17 percona-pg-tde17 percona-postgresql-17-pgvector
```

`caddy` が Ubuntu の標準のリポジトリに無い場合は、Caddy の公式手順でリポジトリを足す。

## 3. build する（管理用の利用者）

```bash
curl --proto '=https' -sSf https://sh.rustup.rs | sh -s -- -y --default-toolchain none
```

```bash
git clone <このリポジトリ> ~/slacklogger && cd ~/slacklogger && cargo build --release --locked -p slacklogger --bins
```

toolchain は `rust-toolchain.toml` の版が自動で入る。

## 4. DB を作る（root）

```bash
cd ~/slacklogger && sudo bash deploy/workspace-vm/setup-db.sh
```

利用者 `slacklogger`、クラスタ `17/slacklogger`（`127.0.0.1:55434`）、DB `slacklogger_k22`、ロール 6 件、pg_tde の鍵を作る。収集は DB 名・ポート・ロール名を固定で確かめるので、この値は変えない。各ロールの接続文字列は `/var/lib/slacklogger/secrets/db-*.url`（0600）にだけ書く。

続けて実行ファイルとスクリプトを置く:

```bash
sudo install -d -o slacklogger -g slacklogger -m 0755 /var/lib/slacklogger/bin /var/lib/slacklogger/src
```

```bash
cd ~/slacklogger && for b in slacklogger slacklogger-web slacklogger-directory slacklogger-membership slacklogger-avatars; do sudo install -m 0755 target/release/$b /var/lib/slacklogger/bin/; done
```

```bash
cd ~/slacklogger && sudo cp -r scripts deploy /var/lib/slacklogger/src/ && sudo chown -R root:root /var/lib/slacklogger/src && sudo chmod -R a+rX /var/lib/slacklogger/src
```

## 5. 秘密を保存し、schema を作る

```bash
cd /var/lib/slacklogger/src && sudo -u slacklogger bash deploy/workspace-vm/save-secrets.sh
```

bot token、Client ID、Client Secret を聞かれる（入力は表示しない）。cursor の署名鍵も作る。

```bash
cd /var/lib/slacklogger/src && sudo -u slacklogger bash deploy/workspace-vm/init-schema.sh /var/lib/slacklogger/bin
```

migration を当て、`deploy/workspace-vm/grants.sql` で各 worker の権限を付ける。各 worker は起動時に、自分の権限が決まった組と過不足なく一致するかを確かめる。権限を足したり、ロールを互いに所属させたりしない。

## 6. ワークスペースとチャンネルを登録する

```bash
cd /tmp && sudo -u slacklogger python3 -I -B /var/lib/slacklogger/src/scripts/workspace_bootstrap.py discover
```

bot が参加しているチャンネルを Slack から読む。出力は件数だけ。`public`・`private` が 0 なら、bot を招待してからやり直す。

```bash
cd /tmp && sudo -u slacklogger python3 -I -B /var/lib/slacklogger/src/scripts/workspace_bootstrap.py generate --public-origin https://YOUR-HOST
```

計画・窓、所有者の SQL、各 worker の設定（`/var/lib/slacklogger/config/`）を作る。過去ログは既定で 90 日前から取りに行く（`--history-days` で変える。無料プランは Slack が約 90 日より前を返さない）。

```bash
cd /tmp && sudo -u slacklogger python3 -I -B /var/lib/slacklogger/src/scripts/workspace_bootstrap.py apply
```

ワークスペース、非公開チャンネルの設定、チャンネル、収集対象、収集の許可（admission）を DB に入れ、収集対象を有効にする。各 SQL は先に確認（ROLLBACK）してから適用する。最後に `channels`・`enabled_targets`・`fresh_admissions` の件数が同じになることを確かめる。

## 7. サービスを起動する（root）

```bash
sudo cp /var/lib/slacklogger/src/deploy/workspace-vm/systemd/* /etc/systemd/system/ && sudo systemctl daemon-reload
```

利用者登録を先に動かす。収集と参加情報は、利用者登録が作る行を使う。

```bash
sudo systemctl enable --now slacklogger-directory
```

```bash
journalctl -u slacklogger-directory -f
```

`directory_cycle completed=<チャンネル数> failed=0` が出たら、残りを起動する。

```bash
sudo systemctl enable --now slacklogger-collector slacklogger-membership slacklogger-avatars slacklogger-web slacklogger-admission-renew.timer
```

## 8. HTTPS で公開する（root）

`deploy/workspace-vm/Caddyfile.example` の `YOUR-HOST` を置き換えて `/etc/caddy/Caddyfile` に置き、Caddy を再読み込みする。

```bash
sudo systemctl reload caddy
```

`https://YOUR-HOST/` を開き、「ログイン」から Slack でログインする。閲覧できるのは、ログインした人が参加していて、bot も参加しているチャンネルだけ。

## 動作の確認

| 見るもの | コマンド | 期待 |
|---|---|---|
| 全体 | `systemctl status 'slacklogger-*'` | すべて active（timer は waiting） |
| 収集 | `journalctl -u slacklogger-collector` | `enabled_targets` がチャンネル数、`failed_lanes_total=0` |
| 参加情報 | `journalctl -u slacklogger-membership` | `membership_cycle completed=<チャンネル数>` |
| 未ログイン | `curl -s -o /dev/null -w '%{http_code}' https://YOUR-HOST/api/v1/me` | `401` |

- 収集は各チャンネルを 4 時間ごとに観測する。最初の取得は、チャンネルごとにずらした開始時刻から始まる。
- 収集の許可（admission）は最長 7 日。timer が毎日、期限が 96 時間以内なら Slack で参加を確かめて 7 日延ばす。手で延ばすときは `workspace_bootstrap.py renew --force`。
- ログに出るのは件数と区分だけ。チャンネル名・本文・token は出さない。

## 後で直すもの

- **新しく参加したチャンネルの追加**：`generate` は 1 回だけ。登録後に bot を招待したチャンネルは自動では対象にならない。元の本番の自動登録（`docs/ops/auto-register-new-channels.md`）は 07PC の配置に固定されていて、この構成ではまだ使えない。
- **鍵の置き場所**：pg_tde の鍵（`/var/lib/postgresql/slacklogger-tde/keyring`）は DB と同じディスクにある。OpenBao などの別の鍵管理へ移すまで、ディスクの盗難には効かない。鍵を失うと DB を読めないので、VM の外にも控える。
- **バックアップ**：未設定。
- **添付の本体、ワークスペースのアイコン、カスタム絵文字**：未設定（メッセージと添付の名前は保存する）。
- **実際の Slack での通し確認**：DB・権限・各 worker の起動時の確認は合成データで通したが、実際の Slack への接続、ログイン、閲覧は VM で初めて確かめる。
- **`workspace_bootstrap.py` の試験**：自動の試験は無い。
