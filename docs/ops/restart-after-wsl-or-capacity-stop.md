# WSL の停止・容量監視の停止・cgroup の凍結の後の復旧手順

本番機（Windows 07PC の WSL2 `Ubuntu-24.04`）の SlackLogger を、止まった原因ごとに安全な順序で戻す手順です。障害時の入口は `docs/ops/recovery-playbook.md`（診断から症状を選ぶ）、常駐の仕組みは `docs/ops/persistent-services-and-keepalive.md` です。一時的な状態（停止中の timer、実行中のバンドル、窓の一時措置など）は書きません。現在の状態は `.local-notes/CURRENT.md` を参照してください。

秘密、接続文字列、トークン、チャンネル名、ID、URL、バンドルのハッシュは書きません。

## 0. 前提と決まり

- 本番操作は 1 つの担当だけが行う。利用者の明示の承認なしに本番を変えない。承認の文言はそのまま記録する。共有 PC 全体の停止・再起動はしない。
- 通常の WSL の起動では、system unit 4 本と user unit 5 本は自動で起動する（`wsl --terminate Ubuntu-24.04` の後に確認）。手で起動するのは、止まっている unit だけ。
- root の操作は Windows 側から `wsl -d Ubuntu-24.04 -u root -- <コマンド>` で行う（slackdev の sudo はパスワードを求める）。NixOS からは `ssh slacklogger-win 'wsl -d Ubuntu-24.04 -u root -- <コマンド>'`。Windows 側の ssh の既定のシェルは cmd のため、`|`、`>`、引用符を含むコマンドは §5.3 の base64 の方法で送る。
- 診断は NixOS で `cd ~/src/slacklogger && python3 -B scripts/ops/slacklogger_health.py`（読み取りのみ、35 項目）。復旧は `python3 -B scripts/ops/slacklogger_recover.py`（既定は dry-run。Tier2 は `--tier 2 --step <手順> --i-have-user-approval "<利用者の回答の文言>"`）。
- `wsl --shutdown`、`wsl --update`、`.wslconfig` の変更は行わない。07PC は別の人が同じ Windows アカウントで使い、同じ VM で `Ubuntu` と Docker Desktop（docker-desktop、docker-desktop-data）が動くので、止まる。WSL を止める必要がある作業（圧縮など）は、利用者が別の人と調整して行う（`docs/ops/wsl-compact-runbook.md`）。自分の配布だけを止めるときは `wsl --terminate Ubuntu-24.04`。
- ICE マスタは 06PC にあり、07PC には無い。06PC の WSL の停止は、都度承認を得る。

## 1. 停止原因の確認（読み取りのみ）

原因が分からないまま起動しません。

1. 診断を実行し、FAIL の組み合わせで原因を分ける。

   | 診断の結果 | 疑う原因 | 進む先 |
   | --- | --- | --- |
   | win.wsl が FAIL（Ubuntu-24.04 が Running でない） | WSL の停止（Keepalive の終了、Windows の再起動） | §3 |
   | win.wsl は OK（Running）なのに wsl.ssh が FAIL（タイムアウト）、public.url が FAIL（502） | Docker Desktop による cgroup の凍結 | §5 |
   | wsl.capacity が FAIL、または stop_reason がある | 容量監視の下限割れ | §4 |
   | wsl.system・wsl.user の一部だけが停止 | 個別の unit の停止 | §3 の該当箇所 |

2. 容量監視の記録（`/srv/slacklogger/k22/evidence/capacity-monitor.safe.json`）の `stop_reason` を読む。`null` なら監視による停止ではない。
3. 停止時刻の前後の journal の error を確認する（件数と区分だけ。秘密が含まれないことを確かめてから共有する）。
4. Windows 側の記録: `%USERPROFILE%\slacklogger-ops\keepalive-loop.log`、`wsl-watchdog.log`、イベントログ（Hyper-V の VM 停止など）。
5. C: の空き: WSL から `df -B1 /mnt/c`。WSL 内の ext4 の仮想的な空きで代用しない。

原因が特定できない場合は、利用者へ報告して起動を保留する。

## 2. 起動前のチェック

1 つでも満たさなければ、起動せずに報告します。

- C: の空きが容量監視の下限（約 10.4 GiB）を十分に上回っている（診断は 50 GiB 未満で WARN）。
- 設定ファイル・実行ファイル・トークンファイルが存在する（中身は読まない）。実行ファイルはバンドルの `binaries.sha256` と一致する。
- DB（PostgreSQL）が接続を受け付ける（認証情報を使わず、socket への `pg_isready` だけ）。
- 別の人の `Ubuntu` と Docker Desktop を止めない。

## 3. 起動順序

### 3.1 system unit（root）

依存の順は **capacity → bao → postgres → public-collector** です。bao・postgres・public-collector は `BindsTo=slacklogger-k22-capacity.service`、postgres は bao を必要とします（pg_tde の鍵を OpenBao から取るため。2026-10-14 の復旧で確認）。

止まっている unit だけを、1 つずつ起動して active を確かめてから次へ進みます。

```
wsl -d Ubuntu-24.04 -u root -- systemctl start slacklogger-k22-capacity
wsl -d Ubuntu-24.04 -u root -- systemctl start slacklogger-k22-bao
wsl -d Ubuntu-24.04 -u root -- systemctl start slacklogger-k22-postgres
wsl -d Ubuntu-24.04 -u root -- systemctl start slacklogger-k22-public-collector
```

- 復旧スクリプトの `--tier 2 --step system-start` は、止まっている unit を bao → postgres → capacity → collector の並びで起動する。bao を起動すると BindsTo の依存で capacity も起動されるため、結果は同じになる見込み（要確認: bao の unit に `After=slacklogger-k22-capacity.service` があるか）。
- 起動が拒否された場合（鮮度切れ、設定の不一致、容量の下限割れ）は、自動で再試行しない。原因を確認してから起動する。
- capacity を再起動すると、BindsTo により bao・postgres・public-collector も止まる。capacity だけの再起動はしない（`docs/ops/capacity-monitor-update.md`）。

### 3.2 user unit（slackdev）

5 本とも `~/.config/systemd/user/` の永続 unit（enable 済み、linger 有効）です。再作成はしません。止まっている unit だけを次の順で起動します。復旧スクリプトの `--step user-units --apply`（Tier1）が同じ順で行います。

1. `systemctl --user start slacklogger-team-directory`
2. `systemctl --user start slacklogger-team-membership`
3. `systemctl --user start slacklogger-trial-avatars`
4. `systemctl --user start slacklogger-trial-web-team`
5. `systemctl --user start slacklogger-trial-tunnel`（web より後。tunnel は `After=` で web を待つだけで、`Wants=` は無い）

- failed の unit は `systemctl --user reset-failed <unit>` の後に起動する。
- directory・membership・avatars は、起動時に DB の socket を `pg_isready` で最大 10 分待つ（user unit から system unit への `After=` は効かないため）。DB が後から起動しても、Restart で再試行される。
- 現行の定義は `systemctl --user cat <unit>` で見る。directory と membership の ExecStart は、自動登録の drop-in（`~/.config/systemd/user/<unit>.service.d/`）で上書きされている（`docs/ops/auto-register-new-channels.md`）。

定義ファイルが失われた場合（Tier3。利用者の承認が要る）:

- 控え（`systemctl --user cat` の出力）から戻すのが先。07PC には控えのディレクトリが無い。unit を変える前に、`systemctl --user cat` の出力を控える。
- 控えが無い場合の型（稼働中の実体から確かめた形。`<bundle>` は実行中のバンドル、設定は各 worker の設定ファイル）:
  - web: `/usr/bin/env -i PATH=/usr/bin:/bin HOME=/home/slackdev <bundle>/bin/slacklogger-web --config <team-web の設定> serve`（127.0.0.1:8086）
  - tunnel: `<cloudflared> tunnel --no-autoupdate --protocol quic --loglevel error --metrics 127.0.0.1:20641 run --token-file <token-file>`（`env -i` なし。token-file は中身を読まない）
  - directory・membership・avatars: `/usr/bin/env -i PATH=/usr/bin:/bin HOME=/home/slackdev <bundle>/bin/slacklogger-<directory|membership|avatars> --config <設定> run`
  - 共通の [Service] と DB 待ちの設定は `docs/ops/persistent-services-and-keepalive.md` §3。
  - 起動の前に、バンドルの `binaries.sha256` の一致と、各 `check`（オフライン。DB・Slack に接続しない）の exit 0 を確かめる。

### 3.3 公開収集（collector）の再起動

- WSL の起動直後に失敗が続く場合がある。membership などが戻ってから、root で `systemctl restart slacklogger-k22-public-collector` を行う。
- 計画して再起動するときは、収集の要約行（`round=` で始まる行。1 回の取得が終わるたびに出る）の直後に行う。次のラウンドまでの時間が確保できる。
- ExecStart は drop-in（`/etc/systemd/system/slacklogger-k22-public-collector.service.d/`）で決まる。drop-in の変更は、計画の移行・自動登録の各手順に従う（`docs/ops/plan-migration-runbook.md`、`docs/ops/auto-register-new-channels.md`）。

### 3.4 起動してはいけない unit

- slacklogger-k22-membership-refresh（旧。RefuseManualStart）、slacklogger-k22-collector と slacklogger-k22-api（`deploy/linux/` の未導入の雛形）、slacklogger-trial-membership（旧）。
- ice-manager と postgresql@17-ice_manager は別アプリ。SlackLogger の復旧で起動しない。

## 4. 容量監視の下限割れで停止した場合

容量監視（slacklogger-k22-capacity）は、C: の空きが下限（capacity-monitor-v2.py の `c_floor_reserve`。11005853696 B + 128 MiB、約 10.4 GiB）を下回ると、`stop_reason` を書いて終了します。BindsTo により bao・postgres・public-collector も止まり、DB を使う user unit も失敗します。

1. 原因を確かめる: 空きが減った原因（一時ファイル、別の人の仮想ディスクや Docker のイメージ、ビルド成果物、クラッシュダンプなど）を特定する。推測で削除しない。例: WSLg の weston のクラッシュの繰り返しで、Windows の一時フォルダーにダンプが溜まった。
2. 空きの回復を Windows 側（C:）で確かめる。
3. 削除が必要な場合: 削除の対象と見込みの容量を利用者へ示し、承認を得る。ソース、ログ、DB、Vault、鍵、証跡は削除の対象にしない。
4. §3.1 の順で起動する。容量監視が下限を見て起動を拒否する場合は、空きを回復してから起動する。
5. 起動後に空きを再確認し、下限を再び割らないことを確かめる。

容量監視を一時的に止めて空きを作る操作や、下限を下げる操作は、利用者の承認なしに行わない。

## 5. Docker Desktop の Resource Saver による cgroup の凍結

Docker Desktop は Ubuntu と同じ WSL の VM を使います。Resource Saver（`settings.json` の `useResourceSaver: true`、`autoPauseTimeoutSeconds: 300`）が有効だと、VM 全体の cgroup を凍結し、Ubuntu の init.scope・system.slice・user.slice とその配下まで凍結することがあります（06PC の Docker Desktop 4.27.1 で、SlackLogger 全体が約 2 時間 24 分止まった。Docker の init.log に "freezing cgroup /sys/fs/cgroup/system.slice/…" などの記録が残った）。

凍結したままの配布には、root でも入れません。直すには、**配布を一度終了して起動し直し、新しい配布の中から凍結を解除します**。

### 5.1 症状

- 診断の wsl.ssh と public.url が FAIL。公開側の `/api/v1/me` が 502。
- `ssh slacklogger-wsl` が "Connection timed out during banner exchange"（sshd は ssh.socket から起動されるため、systemd が凍結すると応答しない）。
- `wsl -d Ubuntu-24.04 -u root -- uptime` も応答しない（06PC では 60 秒で打ち切った）。
- `wsl -l -v` では Ubuntu-24.04 は Running のまま。VM の負荷は低い。
- 復旧スクリプトの `wsl-start` は「WSL は起動中（不要）」と判定し、他の手順は WSL に接続できないため判定できない。このスクリプトでは直せない。

### 5.2 見分け方

凍結したままの配布の中は読めないため、外から次の 3 点で判断します。

1. `wsl -l -v` で Ubuntu-24.04 が Running のまま。
2. VM の負荷が低い。
3. `ssh slacklogger-wsl` が "Connection timed out during banner exchange"。あわせて `wsl -d Ubuntu-24.04 -u root -- uptime` も返らない。

裏付けとして、Docker Desktop のログ（`%LOCALAPPDATA%\Docker\log` の下。`vm\init.log` と推定）に、止まった時刻の "freezing cgroup /sys/fs/cgroup/…" の行があれば、Resource Saver が原因です。Windows の PowerShell で探す例（読み取りのみ）:

```
Get-ChildItem "$env:LOCALAPPDATA\Docker\log" -Recurse -Filter init.log | Select-String -Pattern 'freezing cgroup' | Select-Object -Last 5
```

§5.3 の手順 1 で配布を起動し直した後は、中から確かめられます。

```
wsl -d Ubuntu-24.04 -u root -- cat /sys/fs/cgroup/init.scope/cgroup.freeze
wsl -d Ubuntu-24.04 -u root -- grep frozen /sys/fs/cgroup/system.slice/cgroup.events
```

1 つ目が `1`、2 つ目が `frozen 1` なら凍結しています。`systemctl` は "Failed to connect to bus" になります。

### 5.3 直し方（利用者の承認を得てから。Ubuntu 側の cgroup だけを対象にする）

06PC で行った手順です。

1. **配布を終了する。** Windows 側で `wsl --terminate Ubuntu-24.04`（約 60 秒で終了）。Keepalive のループが約 7 秒後に配布を起動し直す。`wsl --shutdown` は使わない（別の人の `Ubuntu` と docker-desktop も止まる）。
2. **新しい配布に root で入れることを確かめる。** 新しい配布の systemd は、凍結したままの init.scope に入って止まる。一方、`wsl -d Ubuntu-24.04 -u root -- …` で起動したシェルはルートの cgroup（`/proc/self/cgroup` が `0::/`）にいて凍結されないので、コマンドは通る。ただし "CreateLoginSession: Timed out waiting for user session for uid=0" が出て、毎回数秒待たされる。
3. **凍結を解除する。** `/sys/fs/cgroup` の init.scope、system.slice、user.slice とその配下、トップの `*.mount` のうち、`cgroup.freeze` が 1 のものに 0 を書く。Docker 側の cgroup（docker、kubepods、podruntime、01-docker など）には触らない。
   - 上位だけでは足りない。06PC では上位の 6 件（init.scope、system.slice、user.slice、トップの `*.mount`）に加え、配下に前回の起動から残った `cgroup.freeze=1` が 39 件あった。配下を解除しないと、modprobe@ などのジョブが止まったまま残る（`systemctl list-jobs` で running のまま）。下の台本は配下まで解除する。

**送り方（NixOS から ssh 経由。base64 で送る。06PC で動いた形）**

Windows 側の ssh の既定のシェルは cmd です。`|`、`>`、`'` をそのまま渡すと cmd が解釈して壊れます。台本を base64 にすると、送る文字は英数字と `+/=` だけになり、cmd の解釈を受けません。

1. NixOS で台本を作る（例: `~/thaw-ubuntu-cgroups.sh`。リポジトリの外）。

   ```sh
   # Ubuntu（systemd）側の cgroup の凍結を一覧・解除する。Docker 側には触らない。
   # 使い方: sh -s check（一覧だけ。既定）／ sh -s apply（凍結しているものに 0 を書く）
   mode=${1:-check}
   cd /sys/fs/cgroup || exit 2
   n=0
   for f in *.mount/cgroup.freeze $(find init.scope system.slice user.slice -name cgroup.freeze); do
     [ -f "$f" ] || continue
     [ "$(cat "$f")" = 1 ] || continue
     n=$((n+1))
     if [ "$mode" = apply ]; then
       echo 0 > "$f" && printf 'thawed %s\n' "$f"
     else
       printf 'frozen %s\n' "$f"
     fi
   done
   echo "count=$n mode=$mode"
   ```

2. 一覧（check）を見てから、解除（apply）し、もう一度 check する。

   ```sh
   B64=$(base64 -w0 ~/thaw-ubuntu-cgroups.sh)
   ssh -n slacklogger-win "wsl -d Ubuntu-24.04 -u root -- sh -c \"echo $B64 | base64 -d | sh -s check\""
   ssh -n slacklogger-win "wsl -d Ubuntu-24.04 -u root -- sh -c \"echo $B64 | base64 -d | sh -s apply\""
   ssh -n slacklogger-win "wsl -d Ubuntu-24.04 -u root -- sh -c \"echo $B64 | base64 -d | sh -s check\""
   ```

   Windows 側に届く文字列は、11-08 に本番で動いた `wsl -d Ubuntu-24.04 -u root -- sh -c "echo <base64> | base64 -d | sh"` と同じ形です（台本への引数の check・apply だけが違う。英数字なので cmd の解釈を受けない）。最後の check が `count=0` なら完了です。

**別の送り方（Windows の PowerShell で直接。本番では未試験）**

`--` の後ろは、Ubuntu 側の既定のシェル（root は bash）がもう一度解釈します（`--exec` を付けない場合）。そのため、次の 1 行は `$` と `"` を使わない形にしてあります。PowerShell では `'…'` で、cmd では `"…"` で囲みます。偽の cgroup の木（GNU の find・grep・xargs、dash と bash）では動作を確かめましたが、本番の Windows では試していません。

一覧だけ（変更しない）:

```
wsl -d Ubuntu-24.04 -u root -- sh -c 'cd /sys/fs/cgroup; find init.scope system.slice user.slice *.mount -name cgroup.freeze -print0 | xargs -0 grep -lx 1'
```

解除（最後に残りの件数を出す。0 なら完了）:

```
wsl -d Ubuntu-24.04 -u root -- sh -c 'cd /sys/fs/cgroup; find init.scope system.slice user.slice *.mount -name cgroup.freeze -print0 | xargs -0 grep -lZx 1 > /run/frozen-cgroups.list; echo 0 | xargs -0 -r -a /run/frozen-cgroups.list tee > /dev/null; find init.scope system.slice user.slice *.mount -name cgroup.freeze -print0 | xargs -0 grep -lx 1 | wc -l'
```

### 5.4 確認

1. 解除の後、06PC では約 6 秒で systemd が running になり、system unit と user unit がすべて自動で起動した。postgres は不正な停止から自動で回復した。
2. `wsl -d Ubuntu-24.04 -u root -- systemctl is-system-running` が `running`（`degraded` なら failed の unit を確認する。failed が `getty@tty1` だけなら、WSL では想定内として扱う。診断スクリプトは `is-system-running` を判定に使わない）。`systemctl list-jobs` に止まったままのジョブが無い（残っていれば、配下の凍結の解除漏れを疑い、check をやり直す）。
3. 診断（NixOS）: wsl.ssh、wsl.system、wsl.user、public.url が OK。公開側の `/` が 200、`/api/v1/me` が 401。
4. collector.round は、しばらく FAIL のまま残ることがある。collector は処理すべきレーンが無い間はラウンドを記録しないため、06PC では解除の後も約 15 分 FAIL だった。collector が active なら、時間をおいて再診断する。
5. 止まったままの unit があれば §3 の順で起動する。
6. 停止の時刻、解除した件数、結果を `.local-notes/` の日付付きのメモに残す。

### 5.5 効かない操作・避ける操作

- 凍結したままの配布に `wsl -u root -- …` で入ろうとしても返らない。先に §5.3 の手順 1（`wsl --terminate`）が要る。
- `wsl --terminate Ubuntu-24.04` だけでは直らない。Keepalive が起動し直した新しい配布でも、systemd は凍結したままの init.scope に入って止まる（`systemctl` は "Failed to connect to bus"、`/proc/1/stack` は get_signal）。cgroup の木は VM と一緒に残るため、解除（手順 3）まで行う。
- `wsl --shutdown` は別の人の `Ubuntu` と docker-desktop も止めるので使わない。
- Docker 側の cgroup の凍結は解除しない（Docker Desktop の動作に任せる）。

### 5.6 恒久対策

06PC では、利用者が Docker Desktop の Resource Saver を画面で無効にしました（`settings.json` の `useResourceSaver` が false）。07PC の Docker Desktop（4.97.0）は設定が既定のままで、公式の説明では WSL 2 では自動で無効です。Docker Desktop の更新や設定の初期化で有効に戻る可能性があるので、更新の後は設定を確かめます。Windows 側での凍結の自動検知と解除は未決です。

## 6. 計画停止（PC 全体を止める前）

PC 全体を止める作業（Windows の再起動、WSL の停止）の手順です。台本は Git 管理外で、07PC には置いていません。作るときは、中身と対象を確かめます。

- 事前: 収集許可と参加情報の期限が停止中に切れないかを確かめる。07PC の別の利用者（別の人）に知らせ、合意を取る。
- 段階 1（WSL 内、slackdev）: 収集を要約行の直後に止める → user unit を web → tunnel → avatars → membership → directory の順に止める → DB の静止を確かめる → DB をバックアップする。
- 段階 2（Windows から root）: collector の停止を確かめる → postgres → bao → capacity の順に止める。
- DB のバックアップは age で暗号化し、秘密鍵は WSL に置かない（NixOS で鍵を作り、WSL には公開鍵だけを置く）。平文のダンプを WSL に残さない（`docs/recovery.md`）。
- 復旧: Windows にログオンすると Keepalive が WSL を起動し、unit は自動で起動する（07PC は自動ログオンが設定されている。再起動からの復帰は未確認）。§7 の確認を行う。
- 停止中も Slack 側の約 90 日の表示の端は進む。保存の最古が端に近いチャンネルは、復旧後に優先して確かめる。

## 7. 確認（起動後・読み取りのみ）

- 診断の終了コードが 0、または既知の WARN だけ。
- 各 unit が active、`NRestarts` が増えていない、直近 10 分の error が 0 件。
- 停止が 10 分の区切りをまたぐと、飛んだ自動登録の回が起動の直後に走り、DB の受け付け開始より前なら `db_read_failed` で 1 回失敗することがある。次の回が成功すれば対応は要らない。
- 容量監視の `stop_reason` が `null`、C: の空きが下限を上回る。
- 公開 URL: `/` が 200、`/api/v1/me` が 401。
- 収集: 直近の要約行が出ている（内容は表示しない）。
- ログイン画面が表示されること。本人のログインは利用者が行う。

結果は、正常・異常・未確認を区別して記録します。

## 8. 中断条件

次のいずれかに当たったら、起動を止めて利用者へ報告します。

- root の操作や Windows 側の操作が必要で、承認がない。
- 設定・実行ファイル・トークンファイルが存在しない、またはハッシュが一致しない。
- DB が接続を受け付けない。
- C: の空きが下限を上回らない。
- unit が起動直後に終了を繰り返す（`NRestarts` の増加）。
- 停止原因が特定できない。
- 公開収集が、鮮度切れなどを理由に起動を拒否する。

## 9. 記録

- 停止原因（stop_reason の有無、凍結の有無、停止時刻、直前の error の件数）と、復旧の結果（各 unit の状態）を `.local-notes/` の日付付きのメモに残す。
- 記録に、秘密、接続文字列、トークン、Slack の本文、チャンネル名、ID、URL を含めない。
