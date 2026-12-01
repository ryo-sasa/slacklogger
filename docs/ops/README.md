# 運用手順書の索引（docs/ops）

本番機（Windows 07PC の WSL2 `Ubuntu-24.04`）で動く SlackLogger の運用手順の一覧です。手順書には仕様と手順だけを書きます。一時的な状態（停止中の timer、実行中のバンドル、一時措置、期限）は書かず、`.local-notes/CURRENT.md`（Git 管理外）にまとめます。

止まったときは、まず `recovery-playbook.md` を開きます。

## 決まり（全手順に共通）

- 本番操作は 1 つの担当だけが行う。利用者の明示の承認なしに本番を変えない。承認の文言はそのまま記録する。
- 共有 PC 全体の停止・再起動はしない。07PC は別の人が同じ Windows アカウントで使うので、`wsl --shutdown`・`wsl --update`・`.wslconfig` の変更・`Ubuntu` と Docker の操作はしない。自分の `Ubuntu-24.04` だけを止めるときは `wsl --terminate Ubuntu-24.04` を使う。
- 秘密、Slack の ID、チャンネル名、ユーザー名、メッセージ本文を、手順書・記録・コミットに書かない。

## 障害時の入口

| ファイル | 内容 |
| --- | --- |
| `recovery-playbook.md` | 診断（`scripts/ops/slacklogger_health.py`）から症状を選び、復旧（`scripts/ops/slacklogger_recover.py`）へ進む。通知（`slacklogger_notify.py`）、週次の点検 |
| `restart-after-wsl-or-capacity-stop.md` | 起動順（system unit・user unit）、容量監視の下限割れ、Docker Desktop による cgroup の凍結の解除、計画停止 |

## 基盤と常駐

| ファイル | 内容 |
| --- | --- |
| `readonly-db-role.md` | 本番 DB を読むだけの作業が使うロール `slacklogger_readonly`。読める範囲、接続、本番の手順、権限の検査、戻し |
| `persistent-services-and-keepalive.md` | 構成の正本。system unit 4 本、user unit 5 本、WSL の user timer、Windows の Keepalive、ICE マスタ（06PC）、別の人の WSL・Docker Desktop との共有 |
| `file-archive.md` | 07PC の設定などを暗号化して NixOS に写す書庫の道具と、合成の設定で配布版を確かめる道具 |
| `pc06-cleanup.md` | 06PC の削除の道具と、残すディレクトリの確認の道具 |
| `capacity-monitor-update.md` | 容量監視（slacklogger-k22-capacity）の上限・閾値の変更と書き込みの制限 |
| `wsl-compact-runbook.md` | WSL の仮想ディスク（ext4.vhdx）の圧縮（利用者が行う） |

## 配布と開発環境

| ファイル | 内容 |
| --- | --- |
| `worker-ui-deploy-runbook.md` | 公開 UI（Cloudflare Worker）の反映、Rust Web・worker のバンドルの切替、ロールバック、切替の教訓 |
| `staged-rollout-runbook.md` | 段階展開の一般手順 |
| `wsl-source-sync.md` | NixOS のソースを 06PC の WSL へ送る（git archive、git bundle） |
| `nixos-dev-setup.md` | NixOS 機（ソースの正本、開発シェル、ssh、運用の道具） |
| `new-workspace-vm.md` | 別のワークスペースを、クラウドの VM 1 台（Percona PostgreSQL 17＋pg_tde、Caddy）で新しく動かす |

## 収集

| ファイル | 内容 |
| --- | --- |
| `admission-renewal-runbook.md` | 収集許可（admission）の手動更新 |
| `admission-auto-renew.md` | 収集許可の自動延長（WSL の user timer） |
| `auto-register-new-channels.md` | 新しく参加したチャンネルの自動登録（WSL の user timer と特権の補助） |
| `plan-migration-runbook.md` | 公開計画の移行（計画 SHA の移行と予定表の入れ替え） |
| `add-collection-targets.md` | 収集対象（公開・非公開チャンネル）の追加 |
| `window-only-change.md` | 窓（周期・最小休止）だけの変更 |
| `attachment-download-runbook.md` | 添付のダウンロード（NixOS） |
| `attachment-storage-runbook.md` | 添付の暗号化保存と Web の配信の反映（f2・i は未適用） |

## 関連する文書（docs/ の直下）

- `docs/README.md`（文書の索引）、`docs/collector.md`（収集の仕様）、`docs/slack-membership-sync.md`（参加情報の同期）、`docs/rust-build-storage.md`（ビルドの容量の規則）、`docs/recovery.md`（DB のバックアップと復元の照合）。作業の記録は `.local-notes/handoff.md`（Git 管理外）。
