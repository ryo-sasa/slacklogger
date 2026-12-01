# SlackLogger 停止時の診断と復旧（recovery playbook）

障害時の入口です。診断で症状を分け、該当する手順へ進みます。起動順と原因別の詳細は `docs/ops/restart-after-wsl-or-capacity-stop.md`、常駐の仕組みは `docs/ops/persistent-services-and-keepalive.md` です。一時的な状態（停止中の timer、実行中のバンドル、窓の一時措置など）は書きません。現在の状態は `.local-notes/CURRENT.md` を参照してください。

対象は、07PC の WSL 上の公開収集（collector）、公開 Web（web と tunnel）、収集許可（admission）、参加情報（membership）、WSL と Windows の常駐です。添付の取得（`docs/ops/attachment-download-runbook.md`）は対象外です。`scripts/recovery/recovery.py` は D0 の暗号化バックアップ用で、本件には使いません。

ID・チャンネル名・UUID・接続文字列・トークン・メッセージ本文は書きません。推測は「推測」と書きます。

## 1. まず実行する（最短ルート）

1. 診断する（NixOS から、読み取りのみ。35 項目）。
   `cd ~/src/slacklogger && python3 -B scripts/ops/slacklogger_health.py`
   終了コードは 0 = 全て OK、1 = WARN または UNKNOWN あり、2 = FAIL あり。`--json`、`--only <接頭辞>` が使える。
   接続先の既定は `slacklogger-win`・`slacklogger-wsl`（07PC）。別の接続先を診断するときは `--win-host <別名> --wsl-host <別名>` を付ける。診断の「次:」のコマンドと、復旧の計画の 2 行目（接続先）に、同じ接続先が出る。復旧にも同じ引数を付ける。
2. FAIL と WARN の項目を「2. 症状別の早見表」で探す。各項目の「次:」に、次のコマンドが出る。
3. 計画だけを見る（既定は dry-run。何も実行しない）。
   `python3 -B scripts/ops/slacklogger_recover.py --step wsl-start`
4. Tier1（承認不要）は `--apply` を付けて実行する。
   `python3 -B scripts/ops/slacklogger_recover.py --step wsl-start --apply`
   `python3 -B scripts/ops/slacklogger_recover.py --step user-units --apply`
5. Tier2（本番の状態を変える）は、診断の結果と本書の手順で計画を利用者に説明し、利用者本人の回答の文言をそのまま `--i-have-user-approval "<文言>"` に渡す。文言がない、または「承認済み」のような定型語だけの場合は拒否される（終了コード 3）。Tier2 は計画の表示（`--apply` なし）にも承認の文言が要る（プログラムの仕様）。
   `python3 -B scripts/ops/slacklogger_recover.py --tier 2 --step system-start --i-have-user-approval "<文言>"`（計画の表示）
   `python3 -B scripts/ops/slacklogger_recover.py --tier 2 --step system-start --i-have-user-approval "<文言>" --apply`（実行）
6. 再診断し、結果と時刻を `.local-notes/` の日付付きのメモに残す（秘密は書かない）。

win.wsl が OK（Running）なのに wsl.ssh と public.url が FAIL の場合は、復旧スクリプトでは直りません。Docker Desktop による cgroup の凍結を疑い、`docs/ops/restart-after-wsl-or-capacity-stop.md` §5 へ進みます。

本番操作は 1 つの担当だけが行います。利用者の明示の承認なしに本番を変えません。共有 PC 全体の停止・再起動はしません。

## 2. 症状別の早見表

| 症状 | まず見る（診断の項目） | 原因の見分け方 | 復旧 | 承認 |
| --- | --- | --- | --- | --- |
| WSL が停止している | win.wsl、win.tasks | win.wsl が FAIL（Running でない） | `--step wsl-start --apply` | Tier1 |
| 公開 URL が 502、WSL に ssh できない（banner exchange のタイムアウト）、`wsl -l -v` は Running | win.wsl、wsl.ssh、public.url | win.wsl は OK、wsl.ssh と public.url が FAIL。VM の負荷は低く、`wsl -u root -- uptime` も返らない。Docker の init.log に "freezing cgroup" | cgroup の凍結の解除（restart-after §5） | 利用者の承認（手動、Tier3） |
| 公開 URL が 502（WSL には入れる） | public.url | hint が web なら web の停止、tunnel ならトンネルの未接続、edge なら Cloudflare 側か経路 | web・tunnel は `--step user-units --apply`。edge は利用者が Cloudflare 側を確認 | Tier1。edge は利用者 |
| トンネルだけ切れている（web は正常） | wsl.tunnel | cloudflared の ready が 200 以外 | `--step user-units --apply` | Tier1 |
| WSL 起動後に user unit が止まっている | wsl.user | 定義ファイルがあれば起動できる。無ければ作り直しが要る | `--step user-units --apply`。定義が無いものは restart-after §3.2 | Tier1。定義なしは利用者 |
| system unit が止まっている | wsl.system | 止まっている unit（bao・postgres・capacity・collector） | `--tier 2 --step system-start` | Tier2 |
| C: の空きが少ない、pgdata・合計が上限に近い、または容量監視が停止 | wsl.capacity、wsl.attachment_store | c_free_gib、pgdata と合計の大きさと上限、stop_reason の有無、添付の置き場の大きさ | 停止は restart-after §4。上限の変更は capacity-monitor-update。削除は対象を示して承認を得てから | Tier3 |
| unit は active で最新ラウンドも出ているが、投稿が増えない（turn が失敗し続ける） | collector.turns、collector.round | collector.turns が WARN・FAIL（最後の成功からの経過と、その間の失敗の回数）。collector.round は OK のまま。失敗の区分は journal の `turn_failed` の行に出る | 区分を確かめ、直前に配置・変更した実行ファイル、設定、token を確認（§3.8、staged-rollout §4 の 6） | 原因による（配置・設定の変更は承認が要る） |
| 観測レーンが blocked で、遅れが日ごとに増える | collector.observation、collector.lag | collector.observation が WARN・FAIL（理由別の件数と最大の遅れ）。理由が `store_uncertain` なら、自動でも `--retry-blocked` でも戻らない | `--reissue-blocked-observation` による取り直し（§4.7）。`store_uncertain` 以外は理由を確認してから | 承認（手作業） |
| 最新投稿が止まっている | collector.round、collector.turns、collector.lanes | collector.round は unit が active でないとき FAIL、最新ラウンドから 45 分超で WARN（§3.8）。turn の失敗は collector.turns。blocked・failed の件数は collector.lanes | system-start、収集許可の確認（§4.5）、§3.8 | Tier2 |
| ログインできるがチャンネルが空 | db.membership、collector.lanes、db.admission | 参加情報の期限切れか、収集の停止 | 参加情報は membership unit の確認。収集は §4 | 利用者 |
| 収集許可の警告、または期限切れ | db.admission | 残り時間の段階（72h・24h・6h・切れ） | 自動延長の結果を確認し、必要なら手動の更新（§4.5） | Tier2 |
| 参加情報の鮮度が WARN | db.membership | 残りが 12 時間以下（正常は 24 時間以上） | membership unit の状態（`--only wsl.user`）。再同期は利用者の判断 | 利用者 |
| 利用者登録（directory）の鮮度が WARN・FAIL | db.directory | 残りが 72 時間以下（正常は 90 時間以上）で WARN、24 時間以下で FAIL。unit が active でも更新が失敗し続けることがある（§3.11） | `--only wsl.user` で slacklogger-team-directory の状態。原因は設定・実行ファイル・token を確認 | 利用者 |
| 添付が Web に出なくなった | db.attachment_retirements | 収集が添付の行を戻し、保存済みに戻っていない添付があると WARN。本体と台帳は消えない | 本体を消す処理は動かさない。次の取り込みで公開し直す。残る場合は[添付の保存と配信の反映](attachment-storage-runbook.md) §8 | 確認のみ |
| 添付の台帳の読み戻しが古い | db.attachment_ledger | 読み戻しの記録が無い行があるか、15 日を超えて読み戻していない行があると WARN。保留の理由ごとの件数も出す。表が無い間は OK | 暗号化保存の週次の照合（attachments.store_verify）の結果を確認する | 確認のみ |
| 添付の日次取得が止まっている | attachments.fetch | 最後の成功から 2 日超で WARN、4 日超で FAIL。timer の状態と、その後の失敗の回数（§3.10） | `systemctl --user status slack-attachment-db-refresh.service`。手動の実行は承認後 | 確認のみ |
| 暗号化保存の送り・写し・週次の照合が止まっている | attachments.send・attachments.store_copy・attachments.store_verify | 送りと写しは最後の成功から 2 日超で WARN、4 日超で FAIL。週次の照合は 8 日超と 15 日超。直近 14 日の失敗の回数も出す。timer の unit が無く実行の記録も無い間は OK | `journalctl --user -u <unit>.service`。件数と区分だけが出る。手順は[添付の保存と配信の反映](attachment-storage-runbook.md)。手動の実行は承認後 | 確認のみ |
| NixOS の添付の置き場の空きが少ない | attachments.disk | 60 GiB を下回ると WARN、50 GiB を下回ると FAIL。取得は 50 GiB を下回ると止まる | 取得・暗号化の出力・写しの大きさを確認し、進め方を利用者と決める。添付を消す操作は承認後 | 利用者 |
| WSL と NixOS の時計がずれている | wsl.clock | 差が 30 秒超で WARN、5 分超で FAIL（§3.12） | 時刻を並べて読む。合わせ直しは利用者の承認後 | 利用者 |
| DB の項目がすべて不明、または読み取り専用の接続の WARN | db.readonly | 接続の設定が無い・接続できない、ロールの属性や所属が違う（DB の項目は不明）。書き込みの権限がある、`default_transaction_read_only` が on でない（DB の項目は読む） | 権限の検査（`docs/ops/readonly-db-role.md` §6）。DB の停止なら wsl.system を先に見る。作成・付け直しは承認後 | 検査は不要。直すのは利用者 |
| WSL の自動更新の後の WARN | wsl.updates | `/var/run/reboot-required` がある、`apt-daily-upgrade.timer` が止まっている、直近 7 日の自動更新にエラーがある（§3.13） | `/var/log/apt/history.log` を読む。再起動は利用者の承認後 | 利用者 |
| 絵文字の毎日の取得が止まっている・失敗している | wsl.custom_emoji | timer の停止か無効、直近の実行の失敗、一覧の更新から 30 時間超で WARN。保存済みの絵文字の表示は続く | `journalctl --user -u slacklogger-custom-emoji.service`。件数と区分だけが出る。手動の実行は承認後 | 確認のみ |
| 資源ログが更新されない | resource.log | 最終追記からの経過秒 | 利用者が WSL の資源ログの timer を確認 | 確認のみ |

## 3. 停止原因別の整理

### 3.1 WSL の停止（Keepalive の終了、Windows の再起動）

- 発生条件: Keepalive の wsl.exe（ラッパーを含む）が終わり、約 15 秒後に Ubuntu が止まる（06PC では 0xC000013A で終わる記録がある。原因は未確定。`docs/ops/persistent-services-and-keepalive.md` §5.4）。Windows の再起動（07PC は隔週月曜 03:00 と Update）。別の人が `wsl --shutdown` を実行したとき。
- 影響: WSL 内の system unit、user unit、公開 Web、収集がすべて止まる。
- 自動の復帰: Keepalive のラッパーが 3 秒後に wsl.exe を再実行する。ラッパーごと終わった場合は、Task Scheduler の 5 分ごとのトリガーが Keepalive を起動し直す（最大約 5 分。`docs/ops/persistent-services-and-keepalive.md` §5.1）。WSL が起動すれば unit は自動で起動する。`wsl --terminate Ubuntu-24.04` からは約 46 秒で収集まで戻る。Windows の再起動の後は、自動ログオンとログオン時トリガーで戻る見込み（未確認。`docs/ops/persistent-services-and-keepalive.md` §5.2）。
- 検知: 診断の win.wsl（FAIL）と win.tasks（Keepalive の State とループ）。
- 復旧: 自動で戻らなければ Tier1 の `wsl-start`、続いて `user-units`。

### 3.2 user unit の停止

- 5 本とも永続 unit（2026-10-21 に web も永続を確認）。WSL の再起動では消えない。
- 検知: 診断の wsl.user（source が persistent か、定義ファイルの有無）。
- 復旧: `--step user-units --apply`。定義ファイルが無い場合は restart-after §3.2（Tier3、承認）。

### 3.3 収集許可（admission）の期限切れ

- 発生条件: 各行の fresh_until を過ぎる。WSL の user timer（slacklogger-admission-renew、毎日 03:30 JST）が、最も早い期限の残りが 4 日以内のときに 7 日延長する（`docs/ops/admission-auto-renew.md`）。timer が止まっている、または延長が失敗すると切れる。
- 影響: 期限切れの後、各チャンネルの次の開始枠で blocked になる（2026-10-21 12:02 に失効し、12:04 から blocked が増えた）。
- 検知: 診断の db.admission（残り時間、期限切れ件数）と collector.lanes。
- 復旧: 自動延長のログを確かめる。手動の更新は §4.5。

### 3.4 参加情報（membership）の期限切れ

- 発生条件: 同期が周期（48 時間）どおりに終わらない。有効期間は 72 時間。
- 影響: 該当チャンネルが閲覧できなくなる（fail-closed）。
- 検知: 診断の db.membership。残り 12 時間以下で WARN、0 以下で FAIL。
- 復旧: membership unit の状態を確かめる。再同期は `docs/slack-membership-sync.md` に従い、利用者の判断で行う。

### 3.5 容量（C:）の下限割れ

- 発生条件: C: の空きが容量監視の下限（`c_floor_reserve`、約 10.4 GiB）を下回る。
- 影響: 容量監視が `stop_reason` を書いて止まり、BindsTo により bao・postgres・collector も止まる。DB を使う user unit も失敗する。
- 検知: 診断の wsl.capacity。C: の空きが 50 GiB 未満で WARN。
- 復旧: restart-after §4。削除は利用者の承認を得て、対象を示してから行う。

### 3.6 DB（postgres）と Vault（bao）の起動失敗

- 依存は capacity → bao → postgres（restart-after §3.1）。
- 影響: DB に接続できず、directory・membership・avatars が起動しない（`pg_isready` の待ちは最大 10 分）。
- 検知: 診断の wsl.system と `NRestarts` の増加。
- 復旧: `--tier 2 --step system-start`。同じ失敗が 2 回続いたら、再起動を繰り返さず利用者に報告する。unseal の鍵やパスワードは表示しない。

### 3.7 cloudflared（トンネル）の切断、公開 URL の 502

- 発生条件: トンネルのプロセスの停止、ネットワークの断、Cloudflare 側の問題。
- 検知: 診断の public.url（hint）と wsl.tunnel。
- 復旧: web と tunnel の user unit を起動（Tier1）。Cloudflare 側（Worker・Tunnel の設定）は利用者が確認する。トンネルのトークンは表示しない。

### 3.8 collector の blocked と failed

- blocked は観測レーンと補完レーンで分けて見る。どちらも自動では戻らない（レーン単位）。診断は、collector.lanes が両方の件数を、collector.observation が観測の理由別の件数と最大の遅れを出す。
  - 補完: 大半は、Slack の応答の `is_limited` による `source_limited` の可能性がある（推定。2026-11-08 のレビュー）。理由は `collector_channel_state` に残らず、診断は件数だけを出す。2026-10-30 の retry-blocked では、約 1 分ごとに再び blocked になった。retry-blocked（§4.6）を行う前に、効果の見込みを利用者と確かめる。補完の blocked だけなら collector.lanes の WARN のまま。
  - 観測: 理由は `collector_channel_state.state_json->'observation'->>'blocked'`。`store_uncertain` は、同じ受領記録で再評価して同じ理由に戻るため、`--retry-blocked` では戻らない。取り直し（§4.7）が要る。止まったレーンの遅れは日ごとに増え、collector.lag の最大値に出る。collector.observation は 1 件以上で WARN、最大の遅れが 30 日超（collector.lag の FAIL と同じ基準）で FAIL。90 日を超えた範囲は Slack から取れない。
  - collector.lag の「古い cutoff のまま待つレーン」は、blocked でなく、取得途中（continuation）で、cutoff が 1 周期（4 時間）より古いレーンだけ。次の周期に取り直すので待てば戻る。blocked のレーンは数えない。
- failed: 連続失敗は待ちを延ばしながら再試行する（60 秒から倍々、最大 1800 秒。`apps/slacklogger/src/public_collector_schedule.rs`）。最新の要約行の `failed_lanes_total` で見る。
- 要約行の `blocked`（そのラウンドの値）が 0 でも、`blocked_lanes_total` は残る。total を見る。
- turn が失敗し続ける（unit は active、ラウンドは回る）: 要約行は turn が 1 件以上あったラウンドだけに出るため、全 turn が失敗しても、最新ラウンドの時刻（collector.round）は新しいままになる。診断は collector.turns で見る（下の判定）。失敗の区分は journal の `slack-collect-public: turn_failed lane=<レーン> class=<区分>` の行で確かめ、直前に配置・変更したもの（実行ファイル、drop-in、設定、token の配置）を調べる。旧いバンドルに戻している場合は、ビルド元のディレクトリも確かめる（`docs/ops/staged-rollout-runbook.md` §4 の 6）。
  - 判定: 直近 3 時間のラウンド要約から、各 turn を成功（`observed` か `backfills` が 1）・失敗（`failed` が 1）・待ち（`not_due`、`pending`）・blocked に分ける。最後の成功からの経過と、その間の失敗の回数で判定する。成功が 30 分以上無く、その間の失敗が 5 回以上なら WARN、60 分以上なら FAIL。失敗が 5 回に満たなければ（待ちだけなら）OK。unit が active でないとき、記録を読めないときは UNKNOWN。
  - 閾値の根拠（06PC の通常運転 2026-11-12〜21、turn 7,550 件）: 成功の間隔は中央値 17 分、99% 点 34 分、最大 42 分。連続失敗は最大 5 回。成功が 30 分以上無く失敗が 5 回以上になったのは、失敗が 1 日 29〜808 回だった 11-17・18・19 だけ（5 分刻みの評価 2,796 回のうち 11 回、すべて WARN）。60 分以上になった例は無い。2026-11-21 の事故（全 turn が失敗）を同じ規則で再現すると、起動の 30 分後に WARN、60 分後に FAIL、最初の成功の約 1 分後に OK になる。
  - 再起動・追いつき: 再起動しても成功の履歴は切らない（直ったかどうかは最初の成功で判定する。再起動だけで OK に戻さない）。06PC の 60 回の再起動のうち、最初の成功までが 10 分以内だったのは 51 回（中央値 0 秒）。窓に成功が 1 件も無いときだけ、unit の起動時刻から数える（新しく配置した直後と長い停止の後は、起動から 30 分は判定しない）。追いつき中や 429 で待つ間は、失敗が増えなければ判定しない。
  - collector.round の判定: unit が active でないときだけ FAIL。最新ラウンドの時刻が 45 分より古ければ WARN。経過時間では FAIL にしない（Slack を読めているかは collector.turns が見る）。要約行は turn が 1 件以上あったラウンドだけに出るので、待ちだけの時間が続くと、動いていても行が出ない。
  - collector.round の閾値の根拠（journal のラウンド行の間隔。15 分ごとの診断を模擬。2026-11-25 に取得）: 06PC の通常運転 11-12〜21（行 7,535 件）で、間隔は 99% 点 1,019 秒、最大 2,034 秒。「最新ラウンドから 600 秒超」は診断 940 回のうち 320 回（34%）、1,800 秒超は 1 回、2,700 秒超は 0 回。07PC の 11-21 23:40 以降（行 406 件）は、99% 点 1,041 秒、最大 2,033 秒で、600 秒超は 341 回のうち 139 回（41%）、2,700 秒超は 0 回。600 秒の WARN は 11-22〜25 の通知 113 件のうち 78 件を占めた。45 分（2,700 秒）は最大の間隔の約 1.3 倍で、成功 turn の間隔の最大 42 分より長い。
  - `failed_lanes_total`（失敗が続くレーンの数）は、回復すると 1 レーンずつ減る（2026-11-21 の回復では約 20 分で 15 から 7）ため、判定に使わず、メッセージに添える。

### 3.9 Docker Desktop の Resource Saver による cgroup の凍結

- 発生条件: Docker Desktop（同じ WSL の VM を使う）の Resource Saver が、VM 全体の cgroup を凍結する。Ubuntu の init.scope・system.slice・user.slice とその配下まで凍結され、SlackLogger 全体が止まる（06PC の Docker Desktop 4.27.1 で約 2 時間 24 分止まった）。
- 症状: wsl.ssh が "Connection timed out during banner exchange"、`/api/v1/me` が 502、`wsl -d Ubuntu-24.04 -u root -- uptime` も返らない（凍結したままの配布には root でも入れない）。
- 見分け方: `wsl -l -v` は Running のまま、VM の負荷は低い、ssh は "Connection timed out during banner exchange" の 3 点。裏付けは Docker Desktop のログ（`%LOCALAPPDATA%\Docker\log` の下。`vm\init.log` と推定）の "freezing cgroup /sys/fs/cgroup/…" の行。
- 直し方（restart-after §5.3）: (1) Windows 側で `wsl --terminate Ubuntu-24.04`（約 60 秒）。Keepalive のループが約 7 秒後に配布を起動し直す。(2) 新しい配布の systemd は凍結したままの init.scope で止まるが、`wsl -u root -- …` のシェルはルートの cgroup にいて凍結されないので入れる（"CreateLoginSession: Timed out …" で数秒待たされる）。(3) Ubuntu 側の cgroup の `cgroup.freeze` を 0 にする。上位の 6 件だけでなく、配下に残った `cgroup.freeze=1` も解除する（11-08 は配下に 39 件。残すと modprobe@ などのジョブが止まったまま）。Docker 側には触らない。送り方は NixOS から base64（11-08 に本番で動いた形）。
- 解除の後: 11-08 は約 6 秒で systemd が running になり、全 unit が自動で起動した（postgres は不正な停止から自動で回復）。collector.round は、処理すべきレーンが無い間は記録されないため、しばらく古いままになる（45 分超で WARN）。時間をおいて再診断する。
- `wsl --shutdown` は docker-desktop も止めるので使わない。
- 復旧スクリプトはこの原因を扱わない（`wsl-start` は「起動中」と判定する）。
- 恒久対策: 06PC では Resource Saver を設定で無効にした（restart-after §5.6）。07PC の Docker Desktop（4.97.0）は設定が既定のまま。Docker Desktop が更新されたら、設定を確かめる。

### 3.10 添付の取得

- 対象: NixOS の `slack-attachment-db-refresh.timer`（毎日 05 時台）が `~/slack-attachments/code/refresh_from_db.sh` を実行し、収集の DB に記録された未取得の添付を取る（実行は約 3 分、上限 6 時間）。Slack の無料プランは 90 日を過ぎた添付を返さないので、止まったまま放置しない。
- 検知: 診断の attachments.fetch。NixOS の user journal から、`slack-attachment-db-refresh.service` の systemd の行（`Finished` が成功、`Failed to start` が失敗）だけを読み、最後の成功からの経過で判定する。2 日超で WARN、4 日超または直近 14 日に成功が無いと FAIL。timer が active でなければ、経過が短くても WARN。
- 閾値の根拠: timer は日次なので、正常時の経過は 1 日前後（最長で約 1 日と 6 時間）。2 日超は 1 回以上の取りこぼし、4 日超は 3 回以上の取りこぼし。90 日の期限までは余裕があるが、気づかないまま日が過ぎないように 4 日で FAIL にして人が見る。
- 復旧: `systemctl --user status slack-attachment-db-refresh.service slack-attachment-db-refresh.timer`、`journalctl --user -u slack-attachment-db-refresh.service --since -3days`（件数と結果だけが出る）で原因を見る。手動の実行は利用者の承認後。手順は `docs/ops/attachment-download-runbook.md`。
- `slack-attachment-fetcher.service`（取得本体）は手動の起動用で、timer に入っていない。日次の実行は refresh_from_db.sh が fetcher.py を呼ぶ。
- `slack-attachment-monitor.timer`（30 分ごと）は取得の状態を `~/slack-attachments/monitor/last_check.json` に判定する（ok / warn / critical）。通知には入っていない。

### 3.11 利用者登録（directory）の鮮度

- 発生条件: 利用者登録（`slacklogger-team-directory`）の更新が周期（6 時間）どおりに終わらない。有効期間は 96 時間。
- 影響: 期限が切れると、新規ログインとセッションの検証が止まる（fail-closed）。unit は active のまま更新だけが失敗し続けることがあり、unit の出力は残らない。
- 検知: 診断の db.directory。directory の unit の ExecStart の `--config` が指す DB 接続で、`workspace_directory_state`（有効な行）と `workspace_directory_accounts`（ログインできる利用者）の残り時間と期限切れの件数だけを読む（`BEGIN READ ONLY`）。残り 72 時間以下で WARN、24 時間以下で FAIL、期限切れや行が 0 件も FAIL。
- 閾値の根拠: 周期 6 時間・有効 96 時間なので、正常時の残りは 90〜96 時間。72 時間以下は最後の成功から 24 時間以上（4 回分）、24 時間以下は 72 時間以上たっている。
- 復旧: `python3 -B scripts/ops/slacklogger_health.py --only wsl.user` で unit の状態を確かめる。原因は直前に変えた実行ファイル・設定・token の配置を見る。設定や再起動は利用者の承認後（`docs/slack-login.md`）。

### 3.12 WSL と NixOS の時計のずれ

- 発生条件: WSL の時計が合っていない。07PC は Windows の時刻同期（W32Time）が止まっていて、WSL も chrony・timesyncd を動かしていない。
- 影響: journal・DB の期限（admission・membership・directory）・収集の経過の計算が、NixOS の診断の判定と食い違う。
- 検知: 診断の wsl.clock。WSL の診断スクリプトの最初と最後の `date +%s` を、ssh の前後に NixOS で読んだ時刻で挟み、WSL が進んでいる秒数の範囲を出す。範囲の全体が 30 秒を超えたときだけ WARN、5 分超で FAIL。接続が遅いと範囲が広がり、小さなずれは見えにくくなる。
- 復旧: `ssh slacklogger-wsl 'date -u +%FT%TZ'; date -u +%FT%TZ` で並べて読む。`ssh slacklogger-win 'w32tm /query /status'` で Windows 側の同期を読める。時刻の合わせ直しは利用者の承認後。

### 3.13 07PC の WSL の自動更新（unattended-upgrades）

- 発生条件: unattended-upgrades が Ubuntu の更新を毎日入れる。更新したライブラリは、動いているプロセスには再起動まで反映されない。
- 検知: 診断の wsl.updates。root を使わず、`/var/log/apt/history.log` と `history.log.1.gz`、`/var/run/reboot-required` の有無、`apt-daily-upgrade.timer` の状態を読む。直近の自動更新の時刻と件数を出し、reboot-required がある、timer が active でない、直近 7 日の自動更新にエラーがあるときは WARN。
- 限界: 07PC には `update-notifier-common` と `needrestart` が無い。`/var/run/reboot-required` は、このファイルを自分で作るパッケージ（apparmor、dbus など）の更新でだけできる。libc6 の更新ではできないことがある。古いライブラリを読み込んだままのプロセスは調べない。
- 復旧: 更新されたパッケージを読み、再起動が要るかを判断する。再起動は自分の WSL の `wsl --terminate Ubuntu-24.04` だけで、利用者の承認後（`docs/ops/restart-after-wsl-or-capacity-stop.md`）。

## 4. 復旧手順（段階別）

### 4.1 WSL の起動（Tier1）

- 条件: 診断の win.wsl が FAIL。Windows 機に接続できること。
- 実行: `python3 -B scripts/ops/slacklogger_recover.py --step wsl-start --apply`
- 中身: `ssh slacklogger-win 'schtasks /run /tn "\SlackLogger-WSL-Keepalive"'` を実行し、`wsl.exe --list --running` で Ubuntu-24.04 の起動を最大 180 秒待つ。
- 確認: 診断の win.wsl と wsl.ssh が OK。

### 4.2 user unit の起動（Tier1）

- 条件: user unit のいずれかが停止、かつ定義ファイルがある。
- 実行: `python3 -B scripts/ops/slacklogger_recover.py --step user-units --apply`
- 順序: directory → membership → avatars → web → tunnel。失敗したら、その時点で中断する。
- 確認: 診断の wsl.user が 5 本 active・永続定義。

### 4.3 system unit の起動（Tier2、root）

- 条件: system unit のいずれかが停止。容量監視が下限割れでないこと（下限割れの場合は起動しない）。
- 実行: `python3 -B scripts/ops/slacklogger_recover.py --tier 2 --step system-start --i-have-user-approval "<利用者の回答>" --apply`（まず `--apply` なしで計画を見る。計画の表示にも承認の文言が要る）
- 中身: `ssh slacklogger-win 'wsl -d Ubuntu-24.04 -u root -- systemctl start <unit>'` を、止まっている unit について bao → postgres → capacity → collector の並びで行い、各段階で active を待つ（120 秒）。依存の順（capacity → bao → postgres → collector）とは並びが違うが、bao の起動で capacity も起動される見込み（要確認。restart-after §3.1）。
- 起動が拒否された場合（鮮度切れ、設定の不一致）は、自動で再試行しない。

### 4.4 容量（C:）の回復（Tier3、自動では行わない）

- restart-after §4 に従う。回復後に system-start（4.3）。

### 4.5 収集許可の手動更新（Tier2）

- 通常は自動延長（`docs/ops/admission-auto-renew.md`）。自動延長が使えないとき、または利用者が手動を選んだときに行う。Slack への呼び出しと DB の更新を伴うので、利用者の承認が要る。
- 手順は `docs/ops/admission-renewal-runbook.md` §5 が正。要点:
  1. 利用者の承認を得る（実 Slack への接続、DB の更新、退避を含む）。
  2. facts を取得し、`scripts/renew_public_admission.py` でリポジトリ外の 0700 の out ディレクトリに生成する（オフライン）。
  3. 生成された renewal-receipt.safe.json の validation が passed で、renewal_rows が対象件数と一致することを確かめる。
  4. dry-run（ROLLBACK で終わる）: `python3 -B scripts/ops/slacklogger_recover.py --tier 2 --step admission-dry --admission-dir <WSL の out ディレクトリ> --i-have-user-approval "<利用者の回答>" --apply`
  5. 承認を得てから apply（COMMIT）: `python3 -B scripts/ops/slacklogger_recover.py --tier 2 --step admission-apply --admission-dir <同じ> --i-have-user-approval "<利用者の回答>" --apply`。直近 24 時間に同じ out ディレクトリの dry-run の成功記録があるときだけ実行される。
  6. プログラムが収集許可を読み直し、残りが 72 時間を超えていることを確かめる。

### 4.6 blocked の解除（retry-blocked、Tier2）

- 前提: 収集許可が期限切れでない。collector が active。別の作業が retry-blocked・drop-in・収集許可を変えていない。§3.8 のとおり、効果の見込みを先に確かめる。観測の `store_uncertain` は戻らない（§4.7）。
- 計画の表示（`--apply` なし）は、戻る見込みで「必要」を分ける。観測の blocked が `store_uncertain` だけなら「必要: いいえ」で、指定しても実行しない（取り直しは §4.7）。補完の blocked だけ（観測は無いか `store_uncertain` のみ）なら「必要: いいえ、実行可能: はい」で、効果の見込みを確かめる案内を出す。観測に `store_uncertain` 以外の理由（または理由を読めないもの）があれば「必要: はい」。
- 実行: `python3 -B scripts/ops/slacklogger_recover.py --tier 2 --step retry-blocked --i-have-user-approval "<利用者の回答>" --apply`。「必要: いいえ、実行可能: はい」でも、`--step retry-blocked` を指定すれば実行する（利用者が効果の見込みを確かめた後）。
- 中身: 有効な ExecStart に `--retry-blocked` を付けた一時 drop-in（`/etc/systemd/system/slacklogger-k22-public-collector.service.d/90-retry-blocked-once.conf`）を置き、daemon-reload と再起動を行う。最初のラウンドの要約行（最大 15 分）を待ち、drop-in を消して、もう一度再起動して元の定義に戻す。
- 確認: 出力の blocked_lanes_total の前後の値。残りがある場合は、理由を利用者に報告する。

### 4.7 観測 blocked の取り直し（`--reissue-blocked-observation`、手作業）

- 対象: collector.observation が WARN・FAIL で、理由が `store_uncertain` のレーン。ほかの理由は、取り直しで直るかを先に確かめる（未確認）。
- 仕組み: `--reissue-blocked-observation <チャンネル UUID>`（繰り返し可、1 回に 32 件まで、`--retry-blocked` とは併用不可）は、止まった観測区間を、同じ終端・始端 1 マイクロ秒前の新しい区間に一度だけ置き換えて取り直す。古い区間の取り込み記録（旧 parser の保留など）は引き継がない（[収集](../collector.md)）。`slacklogger_recover.py` に手順は無い。
- 手順（root の操作。利用者の承認を工程ごとに得る）:
  1. 対象の UUID を得る（WSL、読み取り）。UUID は画面・会話・記録に出さず、drop-in の作成にだけ使う。
     ```
     U=$(grep '^DATABASE_URL=' ~/.config/slacklogger/public/public-collector.env | cut -d= -f2-)
     psql "$U" -X -q -t -A -c "BEGIN READ ONLY; SELECT c.channel_id FROM public_collector_schedule s CROSS JOIN LATERAL jsonb_array_elements(s.state_json->'targets') t JOIN collector_channel_state c ON c.workspace_id = s.workspace_id AND c.channel_id::text = t->>'channel_id' WHERE (t->'observation'->>'blocked')::boolean AND c.state_json->'observation'->>'blocked' = 'store_uncertain'; COMMIT;"
     ```
     件数と、`scripts/ops/collection_audit.sql` §2 のラベルとの対応で、対象を確かめる。
  2. 有効な ExecStart の末尾に `--reissue-blocked-observation <UUID>` を付けた一時 drop-in（例: `91-reissue-observation-once.conf`。形は §4.6 と同じで、`ExecStart=` を空にしてから 1 行）を置く。daemon-reload の後、collector を再起動する。
  3. 最初のラウンドの要約行の `blocked_lanes_total` と、診断の collector.observation の件数が減ることを確かめる。
  4. journal に `reissue_requested=<件数> schedule_unblocked=<件数>` と `observation window reissued` が出たら、drop-in を消して daemon-reload し、定義を元に戻す。指定は 1 回の起動で各レーンに 1 回だけ働くので、続けて再起動はしない。
- 確認: collector.observation が OK。collector.lag の最大の遅れが縮む（取り直した区間の件数に応じて追いつく）。同じ理由で再び止まったら、理由を利用者に報告して止める。

### 4.8 検証と記録

- 再診断: `python3 -B scripts/ops/slacklogger_health.py`
- 記録: 停止原因、実行した手順、結果（OK・WARN・FAIL）を `.local-notes/` の日付付きのメモに残す。秘密、ID、チャンネル名、本文は書かない。
- 復旧スクリプトの実行記録: `~/.local/state/slacklogger-ops/recover.log`（`--apply` のときだけ追記。JSON 行。秘密なし）。

## 5. 見張りと通知

- NixOS の user timer `slacklogger-notify.timer`（15 分ごと）が `scripts/ops/slacklogger_notify.py` を実行する。診断を JSON で取り、前回と比べて新しく悪化したものだけを hermes 経由で Matrix の部屋へ送る。unit の定義は NixOS の `~/.config/systemd/user/` にある（Git 管理外）。
- 通知の規則: WARN・FAIL の新規・悪化で通知。同じ区分が続く間は、WARN は件数・区分が変わったときだけ「変化」（時間では繰り返さない）、FAIL は 6 時間ごとに「継続中」。OK に戻ったら「復旧」。収集許可は段階（72h・24h・6h・切れ）が進んだときだけ。診断そのものが 2 回続けて使えないと「診断不能」。1 回の通知は最大 1 件。
  - 「変化」の比べ方: collector.lanes は観測 blocked と補完 blocked の件数、collector.observation は観測 blocked の理由別の件数、collector.lag は 7 日超・30 日超のレーン数。ほかの項目は、数字を除いた文言（区分）。経過時間・残り時間のように毎回変わる数字では通知しない。
  - 続いている WARN は、毎日の定時の通知の件数で分かる。
- 状態とログ: `~/.local/state/slacklogger-ops/`（0700）。
- 定時の通知: 毎日、朝 9 時台（JST）の最初の実行で 1 回、全体の区分と FAIL・WARN・不明の件数だけを送る（例: 「全体: WARN あり（FAIL 0 件、WARN 4 件、不明 0 件、全 35 項目）」）。診断を実行できなかったときも、理由の区分つきで送る。朝に来なければ、NixOS の timer・回線・hermes・Matrix のどれかが止まっている。9 時台に送れなかった日は、あとから補わない。`--heartbeat-hour` で時を変えられる（-1 で送らない）。
- 試し方: `python3 -B scripts/ops/slacklogger_notify.py --dry-run`（送らず、保存もしない）。
- 判定の段階: 観測レーンの blocked は、1 件以上で WARN、最大の遅れが 30 日超で FAIL（§3.8）。collector の turn は、成功が 30 分以上無く失敗が 5 回以上で WARN、60 分以上で FAIL（§3.8）。収集許可は残り 72 時間以内で WARN、24 時間以内で WARN、6 時間以内と切れで FAIL。参加情報は残り 12 時間以下で WARN、切れで FAIL。利用者登録（directory）は残り 72 時間以下で WARN、24 時間以下と切れで FAIL。collector の最新ラウンドは 45 分超で WARN、unit が active でないと FAIL。添付の日次取得は最後の成功から 2 日超で WARN、4 日超で FAIL。時計は WSL との差が 30 秒超で WARN、5 分超で FAIL。容量は C: の空きが 50 GiB 未満か、pgdata・合計が上限の 80% 超で WARN、下限未満か監視の停止で FAIL。添付の置き場は 100 GiB 超で WARN。
- 注意: blocked の WARN は件数が多いと常に出る（§3.8）。通知は件数が変わったときだけなので、「変化」の通知の件数の増減で判断する。
- Windows 側の Keepalive の状態は、診断の win.tasks が State とループで読み、通知は診断の結果から出る。

## 6. 障害の記録と教訓

| 日時（JST） | できごと |
| --- | --- |
| 2026-10-10 | WSLg のクラッシュの繰り返しでダンプが C: に溜まり、容量監視が停止。DB と収集も停止 |
| 2026-10-14 | system unit を bao → postgres の順で復旧（pg_tde の鍵のため bao が先） |
| 2026-10-15 | Windows Update の再起動で WSL が約 8 時間停止 |
| 2026-10-19、10-20 | Keepalive が 0xC000013A で終わり WSL が停止。10-20 に user unit の永続化、Keepalive の再起動設定、Watchdog を追加 |
| 2026-10-21 | 収集許可が 12:02 に失効し、blocked が増加。19 時台に手動で更新 |
| 2026-10-28 | Windows の再起動の後、unit が自動で起動したことを確認 |
| 2026-10-31〜11-01 | 計画的な全体停止（restart-after §6） |
| 2026-11-05〜11-07 | Keepalive の 0xC000013A による WSL の停止が繰り返す。11-06 に Keepalive をループ化。11-06 に Windows の再起動。11-07 15:3x〜16:13 にも停止 |
| 2026-11-08 07:23〜09:47 | Docker Desktop の Resource Saver が Ubuntu 側の cgroup まで凍結。`wsl --terminate` の後、上位 6 件と配下 39 件の cgroup.freeze を 0 にして復旧。unit は自動で起動 |

教訓:

- 期限は、人が見ていないと切れる。自動延長と通知を使い、通知の段階で確かめる。
- WSL の停止は繰り返す前提で、起動の手順を短くし、順序を固定する（診断と Tier1 の復旧）。
- 「WSL は Running なのに入れない」ことがある。`wsl -l -v` の Running だけで正常と判断しない。
- `wsl --terminate` や再起動だけで直らない停止がある。原因（凍結、容量）を確かめてから操作する。
- blocked は自動では戻らない。ただし、解除の操作が効かない種類もある。
- 手順書の記述は現況とずれる。手順を使う前に、診断で現況を確かめる。
- 1 つの停止が連鎖する（容量監視の停止が、BindsTo により DB と collector に波及する）。

## 7. 定期点検（週次）

- [ ] 診断の終了コードが 0、または既知の WARN だけ（補完の blocked の件数が前回から増えていないか。collector.observation は既知の WARN にしない）。
- [ ] 収集許可の残り時間。自動延長の直近の結果。
- [ ] 参加情報の残り時間（12 時間を切っていない）。利用者登録（directory）の残り時間（72 時間を切っていない。正常は 90 時間以上）。
- [ ] 添付の日次取得の最後の成功が 2 日以内。WSL と NixOS の時計の差が 30 秒以内。
- [ ] 毎朝 9 時台の定時の通知が届いている（来ない日があれば、通知の仕組みの停止を疑う）。
- [ ] C: の空き 50 GiB 以上と、容量監視の stop_reason が無いこと。
- [ ] win.tasks が OK（State=Running、ループと子の wsl.exe がある）で、直近 10 分以内に `keepalive-loop.log` の run exit が無いこと。
- [ ] user unit の source が persistent、`NRestarts` が増えていない。linger が yes。
- [ ] 公開 URL（`/` が 200、`/api/v1/me` が 401）。
- [ ] 資源ログの最終追記が 5 分以内。
- [ ] NixOS の slacklogger-notify.timer が動いている（`systemctl --user list-timers`）。
- [ ] 手順の試験: `python3 -B -m unittest discover -s tests/ops -p 'test_*.py'` が全件 OK。
- [ ] 未整備: 定期の全体バックアップと、別の場所への保管（見当たらない。利用者の判断）。

## 8. 連絡とエスカレーション

- 利用者への報告は、結論から短く書く。状態（OK・WARN・FAIL）と、承認が要る手順を示す。
- 承認は利用者本人に質問して得る。回答の文言をそのまま `--i-have-user-approval` に渡し、記録する。転送された「承認済み」は効かない。
- 次の場合は、実行せずに利用者へ報告する:
  - Windows 側の再起動や、root の操作が必要（パスワードの入力を含む）。
  - 容量の削除、DB の変更、設定の変更、再デプロイが必要。
  - 同じ原因で 2 回以上止まった。
  - 診断が UNKNOWN のまま（Windows 機の電源・ネットワーク・ssh 鍵を確認する）。
  - 別の作業が同じ対象（retry-blocked、drop-in、収集許可）を変えている可能性がある。

## 9. 未検証点と推測

- 0xC000013A の発生源、自動ログオンの動作、Keepalive の wsl.exe が 2 プロセス見える理由は未確定。
- ループ化の後の Keepalive タスクの設定は要確認（`docs/ops/persistent-services-and-keepalive.md` §5.1）。
- system-start の並び（bao が先）で capacity が依存により先に起動されるかは要確認。
- 凍結の解除は、NixOS から base64 で送る形が 11-08 に本番で動いた。PowerShell の 1 行版（restart-after §5.3）は本番では未試験。
- retry-blocked の一時 drop-in と、その後の復元は、本プログラムで未実行。
- 要約行の出力の条件（turn があった回だけ出る）は journal から推定したもので、収集のソースでは未確認。collector.round の閾値（45 分）は、06PC・07PC の間隔の実測（§3.8）に基づく。
- 添付の最後の成功は user journal の systemd の行の文言（`Finished` と `Failed to start`）に依存する。journal を 14 日分読む。保持が 4 日より短いと、成功の記録が消えて FAIL になる（2026-11-25 時点の最古は 11-11 で、保持の上限は未確認）。
- directory の接続設定は unit の ExecStart の `--config` から辿る。unit の書き方を変えると db.directory が不明になる。
- 時計の差は ssh の接続の遅れの分だけ範囲が広がる。接続が 30 秒を超えて遅いと、小さなずれは WARN にならない。

## 10. Tier3（このプログラムは実行しない）

- DB の変更（スキーマ、migration、行の削除や修正）。
- 再デプロイ（web や avatars のバンドルの切替、Worker の版の切替）。`docs/ops/worker-ui-deploy-runbook.md` などに従う。
- 設定の変更（settings 系の JSON、容量監視の閾値、drop-in の恒久的な変更）。
- Windows のタスク設定（パスワードの登録は利用者本人が行う。Keepalive の変更）。
- cgroup の凍結の解除（restart-after §5.3。利用者の承認を得て手で行う）。
- `.wslconfig`、`wsl --shutdown`、`wsl --update`（07PC では別の人の WSL も止まるので行わない）、linger の有効化（停止を伴う）。
- 容量の回復（ファイルの削除、vhdx の圧縮）。
- Slack 側の操作（トークンの再発行、アプリ権限の変更）。

`python3 -B scripts/ops/slacklogger_recover.py --guide` で、プログラムが持つ一覧を表示できる（cgroup の解除は含まない）。

## 11. ファイルと確認方法

- `scripts/ops/slacklogger_ops_common.py`: 共通部品（ssh の実行、判定の補助、承認の形式の検査、秘密の除去）。unit 名・タスク名・閾値の定義もここ。
- `scripts/ops/slacklogger_health.py`: 読み取りの診断。`--json`、`--only <接頭辞>`、`--ssh-timeout`。
- `scripts/ops/slacklogger_recover.py`: 復旧（既定は dry-run）。`--step`、`--apply`、`--tier`、`--i-have-user-approval`、`--admission-dir`、`--owner-url-file`、`--guide`。終了コードは 0 = 完了（dry-run を含む）、2 = 失敗で中断、3 = 拒否、4 = 事前条件を満たさず未実行。
- `scripts/ops/slacklogger_notify.py`: 診断の定期実行と通知（§5）。
- `tests/ops/`: 単体テスト（外部接続なし）。`python3 -B -m unittest discover -s tests/ops -p 'test_*.py' -v`
- 閾値の出所: 収集許可（72・24・6 時間）は利用者の指定。参加情報（12 時間）は周期 48 時間・有効 72 時間からの推測。容量（約 10.4 GiB）は capacity-monitor-v2.py の値の複写。利用者登録（72・24 時間）は周期 6 時間・有効 96 時間から。収集の最新ラウンド（45 分）は 06PC・07PC のラウンド行の間隔の実測（最大 2,034 秒、§3.8）から。添付（2・4 日）は日次 timer から。時計（30 秒）は利用者の指定で、5 分は期限・署名の検証の一般的な許容の上限として置いた値。
