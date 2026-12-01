# 新しく参加したチャンネルの自動登録（WSL・user timer・固定の特権の補助）

bot が新しく参加した公開・非公開チャンネルを、都度の承認なしで収集対象へ登録し、収集を始める仕組み。利用者の常設の指示（2026-11-05）に基づく。手で対象を追加する手順は `docs/ops/add-collection-targets.md`。

- 現在の稼働状態（timer の有効・停止、世代番号、再開の判断）は `.local-notes/CURRENT.md`（Git 管理外）を見る。この文書に一時的な状態は書かない。
- 秘密・ID・チャンネル名は書かない。ログと状態ファイルにも件数・区分・時刻・SHA の接頭辞だけが出る。

## 部品

- 本体: `scripts/auto_register_new_channels.py`（標準ライブラリのみ）。判定 `scripts/detect_new_channels.py`、事実確認と検査 `scripts/admission_auto_renew.py`、生成 `scripts/generate_target_addition_migration.py`（allocate / forward / backward）を、同じディレクトリから読み込む。
- 特権の補助: `deploy/linux/auto-register/auto-register-priv.py`（root で動く固定の補助）と sudoers の雛形 `deploy/linux/auto-register/sudoers-slacklogger-auto-register`。
- drop-in の雛形: `deploy/linux/auto-register/` の `collector-dropin.conf.tmpl`、`directory-dropin.conf.tmpl`、`membership-dropin.conf.tmpl`。世代0の雛形: `generation0-manifest.json.tmpl`。
- 試験: `tests/plan-migration/test_auto_register_new_channels.py`（35件）、`tests/plan-migration/test_auto_register_priv.py`（29件）、`tests/plan-migration/test_auto_register_backup_postgres.py`（4件。使い捨ての PostgreSQL が要る。環境変数が無ければスキップ）。

## 1回の流れ

1. 読み取り: `conversations.list`（公開と非公開、アーカイブ除外）と、登録済みの ID（DB の SELECT）を比べる。登録済みの一覧が、自動登録が記録した世代の計画と一致しなければ止める（`registered_plan_mismatch`）。
2. 判定: 参加済み・未登録・未アーカイブ・共有なし・一般チャンネル以外・形が正しいものを候補にする。候補が無ければ終わる（`no_candidates`）。
3. `--dry-run` なら、事実確認まで行って件数を出して終わる（DB と収集には触れない）。
4. 抑制: 前回の適用または試行（失敗を含む）から 60 分未満なら終わる（`throttled`）。候補は次回に持ち越す。
5. 事実確認: 候補ごとに `conversations.info`（3秒間隔、読み取りのみ）。異常な候補だけを今回から外す。
6. オフライン生成: 対応証跡の割当（allocate）、新しい計画・窓・設定（forward）。
7. 収集を止める（補助）→ 予定表の書き出し → forward → 所有者 dry-run（ROLLBACK）→ DB の6表を全列で CSV に退避 → 所有者 apply（COMMIT）。退避は所有者の接続（dry-run・apply と同じ経路）で、表ごとの SQL（`\copy (SELECT * FROM <表>) TO '<表>.csv'`）を退避先で実行する。収集の接続は `public_collector_schedule` が4列の列権限だけ、`private_channel_policies` は権限なしで、`SELECT *` が拒否される（`backup_failed`）。
8. 計画・窓を配置し、収集の drop-in（`60-auto-gen-NNNN.conf`）を置いて daemon-reload（補助）、収集を起動する。
9. 事後確認（対象の件数、有効数、予定表の識別）。directory と membership の設定と drop-in を配置し、順に再起動する（user unit `slacklogger-team-directory`、`slacklogger-team-membership`）。
10. 世代を保存する（`gen/NNNN/`）。状態（`state/state.json`）を更新する。

## 失敗時の扱い

- 止めた後、apply より前に失敗: DB は変えない。止めた収集を起動する（`aborted_restarted`）。
- apply の後に失敗: backward で DB を戻し、追加した drop-in を外して収集を起動する（`rolled_back`）。
- 戻せない: `needs_operator` で止める。収集は止めたままにする。人が確認する。
- 途中でプロセスが落ちた場合: 収集が止まったままのことがある。60分の抑制の後の実行は `aborted_no_change` になり、収集には触れない。`systemctl status slacklogger-k22-public-collector` を見て、人が起動するかを決める。
- 失敗が続いても、収集を止めるのは 60 分に1回まで（試行時刻で抑制する）。

## 既定（設計判断）

- 対応証跡（`mapping_evidence_hash`）: `evidence_hash` の式で自動的に作る（常設の承認文の SHA-256、区分、チャンネル ID から）。所有者の確認は未済。受領記録に「未検証」と残す。
- 窓: 既存の追加と同じ値（bootstrap と過去ログの下端 `1710918000.000000`、観測の起点と過去ログの上端 `1789887600.000000`）。最小休止などの窓の共通値は変えない。
- 非公開の方針は `keep`（変更しない）。
- 1回の上限 32 件（生成ツールの上限は 64 件）。事実確認の期限は確認の時刻から6日。
- Slack への書き込み（公開チャンネルへの自動参加を含む）はしない。

## 本番と合わせておくこと（守らないと収集を止めて失敗する）

1. ツールの版: `~/auto-register/tool/scripts/` の 8 本は下の表の版。`auto_register_new_channels.py` と `admission_auto_renew.py` を除いて、リポジトリの `scripts/` と同じ。admission の自動延長は、計画の検査の SHA-256（`PLANLIB_SHA256`）を固定している。周期は 14400 秒の版を使う。違う周期の版を置くと、forward が本番の窓を拒否する。この拒否は収集を止めた後に起きる（`aborted_restarted`。候補がある間、60 分ごとに収集を止めて起動し直す）。
2. バンドルの固定: 収集の drop-in の雛形と補助（`auto-register-priv.py` の `BUNDLE_BIN`）は収集のバンドル `a0774f0f77bb`（`~/slacklogger-collector-runtime-a0774f0f77bb`）に、directory と membership の雛形は `slacklogger-multi-runtime-886dcdf1b174`・`slacklogger-multi-runtime-971e40a8a9a8` に固定している。07PC の補助の SHA-256 は `1222af22`、`<HOME>` を置き換えた後の雛形は収集 `569156a7`・directory `019e1756`・membership `d86750d2`、sudoers は `d5e9547c`。リポジトリの `deploy/linux/auto-register/` の雛形と sudoers は 07PC の実物と一致する。リポジトリの補助は利用者を分けた配置への対応を含み、SHA-256 は `52800f9f` で、07PC にはまだ入れていない。07PC の補助は、`01b5219` の版の収集のバンドル名だけを置き換えたもの。固定先の収集のバンドルは同じ。収集のバンドルを替えるときは、timer を止め、収集の雛形 2 か所（`~/auto-register/templates/collector_template.tmpl` と `~/auto-register/src/collector-dropin.conf.tmpl`）、補助（root で再配置）、最新の世代の drop-in `60-auto-gen-NNNN.conf` のバンドルの部分を同時に直してから再開する。補助は固定先のバンドルの drop-in だけを受け付けるので、drop-in は補助を替えた後に差し替える。
3. 世代の記録: `state/state.json` は、自動登録が最後に配置した計画・窓・設定の SHA-256 を持つ。手で計画・窓・設定を変えると、記録が古くなる。
   - 手で対象を追加した: 次の実行は `registered_plan_mismatch` で、収集を止める前に止まる（毎回終了コード 1）。
   - 窓だけを変えた: 検査を通り、候補が現れると、収集を止めた後に forward が失敗し（`forward_failed`。生成ツールの拒否理由は `replica_identity_mismatch_with_export`）、収集を起動し直す（`aborted_restarted`）。
   - どちらも、手で変える前に timer を止め、変えた後に世代を作り直してから再開する。`init` は `state/state.json` があると `already_initialized` で拒否する。作り直しの手順（`state/` の退避、新しい manifest の作成、`init`）は本番で未検証（要確認）。
4. drop-in の番号: 自動登録は収集の drop-in を `60-auto-gen-NNNN.conf` として置く。一度置かれると、手で置く 59 以下の drop-in の `ExecStart` は上書きされる。手で drop-in を足すときは `systemctl cat slacklogger-k22-public-collector` で、最後に効く `ExecStart` を確かめる。
5. 再起動の影響: 登録のたびに収集を再起動する。再起動すると、停止中に期限を過ぎたレーンはすぐ対象になり、最小休止ごとに 1 件ずつ処理される（`apps/slacklogger/src/public_collector_schedule.rs` の `restart`）。

## 配置（承認後。再配置にも使う）

`<版>` は、配置する版の `scripts/` と `deploy/linux/auto-register/` を取り出した場所。

```sh
mkdir -p ~/auto-register/{tool/scripts,src,templates,state,gen,logs,status,run,work}
cp <版>/scripts/{auto_register_new_channels,admission_auto_renew,detect_new_channels,generate_target_addition_migration,generate_plan_migration,generate_public_collection_plan,generate_owner_channel_sql,renew_public_admission}.py ~/auto-register/tool/scripts/
sha256sum ~/auto-register/tool/scripts/*.py   # 下の表と照合する
for f in collector-dropin.conf.tmpl directory-dropin.conf.tmpl membership-dropin.conf.tmpl; do
  sed "s#<HOME>#$HOME#g" <版>/deploy/linux/auto-register/$f > ~/auto-register/src/$f
done
sed "s#<HOME>#$HOME#g" <版>/deploy/linux/auto-register/generation0-manifest.json.tmpl > ~/auto-register/src/generation0-manifest.json
```

生成ツールは親の親をリポジトリの根とみなすため、`tool/scripts/` の配置が要る。本番の 8 本の SHA-256 の接頭辞。`auto_register_new_channels.py` はリポジトリの版（利用者を分けた配置への対応を含む）と違い、`admission_auto_renew.py` はリポジトリより 1 つ前の版（接続の使い回しの版は `~/admission-auto/` だけに置いている）。上の `cp` で再配置すると、この 2 本はリポジトリの版になる。

| ファイル | SHA-256 |
| --- | --- |
| `auto_register_new_channels.py` | 9746fce6 |
| `admission_auto_renew.py` | 17e1fb83 |
| `generate_public_collection_plan.py` | 9657a858 |
| `detect_new_channels.py` | 8b67157c |
| `generate_target_addition_migration.py` | 2b3f7309 |
| `generate_plan_migration.py` | d24f70f4 |
| `generate_owner_channel_sql.py` | a198bf73 |
| `renew_public_admission.py` | 92f3ecf7 |

世代0の記録（初回だけ）: manifest の各値（パスと SHA-256）は、その時点の本番の計画・窓・metadata・directory と membership の設定に合わせる。metadata は直近の追加の生成物から `~/auto-register/src/` へ複写して参照する。`init` は各ファイルの SHA-256 を検査し、本番と違えば止まる。

```sh
python3 -I -B ~/auto-register/tool/scripts/auto_register_new_channels.py init --manifest ~/auto-register/src/generation0-manifest.json
```

### 特権の補助と sudoers の配置（root。収集には触れない）

```sh
mkdir -p ~/auto-register/tool/priv
cp <版>/deploy/linux/auto-register/auto-register-priv.py <版>/deploy/linux/auto-register/sudoers-slacklogger-auto-register ~/auto-register/tool/priv/
sha256sum ~/auto-register/tool/priv/*    # リポジトリの同じファイルと照合する
# 以下は root で1コマンドずつ（Windows 側から wsl -d Ubuntu-24.04 -u root -- ...）
install -o root -g root -m 0755 /home/slackdev/auto-register/tool/priv/auto-register-priv.py /usr/local/libexec/slacklogger/auto-register-priv
visudo -cf /home/slackdev/auto-register/tool/priv/sudoers-slacklogger-auto-register
install -o root -g root -m 0440 /home/slackdev/auto-register/tool/priv/sudoers-slacklogger-auto-register /etc/sudoers.d/slacklogger-auto-register
```

- 補助は次の操作だけを受け、引数を検査する: `collector-stop`、`collector-start`、`dropin-check NNNN INPUT`（読み取りだけ）、`dropin-install NNNN INPUT`、`dropin-remove NNNN`。NNNN は 0001〜9999。INPUT は `~/auto-register/run/dropin.tmp` だけ。drop-in は雛形と完全一致するものだけを置く。配置・削除の後の daemon-reload は補助が行う。
- sudoers は slackdev に補助のパスだけを NOPASSWD で許す（引数のワイルドカードなし）。slackdev には元から `(ALL : ALL) ALL`（パスワード要求）がある。
- 配置後の確認（収集に触れない）: `sudo -n -l` に補助だけが出る。`sudo -n /usr/local/libexec/slacklogger/auto-register-priv dropin-check 0001 ~/auto-register/run/dropin.tmp` が検査だけを行う。補助以外の `sudo -n` は拒否される。

## unit と timer（`~/.config/systemd/user/`）

試運転の unit（`--dry-run`）:

```ini
# slacklogger-auto-register.service
[Unit]
Description=SlackLogger 新しく参加したチャンネルの自動登録

[Service]
Type=oneshot
ExecStart=/usr/bin/python3 -I -B %h/auto-register/tool/scripts/auto_register_new_channels.py run --dry-run
```

登録を行う unit（`--dry-run` なし）:

```ini
# slacklogger-auto-register-apply.service
[Unit]
Description=SlackLogger 新しく参加したチャンネルの自動登録（登録を実行。特権は固定の補助だけ）

[Service]
Type=oneshot
WorkingDirectory=%h/auto-register
ExecStart=/usr/bin/python3 -I -B %h/auto-register/tool/scripts/auto_register_new_channels.py run
TimeoutStartSec=2h
Nice=10
MemoryMax=512M
TasksMax=64
UMask=0077
LimitCORE=0
```

timer（`Unit=` で呼ぶ先を決める。本番は登録用、試運転は dry-run 用）:

```ini
# slacklogger-auto-register.timer
[Unit]
Description=SlackLogger 新しく参加したチャンネルの自動登録（10分ごと）

[Timer]
OnCalendar=*:0/10
Persistent=true
AccuracySec=1min
Unit=slacklogger-auto-register-apply.service

[Install]
WantedBy=timers.target
```

登録用の unit で外した保護: `NoNewPrivileges`、mount namespace 系（`ProtectSystem`、`ProtectHome`、`PrivateTmp`、`ReadWritePaths`、`ProtectKernelTunables`、`ProtectControlGroups`、`ProtectKernelModules`）、seccomp 系（`RestrictSUIDSGID`、`LockPersonality`、`RestrictRealtime`、`RestrictAddressFamilies`、`SystemCallArchitectures`）。いずれも sudo を動かすための最小限（seccomp 系は1つでも付けると user の systemd が NoNewPrivs を暗黙に立て、sudo が拒否する）。利用者の承認（2026-11-05）による。残るリスク: 登録の本体は slackdev の権限で読み書きできる範囲に触れられる。root への昇格は固定の補助だけ。

## 再開の手順（止めていた timer を戻す。承認後）

1. 版と固定を確かめる（上の「本番と合わせておくこと」）: `sha256sum ~/auto-register/tool/scripts/*.py` が上の表の SHA-256、`sudo -n -l` に補助だけ、`state/state.json` の計画と窓の SHA-256 が、収集の `systemctl show -p ExecStart --value slacklogger-k22-public-collector` の `--plan-sha256` と `--windows-sha256` に一致。
2. 試運転を1回: `systemctl --user start slacklogger-auto-register.service`。`~/auto-register/status/last-dry-run.json` の結果が `no_candidates` か `dry_run`（候補の件数）で、終了コード 0。
3. 候補があれば、次の登録で収集が数分止まることを利用者に伝える。
4. 再開: `systemctl --user enable --now slacklogger-auto-register.timer`。`systemctl --user cat slacklogger-auto-register.timer` の `Unit=` が登録用、`list-timers` で次回を確かめる。

## 見る場所

- 次回: `systemctl --user list-timers slacklogger-auto-register.timer`
- 失敗: `systemctl --user --failed`
- ログ: `~/auto-register/logs/auto-register.log`（1行が1イベント）
- 直近: `~/auto-register/status/last.json`（dry-run は `last-dry-run.json`）
- 世代: `~/auto-register/state/state.json`（世代番号、計画・窓の SHA、最後の適用と試行の時刻）
- NixOS の診断（`wsl.autoregister`）が、timer の状態と直近の実行結果を見る。

結果の区分: `no_candidates`、`dry_run`、`throttled`、`facts_none_ok`（終了コード1）、`registered`、`aborted_no_change`、`aborted_restarted`（1）、`rolled_back`（1）、`needs_operator`（1。人が確認する）、`unexpected_error`（1）。

## 止める・戻す

- 止める: `systemctl --user disable --now slacklogger-auto-register.timer`。収集は止まらない。登録の実行中なら、終わるのを待ってから止める（`systemctl --user is-active slacklogger-auto-register-apply.service`）。
- 試運転に戻す: timer の `Unit=` を `slacklogger-auto-register.service` に戻し、`systemctl --user daemon-reload`、`systemctl --user restart slacklogger-auto-register.timer`（切替前の timer は `~/auto-register/tool/units-before-apply/`）。
- 特権を外す（root。登録の途中では外さない）: `rm -f /etc/sudoers.d/slacklogger-auto-register /usr/local/libexec/slacklogger/auto-register-priv`。以後の登録は収集を止める前に `collector_stop_failed` で止まる。外した後は `sudo -n -l` で補助が出ないことを確かめる。
- 登録した追加を外す: 利用者の承認の後、前の世代の計画・窓で `backward` を手で実行し、所有者 psql で `rollback-dry.sql` → `rollback-apply.sql`。手順は `docs/ops/add-collection-targets.md` の戻し。
- 退避の CSV（`work/<実行ID>/backup/`）は DB の6表の退避。自動では読み戻さない。`work/` は自動では消さない。容量を見て手で消す。

## 試験（記録）

- `python3 -B -m unittest discover -s tests/plan-migration -p 'test_auto_register*.py'`: 本体 35件、補助 29件（DB の試験は環境変数が無ければスキップ）。実物の生成ツールを合成データで実行する試験を含む（DB、Slack、systemd は偽）。退避の試験は、偽の所有者ラッパーと、`SELECT *` を拒否する偽の reader で、退避が所有者の経路を通ること・失敗が `backup_failed` になることを確かめる。
- `test_auto_register_backup_postgres.py`: 使い捨ての PostgreSQL 17（NixOS、合成データ、migration 0001〜0022）で、収集と同じ列権限だけのロールが `SELECT *` を拒否され（psql 終了コード 3）、所有者の経路の退避が6表を全列で書き出すことを確かめた（4件 OK）。WSL でも、本体 68 件（DB を使う 4 件は使い捨ての PostgreSQL）が OK。
- systemd-run（登録用 unit と同じ設定、補助は検査だけ）で、資源制限・UMask・LimitCORE だけの条件なら NoNewPrivs が 0 で補助の検査が通ることを確かめた。
- 本番で、候補 2 件の登録が通った（収集の停止 → 所有者の dry-run → 退避 → apply → drop-in の配置 → 収集の起動 → 事後確認 → directory・membership の再起動 → 世代の保存。収集の停止は約 1.4 秒）。失敗時の戻し（`rolled_back`）の経路は、本番では通していない。
