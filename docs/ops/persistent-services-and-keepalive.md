# 常駐の仕組み（WSL の unit、Windows の Keepalive）

本番機で SlackLogger を常駐させる仕組みの正本です。止まったときは `docs/ops/recovery-playbook.md`（入口）と `docs/ops/restart-after-wsl-or-capacity-stop.md`（起動順・凍結の解除）を使います。一時的な状態（停止中の timer、実行中のバンドル、窓の一時措置など）は書きません。現在の状態は `.local-notes/CURRENT.md` を参照してください。

秘密（トークン、パスワード、接続文字列、token-file の中身）、チャンネル名、ID、URL、バンドルのハッシュは書きません。

## 1. 全体の構成

- Windows 07PC → WSL2 の VM（1 つ）→ SlackLogger 専用の `Ubuntu-24.04`（24.04.5）。systemd 有効。SlackLogger の利用者は slackdev（uid 1000）。
- `/etc/wsl.conf` は root:root 644。設定は `[boot] systemd=true`、`[user] default=slackdev`、`[interop] enabled=false`・`appendWindowsPath=false`、`[automount] options="uid=0,gid=0,umask=077"`。変更は WSL を起動し直すと反映される。
  - WSL の中からは Windows のプログラムを実行できない。slackdev が `wsl.exe` で root になる道をふさぐ。
  - `/mnt/c` は root:root 700 で、slackdev は一覧も読み書きもできない。空き容量を見る `df /mnt/c` は slackdev でも使える。
- `wsl-pro.service` は mask している。
- 同じ VM を、別の人の `Ubuntu`（26.04）と Docker Desktop（4.97.0。配布 docker-desktop）が共有する。07PC は別の人が同じ Windows アカウントで日常的に使う（§8）。
- 07PC に ICE マスタは無い。ICE は 06PC に残っている（§7）。
- 入口: `ssh slacklogger-wsl`（Windows 機を経由し、Windows の 127.0.0.1:2222 から WSL の sshd へ。鍵のみ。sshd は ssh.socket で起動）。
- root の操作: Windows 側から `wsl -d Ubuntu-24.04 -u root -- …`（slackdev の sudo はパスワードを求める）。
- 公開: Cloudflare（workers.dev のドメインの Worker）→ トンネル（cloudflared の user unit）→ web（WSL 内 127.0.0.1:8086）。`/` は 200、`/api/v1/me` は未ログインで 401。
- WSL の VM の 127.0.0.1 は、別の人の `Ubuntu` と Docker からも届く。SlackLogger が使うポートは DB 55434、OpenBao 18206・18207、web 8086、cloudflared の metrics 20641、sshd 2222。新しく待ち受けるものがあれば、重ならないか `ss -ltn` で確かめる。
- 見張りと通知は NixOS 側（`docs/ops/recovery-playbook.md` §5）。

## 2. system unit（4 本、root、boot で自動起動）

| unit | 役割 |
| --- | --- |
| slacklogger-k22-capacity | 容量監視。C: の空きが下限を割ると `stop_reason` を書いて終了する |
| slacklogger-k22-bao | OpenBao。起動後に unseal する（ExecStartPost）。pg_tde の鍵を渡す |
| slacklogger-k22-postgres | PostgreSQL 17（pg_tde） |
| slacklogger-k22-public-collector | 公開収集（`slacklogger slack-collect-public`） |

- 依存: bao・postgres・public-collector は `BindsTo=slacklogger-k22-capacity.service`。postgres は bao を必要とする。依存の順は capacity → bao → postgres → public-collector。capacity が止まると 3 本も止まる。
- Restart: bao・postgres・capacity は `Restart=no`、public-collector は `Restart=on-failure`（RestartSec=5min）。
- capacity が実行するのは root 所有の複製（`/usr/local/libexec/slacklogger/capacity-monitor-v2.py`）。詳細は `docs/ops/capacity-monitor-update.md`。停止線は C: の空き 10.38 GiB（11,140,071,424 B）。07PC の C: は別の人の仮想ディスクや Docker と共有する。
- public-collector の実行ファイルは、ビルド元のディレクトリが無くても動く。07PC に旧いバンドル `1a619d32364a`・`5e232384aad3` を残す間は、そのビルド元の `~/projects/slacklogger/verification-latereplies-2026-11-16`・`verification-latescanwait-2026-11-19` を消さない（`docs/ops/staged-rollout-runbook.md` §4 の 6）。
- public-collector の ExecStart は drop-in（`/etc/systemd/system/slacklogger-k22-public-collector.service.d/`）で決まる。現行は `systemctl cat slacklogger-k22-public-collector` で見る。drop-in は計画の移行と自動登録の手順で追加される（`docs/ops/plan-migration-runbook.md`、`docs/ops/auto-register-new-channels.md`）。
- 本番の unit 定義は WSL の中にだけある。リポジトリの `deploy/linux/` にあるのは未導入の雛形（k22-api、k22-collector、k22-membership-refresh、workspace の各テンプレート）で、本番とは別物。

## 3. user unit（5 本、slackdev、永続）

| unit | 役割 | DB 待ち | RestartSec |
| --- | --- | --- | --- |
| slacklogger-team-directory | ワークスペースの利用者一覧の同期 | あり | 1min |
| slacklogger-team-membership | チャンネルの参加情報の同期 | あり | 1min |
| slacklogger-trial-avatars | アイコンの取得 | あり | 1min |
| slacklogger-trial-web-team | 公開 Web（127.0.0.1:8086） | なし | 5s |
| slacklogger-trial-tunnel | Cloudflare Tunnel（cloudflared） | なし | 5s |

- 定義: `~/.config/systemd/user/<unit>.service`。有効化は `default.target.wants/` のリンク。`[Install] WantedBy=default.target`。
- linger が有効（`loginctl show-user slackdev -p Linger` が yes）。Windows へのログオンが無くても、WSL が起動すれば自動で起動する。
- directory と membership の ExecStart は、自動登録の drop-in（`~/.config/systemd/user/<unit>.service.d/`）で上書きされる。現行は `systemctl --user cat <unit>` で見る。
- 共通の [Service]: `Type=simple`、`Slice=app.slice`、`WorkingDirectory=/home/slackdev`、`Restart=on-failure`、`TimeoutStopSec=20s`、`KillMode=control-group`、`MemoryMax=256M`、`TasksMax=64`、`UMask=0077`、`LimitCORE=0`、`NoNewPrivileges=yes`、`StandardOutput=null`、`StandardError=null`（出力は journal に出ない）。
- DB 待ち（directory・membership・avatars）: ExecStartPre で DB の socket（`/srv/slacklogger/k22/socket`、port 55434）に `pg_isready` を 5 秒間隔で、`timeout 600`（最大 10 分）まで試す。認証情報は使わない。超えると失敗し、Restart で 1 分後に再試行する。`TimeoutStartSec=15min`。user unit から system unit への `After=` は効かないための措置。
- 起動順: `After=` だけで付ける（`Wants=` は使わない）。tunnel は web の後、membership は directory の後。
- 周期の設定: directory は周期 6 時間・有効期間 96 時間、membership は周期 48 時間・有効期間 72 時間。directory の期限が切れると新規ログインとセッションの検証が拒否され、membership の期限が切れると該当チャンネルが閲覧できなくなる（どちらも fail-closed）。止めてよい時間は、期限の残りで決まる。

## 4. 手で起動するときの順序

1. WSL が止まっていれば Keepalive を起動する: `schtasks /run /tn "\SlackLogger-WSL-Keepalive"`（NixOS からは `python3 -B scripts/ops/slacklogger_recover.py --step wsl-start --apply`）。
2. `wsl.exe --list --running` で Ubuntu-24.04 が Running になったことを確かめる。
3. system unit が止まっていれば、`docs/ops/restart-after-wsl-or-capacity-stop.md` §3.1 の順で起動する（root、承認が要る）。
4. 止まっている user unit だけを directory → membership → avatars → web → tunnel の順で起動する（`systemctl --user start <unit>`。復旧スクリプトの `--step user-units --apply` が同じ順）。web を tunnel より先にする。
5. 診断で 5 本が active・永続定義、`NRestarts` が増えていないこと、公開側の `/` が 200、`/api/v1/me` が 401 を確かめる。

確認コマンド（WSL、slackdev）:

```
systemctl --user list-unit-files | grep slacklogger
systemctl --user is-active <unit>
systemctl --user show -p NRestarts --value <unit>
systemctl --user cat <unit>
loginctl show-user slackdev -p Linger
/srv/slacklogger/lab/postgres17/bin/pg_isready -h /srv/slacklogger/k22/socket -p 55434
```

## 5. Windows 側（Keepalive）

### 5.1 Keepalive（タスク `\SlackLogger-WSL-Keepalive`）

- 役割: WSL の VM を止めないための常駐。wsl.exe のプロセスが無くなると、WSL はしばらくして止まる。
- 仕組み: タスク → PowerShell の `keepalive-loop.ps1` → `wsl.exe -d Ubuntu-24.04 -u root -- sleep infinity`。wsl.exe が終了すると、3 秒後に再実行する。ループと記録（`keepalive-loop.log`。128 KB で `.1` に退避）は `%USERPROFILE%\slacklogger-ops\` にある。
- トリガー: ログオン時と、5 分ごとの繰り返し（無期限）。MultipleInstancesPolicy は IgnoreNew。対話型のみ（InteractiveToken。パスワードを登録していない）。07PC は自動ログオンが設定されている。
- ループ（`keepalive-loop.ps1`）が終了しても、次の 5 分ごとのトリガーで起動し直す（Task Scheduler が見張り役）。ループの終了から VM の復帰まで最大約 5 分かかる。`RestartOnFailure` は効かない（終了コード -1 が正常終了の扱い）。
- Watchdog のタスクは無い。タスクは Keepalive の 1 つだけ。
- 記録の見方: ラッパーの `run start` の後は、実行が終わるまで新しい行は出ない。終わると `run exit code=… elapsed=…s` が出て、3 秒後に `run start` が続く。タスクの LastRunTime・LastTaskResult は、5 分ごとの見送り（0x800710E0）でも更新されるため、健全性の指標にしない。

### 5.2 07PC の再起動

- 07PC は隔週月曜 03:00 に自動で再起動し、Windows Update でも再起動する。再起動の後は、自動ログオン → Keepalive のログオン時トリガー → WSL の起動 → unit の自動起動、の順で戻る見込み。再起動からの自動復帰は未確認。
- 確かめた範囲: `wsl --terminate Ubuntu-24.04` から約 46 秒で、手の操作なしに収集まで戻った。ループだけを終了した場合は、次の 5 分ごとのトリガーで戻った（約 280 秒）。
- 未確認: この構成で、復旧スクリプトの `wsl-start`（`schtasks /run`）が Running のタスクに何をするか。

### 5.3 確認コマンド（Windows、PowerShell）

```
schtasks /query /tn "\SlackLogger-WSL-Keepalive" /v /fo LIST
wsl.exe -l -v
Get-Content "$env:USERPROFILE\slacklogger-ops\keepalive-loop.log" -Tail 5
Get-ScheduledTask -TaskPath '\' -TaskName 'SlackLogger-WSL-Keepalive' | Select-Object -ExpandProperty State
```

### 5.4 既知の問題（原因は未確定）

- 06PC では、Keepalive の wsl.exe（ラッパーを含む）が 0xC000013A（Ctrl+C 相当）で終わり、その 15〜17 秒後に Ubuntu が止まることがあった。Windows の再起動、スリープ、メモリ不足、OOM は記録上は除外。07PC では確認していない。
- Keepalive の wsl.exe が 2 プロセス見える理由は未確定。

### 5.5 利用者の判断が必要な点（未決）

- ログオンの有無にかかわらず動かす登録（パスワード付き）。パスワードは利用者本人が入力する（エージェントは扱わない）。例（未実行。実行前に `schtasks /change /?` で構文を確かめる）:

  ```
  schtasks /change /tn "\SlackLogger-WSL-Keepalive" /ru <Windows ユーザー名> /rp *
  ```

- Keepalive の実行主体を SYSTEM やサービスに変える案、ラッパーの終了理由を記録する案。

### 5.6 タスクの定義の控え

- 07PC の `keepalive-loop.ps1` とタスクの作成に使ったスクリプトは、`%USERPROFILE%\slacklogger-ops\` の下にある。タスクを作り直すときは、先に現在の定義を `schtasks /query /tn … /xml` で控える。
- 戻す例（対話型のためパスワードは不要）: `schtasks /create /tn "\SlackLogger-WSL-Keepalive" /xml "<控えの XML>" /f`。利用者の承認を得て行う。
- WSL: user unit の定義は `~/.config/systemd/user/`、system unit は `/etc/systemd/system/`。変更の前に `systemctl cat` の出力を控える。

### 5.7 診断の判定（win.tasks）

診断の win.tasks は、Windows 機の PowerShell（読み取りのみ）で、タスクの State、プロセス、`keepalive-loop.log` の末尾 300 行を読む。

| 結果 | 条件 |
| --- | --- |
| OK | タスクの State が Running で、`keepalive-loop.ps1` の PowerShell が 1 個、その直下に `wsl.exe -d Ubuntu-24.04` がある |
| WARN | ループが 2 個以上、直下の wsl.exe が無い（再実行の 3 秒の合間か、WSL の停止）、直近 10 分以内に `run exit` がある（WSL が止まって起き直した） |
| FAIL | State が Running でない、または Running でもループが無い。State が Disabled のときは起動しないので、利用者の承認を得て有効にする。それ以外は、次の 5 分ごとのトリガーで起き直す。5 分後にもう一度診断する |
| UNKNOWN | State やプロセスを読めない |

- 出力は件数・状態・時刻・終了コードだけで、PID・利用者名・SID・コマンドライン全文は出さない。経過時間は Windows 機の時計で数える。ssh の利用者がタスクの実行利用者と同じであることを前提にする。
- 診断・復旧は `--win-host`・`--wsl-host` で ssh の別名を変えられる（既定は `slacklogger-win`・`slacklogger-wsl`）。別名を変えると、診断の「次:」のコマンドと復旧の計画に、同じ接続先が出る。
- 06PC のように Keepalive と Watchdog の 2 タスクがある機械では、診断は Watchdog の記録（`wsl-watchdog.log`）の最終行の新しさで判定する。

## 6. WSL の user timer

| timer | 役割 | 手順書 |
| --- | --- | --- |
| slacklogger-admission-renew.timer | 収集許可の自動延長（毎日 03:30 JST） | `docs/ops/admission-auto-renew.md` |
| slacklogger-resource-log.timer | 毎分の資源ログ（`~/resource-log/logs/`）。診断の resource.log が見る | なし |
| slacklogger-auto-register.timer | 新しく参加したチャンネルの自動登録（10 分ごと） | `docs/ops/auto-register-new-channels.md` |
| slacklogger-custom-emoji.timer | オリジナルの絵文字の画像の取得（毎日 04:40）。診断の wsl.custom_emoji が見る | `docs/slack-avatar-cache.md` |

各 timer が今動いているか（停止中か）は、`systemctl --user list-timers` と `.local-notes/CURRENT.md` で確かめます。

## 7. ICE マスタ（06PC）

- ICE マスタ（`postgresql@17-ice_manager`、`ice-manager`、updater の cron）は 06PC の `Ubuntu-24.04` にある。07PC には無い。利用者の所有物で、ICE マスタ自動化に関する作業なら操作してよい（`AGENTS.md`）。
- 06PC の WSL を止める作業（`wsl --terminate`、再起動、apt の更新）は ICE も止める。WSL の停止は、都度承認を得る。
- 06PC の SlackLogger の unit とデータは片付けてある。ディストリビューション、Windows の Keepalive と Watchdog のタスク、slackdev の linger は ICE が使うので残す。名前に slacklogger が付く `/etc/ssh/sshd_config.d/00-slacklogger.conf` は WSL の sshd の設定で、消さない。
- ICE は SlackLogger と同じ Slack アプリの bot token の写しを持つ。token の再発行は ICE の通知にも影響する。

## 8. 別の人の WSL と Docker Desktop との共有

- 共有するもの: WSL の VM（カーネル、メモリ、ネットワークとポート）、Windows のアカウントと再起動、C: の空き。分かれるもの: ディストリビューションの中身、`wsl --terminate <名前>` による停止。
- 07PC では次をしない: `wsl --shutdown`、`wsl --update`、`.wslconfig` の変更、`Ubuntu`・`docker-desktop` と Docker の操作。自分の `Ubuntu-24.04` だけを止めるときは `wsl --terminate Ubuntu-24.04` を使う。
- Docker Desktop の Resource Saver（`settings.json` の `useResourceSaver`、`autoPauseTimeoutSeconds: 300`）が有効だと、VM の cgroup を凍結することがある。Ubuntu 側の init.scope・system.slice・user.slice まで凍結され、SlackLogger 全体が止まる（06PC の 4.27.1 で発生）。症状・見分け方・解除は `docs/ops/restart-after-wsl-or-capacity-stop.md` §5。
- 07PC の Docker Desktop は 4.97.0 で、Resource Saver は既定のまま（公式の説明では WSL 2 では自動で無効）。06PC では設定で無効にした。Docker Desktop が更新されたら、設定を確かめる。
- WSL の圧縮（`docs/ops/wsl-compact-runbook.md`）は `wsl --shutdown` を要し、別の人の WSL も止まる。仮想ディスクが小さい間は要らない。

## 9. 未確認の点

- 07PC の再起動（隔週月曜 03:00）からの自動復帰（§5.2）。
- 0xC000013A の発生源（06PC）、Keepalive の wsl.exe が 2 プロセスある理由。
- 07PC のタスクの設定（`ExecutionTimeLimit`、`StartWhenAvailable`）の現在値。
