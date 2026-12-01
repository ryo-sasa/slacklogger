# NixOS 機（開発と運用の拠点）

NixOS 機（`nixos`、x86_64）は、ソースの正本と日常の開発、本番の診断・通知・復旧の実行元です。正式な検証（本番に近い環境のビルド・試験、Percona／pg_tde を含む確認）は、06PC の WSL（`slacklogger06-wsl`）で行います。

秘密（鍵、トークン、接続文字列）、ホスト名の実名、ユーザー名は書きません。

## 0. 役割

| 場所 | 役割 |
| --- | --- |
| NixOS 機 `~/src/slacklogger` | ソースの正本（main）。開発、コミット。診断・通知・復旧のスクリプトの実行元 |
| NixOS 機 `~/src/slacklogger/.local-notes/` | 引き継ぎ・作業記録・証跡（Git 管理外。worktree には無い） |
| 06PC の WSL | Rust の build と正式な検証 |
| 07PC の WSL | 本番の稼働（`docs/ops/persistent-services-and-keepalive.md`）。build はしない |
| Mac の複製 | 2026-10-15 時点で止まっている。送り元にしない |

- リポジトリの remote は 2 つ。`github` が GitHub の `nagase-seisaku/slacklogger`（private。push 先）、`origin` は NixOS 機の中の bundle ファイル。push の前に秘密の混入を `gitleaks` で検査する。
- 並行の作業は `git worktree` で分ける。メインの checkout（`~/src/slacklogger`）は通知の timer が使うため、作業ツリーを壊さない。

## 1. 開発シェル

リポジトリ直下の `flake.nix`（`flake.lock` も Git 管理）の devShell で道具を揃えます。

```
cd ~/src/slacklogger
nix develop
```

- 含まれるもの: Rust（`rust-toolchain.toml` の 1.98.1、rustfmt、clippy）、Node 22、Python 3.12、PostgreSQL 17 のクライアント、ripgrep、jq、tmux、gitleaks、git、openssh。
- 2026-11-08 に確認: `nix develop` で rustc 1.98.1、node 22、Python 3.12、gitleaks が使える。
- コミットの前に `gitleaks` で秘密の混入を検査する。
- Rust のビルド成果物の容量は `docs/rust-build-storage.md` に従う。NixOS 機の空きは、WSL の容量の規則とは別に確かめる。

## 2. 本番機への ssh

`~/.ssh/config` に 2 つの別名を置きます（値は例。実名と鍵のパスは環境に合わせる）。

```
Host slacklogger-win
    HostName <Tailscale の名前>
    User <Windows のユーザー>
    IdentityFile ~/.ssh/<本番機用の鍵>
    IdentitiesOnly yes
    PreferredAuthentications publickey
    ForwardAgent no

Host slacklogger-wsl
    HostName 127.0.0.1
    Port 2222
    User slackdev
    ProxyJump slacklogger-win
    HostKeyAlias slacklogger-wsl
    IdentityFile ~/.ssh/<本番機用の鍵>
    IdentitiesOnly yes
    PreferredAuthentications publickey
    ForwardAgent no
    ServerAliveInterval 30
    ConnectTimeout 15
```

- `ProxyJump` の中継（`slacklogger-win`）にも鍵が要るため、両方に指定する。
- 別名は本番の 07PC を指す。06PC には、同じ形で `slacklogger06-win`・`slacklogger06-wsl` を置く（`HostKeyAlias` は 07PC と別の値にする）。
- 公開鍵の登録は利用者が行う（Windows 側は管理者グループのユーザーなら `C:\ProgramData\ssh\administrators_authorized_keys`、WSL 側は slackdev の `~/.ssh/authorized_keys`、600）。
- Windows 側の ssh の既定のシェルは cmd。`wsl.exe` に `|`・`>`・引用符を渡すときの注意は `docs/ops/restart-after-wsl-or-capacity-stop.md` §0・§5.3。
- 疎通の確認（読み取りのみ）: `ssh slacklogger-win hostname`、`ssh slacklogger-wsl 'hostname && git --version'`。

## 3. 運用の道具（NixOS で実行する）

| 道具 | 内容 |
| --- | --- |
| `python3 -B scripts/ops/slacklogger_health.py` | 診断（読み取りのみ、35 項目） |
| `python3 -B scripts/ops/slacklogger_recover.py` | 復旧（既定は dry-run。Tier2 は承認の文言が要る） |
| `slacklogger-notify.timer`（user timer、15 分ごと） | 診断 → hermes → Matrix の通知。定義は `~/.config/systemd/user/`（Git 管理外）。メインの checkout のスクリプトを実行する |
| `~/.local/state/slacklogger-ops/` | 復旧・通知の記録と状態（0700） |

使い方は `docs/ops/recovery-playbook.md`。

添付の取得の timer（`slack-attachment-*`）も NixOS で動いています（`docs/ops/attachment-download-runbook.md`）。`slack-attachment-db-refresh.timer` が毎日 05 時台に未取得の添付を取り、診断の attachments.fetch が最後の成功を見ます。`slack-attachment-monitor.timer`（30 分ごと）は取得の状態を判定して `~/slack-attachments/monitor/last_check.json` に書きます。

## 4. エージェントの利用

- Claude Code と OpenCode は NixOS 機に入っている（nix のプロファイル）。
- Mac から `ssh -t nixos` で入り、tmux の中で使う（SSH が切れても作業が残る）。

  ```
  ssh -t nixos
  cd ~/src/slacklogger && nix develop
  tmux new -s slacklogger      # 再接続は ssh -t nixos 'tmux attach -t slacklogger'
  ```

- 作業を始めるときは、AGENTS.md と `.local-notes/handoff.md` の最新の項目、`.local-notes/CURRENT.md` を確かめる。

## 5. 正式な検証は 06PC の WSL で行う

- ソースの送り方は `docs/ops/wsl-source-sync.md`。
- Rust の build と正式な試験は `ssh slacklogger06-wsl` で行い、実行先・対象のコミット・コマンド・終了結果を記録する。06PC は本番と同じ Ubuntu 24.04 と pg_tde・OpenBao の構成を持つ。
- 本番の 07PC では build せず、配置で入れた実行ファイルの動作だけを確かめる。
- NixOS 機での成功を、WSL で検証済みとは書かない。DB の試験がスキップされた場合、その結果を DB の動作の証拠にしない。
- 07PC の本番の資源（バンドル、設定、pgdata、サービス）と、06PC の ICE マスタは、検証の作業で変えない。
