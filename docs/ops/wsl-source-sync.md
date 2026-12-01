# WSL へソースを送る手順

06PC の WSL（`slacklogger06-wsl`、利用者 slackdev）で Rust の build と正式な試験を行うために、ソースを送る手順です。送るのはコミット済みの内容だけです。本番の 07PC では build せず、配置で入れた実行ファイルの動作だけを確かめます。

## 0. 結論

- ソースの正本は NixOS 機の `~/src/slacklogger`（main）。Mac の複製は 2026-10-15 時点で止まっており、送り元にしない。
- 既定の方法は **git archive**: 固定したコミットを、06PC の WSL の新しいディレクトリに展開する。
- 送らないもの: 未コミットの変更、未追跡ファイル、`.local-notes/`、`.gitignore` の対象。未コミットの変更を送る必要がある場合は、対象ファイルと承認を別に確かめる（AGENTS.md）。
- 触れないもの: 06PC の ICE マスタ、ほかの作業の検証のディレクトリ、cache の控え。

## 1. 事前確認

- 06PC の WSL に新しいファイルを作る前に、C: の空きを確かめる（`ssh slacklogger06-wsl 'df -B1 /mnt/c'`。WSL 内の ext4 の空きで代用しない）。ビルドを伴う場合は `docs/rust-build-storage.md` の容量の規則に従う。
- 送るコミットを決め、NixOS の作業ツリーの未コミットの変更が検証の対象に含まれないことを確かめる。

```
cd ~/src/slacklogger
git status --short
git rev-parse HEAD
```

## 2. git archive で送る（既定）

```
C=$(git -C ~/src/slacklogger rev-parse --short=7 <コミット>)
git -C ~/src/slacklogger archive --format=tar "$C" | ssh slacklogger06-wsl "mkdir ~/verify-$C && tar -x -C ~/verify-$C"
```

- 展開先は毎回新しいディレクトリにする（`mkdir` が失敗したら上書きせず止まる）。
- 展開したファイルの更新時刻はコミットの時刻になる。cache を共有して build する前に、[Rust ビルド容量](../rust-build-storage.md)の「ソースを切り替えて build するとき」に従う。
- 確認: ファイル数が一致すること。

  ```
  git -C ~/src/slacklogger ls-tree -r --name-only "$C" | wc -l
  ssh slacklogger06-wsl "cd ~/verify-$C && find . ! -type d | wc -l"
  ```

- 検証の記録には、送ったコミット、展開先、コマンド、終了結果を残す。
- 長いビルドや試験は、ssh の切断で止まらないように切り離して実行する。
- 自分が作った一時ディレクトリと一時の target は、記録を残してから消す。登録済みの cache は消さない。

## 3. git bundle で clone する（別の方法）

WSL に履歴付きの clone が要る場合に使います（現在の clone の有無は要確認）。

```
cd ~/src/slacklogger
H=$(git rev-parse HEAD)
git bundle create ~/slacklogger-sync/slacklogger-$H.bundle --all
git bundle verify ~/slacklogger-sync/slacklogger-$H.bundle
ssh slacklogger06-wsl 'mkdir -p /home/slackdev/src/bundles'
scp ~/slacklogger-sync/slacklogger-$H.bundle slacklogger06-wsl:/home/slackdev/src/bundles/
```

- 初回: WSL で `git clone /home/slackdev/src/bundles/slacklogger-$H.bundle /home/slackdev/src/slacklogger` の後、`git remote remove origin`。
- 更新: `git -C /home/slackdev/src/slacklogger pull --ff-only /home/slackdev/src/bundles/slacklogger-<新しいハッシュ>.bundle main`。`--ff-only` が失敗したら、新しい場所へ clone し直す（既存の clone を上書きしない）。
- 一致の確認: NixOS と WSL の `git rev-parse HEAD` が同じで、WSL の `git status --short` が空。
- 古い bundle は利用者が確かめてから消す。

## 4. 本番のバンドルとの関係

- 本番のバンドル（収集は `slacklogger-collector-runtime-<識別>`、directory・membership などは `slacklogger-multi-runtime-<識別>`）は Git のコミットではない。品質の検査とバンドルの作成は `.local-notes/` のスクリプト（Git 管理外）で行っている。手順と入力は `docs/ops/staged-rollout-runbook.md` と `.local-notes/` の記録を見る。
- 実行ファイルは 06PC で作り、sha256 を照合して 07PC へ写す。07PC では、配置の後に動作を確かめる。
- 本番に何が動いているかは、`.local-notes/CURRENT.md` を参照する。main と本番が一致しているとは限らない。

## 5. 注意

- `/home/slackdev/projects/slacklogger` の下の古い複製と `verification-*` のスナップショットは消さない（消すのは利用者）。
- 検証の記録には、実際に使った展開先を書く。
