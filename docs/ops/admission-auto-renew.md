# 公開チャンネル admission の自動延長（WSL・user timer）

収集許可（admission）の期限を、WSL の user timer が自動で延ばす仕組みの説明と、止め方・再配置・異常時の見方。手動の延長と期限切れ後の復旧は `docs/ops/admission-renewal-runbook.md`。

- 2026-11-03 の利用者の承認で導入した。延長の都度の承認は求めない（常設の例外）。止める・再開する・版を入れ替えるときは承認を得る。
- 現在の稼働状態（timer の有効・停止、配置している版、次の延長の見込み）は `.local-notes/CURRENT.md`（Git 管理外）を見る。

## 何をするか

- WSL の user timer `slacklogger-admission-renew.timer`（毎日 03:30 JST）が、service `slacklogger-admission-renew.service` で `~/admission-auto/admission_auto_renew.py` を実行する。unit の定義はリポジトリに無い（WSL の `~/.config/systemd/user/` の実物が正。要確認: 定義の写しをリポジトリに置くか）。
- 最も早い期限（`fresh_until`）が残り 96 時間以内のときだけ延長する。それ以外は `not_due` を1行記録して終わる。
- 対象と計画は固定しない。DB の承認行（計画 SHA）と予定表（識別）から現行の世代を読み、その世代を延長する。自動登録や手動の追加で対象が増えても、延長は追従する。
- 1回の流れ:
  1. 読み取り: 件数、期限、承認行の計画 SHA（全行が1つの計画 SHA であること）、予定表の識別（1行であること）、期限切れが0であること。
  2. 承認行の計画 SHA と同じ内容の計画ファイルを `~/.config/slacklogger/public/public-collection-plan*.json` から探す（SHA-256 で照合）。
  3. 計画と窓の組の識別が、予定表の識別と一致すること。窓は同じ場所の `public-collector-windows*.json` から探す。予定表の識別は計画と窓から計算されるため、この一致で「計画が現行の予定表と同じ世代か」を確かめる。
  4. 計画の対象（Slack チャンネル、区分、チーム）が承認行と一致すること。
  5. `conversations.info` で現行の全対象の事実を確かめる（読み取りのみ、3秒間隔）。1件でも異常なら中止する。Slack への接続は 1 本を使い回し、確立は 4 秒（アドレスごと）で打ち切って別の接続で 3 回まで試す。開いた接続と確立に失敗した回数は、ログの `slack_connections` に出る。
  6. 生成ツール（`renew_public_admission.py`）で SQL を作り、所有者接続で dry-run（ROLLBACK）する。
  7. 変更前の値を退避してから apply（COMMIT）する。
  8. 読み取りで事後確認する。
- 延長先は生成時刻 + 7日。`checked_at` は事実確認を始めた時刻。
- 変えるのは `checked_at` と `fresh_until` だけ。対象・計画・binding は変えない。unblock（`--retry-blocked`）もしない。

## 配置と版

WSL の `~/admission-auto/`（0700）に置く。スクリプトはツールの版を SHA-256 で固定しており、違えば止まる（`*_sha_mismatch`）。

| ファイル | SHA-256。リポジトリの `scripts/` と同じ版 |
|---|---|
| `admission_auto_renew.py` | `4314afc71a7b1f32f02e96e3a95f2281f4ba37da7647de41e12201da445eafcb` |
| `tool/scripts/generate_public_collection_plan.py` | `9657a85881035a99a1d3217fd552ae0cb55d8bdb5eece27314f8f053eb3ac83f` |
| `tool/scripts/generate_plan_migration.py` | `d24f70f47741f9ee9d5b97185dd29bce4c74b5a7a751a63e453fee6e6dd022e1` |
| `tool/scripts/generate_owner_channel_sql.py` | `a198bf736b89f98dcc910754f043aaa44dfd259b9b0634cc15bcaab45646ebff` |
| `tool/scripts/renew_public_admission.py` | `92f3ecf77be0929f9c280810b3f0eea3cb3f628450831f7dfd6b0acecb7acc99` |

- 本番の `~/admission-auto` の `sha256sum` は、上の表と一致する。
- 使う既存の部品: 所有者の DB 接続は `~/plan-migration-2026-10-24/tools/owner-psql.sh`（接続文字列の複製や平文保存はしない）。読み取りは収集の接続（`public-collector.env` の `DATABASE_URL`。SELECT のみ）と `/srv/slacklogger/lab/postgres17/bin/psql`。

### 再配置の手順（承認後）

timer は配置の間止める。`<版>` は、配置する版の `scripts/` を取り出した場所。

```sh
systemctl --user stop slacklogger-admission-renew.timer
cp -p ~/admission-auto/admission_auto_renew.py ~/admission-auto/admission_auto_renew.py.bak-<日付>
cp <版>/admission_auto_renew.py ~/admission-auto/admission_auto_renew.py
cp <版>/generate_public_collection_plan.py <版>/generate_plan_migration.py ~/admission-auto/tool/scripts/
sha256sum ~/admission-auto/admission_auto_renew.py ~/admission-auto/tool/scripts/*.py   # 表の全文と照合する
python3 -I -B ~/admission-auto/admission_auto_renew.py --dry-run                 # 期限が遠ければ not_due
python3 -I -B ~/admission-auto/admission_auto_renew.py --dry-run --ignore-window # Slack の読み取りあり。DB は変えない
systemctl --user start slacklogger-admission-renew.timer
```

`--ignore-window` の dry-run で `precheck_ok`、`identity_ok`（`windows` が1以上）、`facts_ok`、`dry_ok` が出ることを確かめる。全件の事実確認に約 9 分かかる（172 件の実測）。

## 見る場所

- 次回の時刻: `systemctl --user list-timers slacklogger-admission-renew.timer`
- 失敗の一覧: `systemctl --user --failed`
- ログ: `~/admission-auto/logs/admission-auto.log`（1行が1イベント。件数と時刻だけ）
- 直近の結果: `~/admission-auto/status/last.json`（dry-run は `last-dry-run.json`）
- NixOS の診断（`slacklogger_health.py` の `db.admission`）は残り時間を見る。timer そのものの失敗は診断の対象外。延長が失敗すると、残り 72 時間以下の警告（通知 timer `slacklogger-notify` から Matrix）で気付く。

## 止める・戻す（承認後）

- 止める: `systemctl --user disable --now slacklogger-admission-renew.timer`
- 再開: `systemctl --user enable --now slacklogger-admission-renew.timer`
- 収集を止める作業（計画・窓の変更）が 03:30 JST をまたぐときは、先に止める。終わったら再開し、`list-timers` で次回を確かめる。止めたまま終わらせない。
- 延長を元に戻す: `~/admission-auto/work/<実行ID>/backup/` の `restore.sql` を、その backup ディレクトリで所有者接続の psql から実行する（`-f restore.sql`）。binding は変えず、`checked_at` と `fresh_until` だけを退避時の値に戻す。

## 手動で確認・実行する

- DB を変えずに確認する（期限が遠ければ何もしない）: `python3 -I -B ~/admission-auto/admission_auto_renew.py --dry-run`
- 期限に関係なく確認を最後まで行う（Slack の読み取りあり。DB は変えない）: `python3 -I -B ~/admission-auto/admission_auto_renew.py --dry-run --ignore-window`
- 延長を今行う（残り 96 時間以内のときだけ。承認後）: `docs/ops/admission-renewal-runbook.md` 第5節 A。

二重起動（手動と timer が重なる）の場合は `event=busy` を出して何もせずに終わる。

## 異常時の見方

ログに `event=stop code=...` が出たら中止している。apply より前で止まっていれば DB は変わっていない。

- `plan_file_not_found`: 承認行の計画 SHA と同じ計画ファイルが `~/.config/slacklogger/public/` に無い。
- `schedule_identity_mismatch`: 計画と窓の組の識別が、予定表の識別と一致しない。新しい窓を `public-collector-windows*.json` の名前でこの場所に置いていない、または承認行と予定表が別の世代を指している。
- `approval_plan_mixed`: 承認行が1つの計画 SHA に揃っていない。対象追加の途中の状態かもしれない。
- `schedule_row_invalid`: 予定表が1行でない。
- `expired_present`: 期限切れの行がある。自動では延長しない。`docs/ops/admission-renewal-runbook.md` 第6節。
- `plan_count_mismatch`、`targets_db_mismatch`、`kind_count_mismatch`、`team_mismatch`: 計画の対象と承認行が一致しない。
- `facts_not_ok`: 事実確認で異常があった。`facts_<区分>_<結果>` の件数で内訳が分かる（例: `facts_public_archived=1`）。
- `plan_tool_sha_mismatch`、`planlib_sha_mismatch`、`generator_sha_mismatch`、`generator_helper_sha_mismatch`: ツールの版が固定値と違う（上の表）。
- `flags_not_all_true`、`mapping_count_mismatch` など: DB の状態が想定と違う。
- `dry_failed`: 所有者 dry-run が失敗。DB は変わっていない。
- `state_changed_before_apply`: dry-run の後で DB が変わった。DB は変わっていない。
- `apply_failed`: apply が失敗。COMMIT されていない。
- `post_check_failed`、`post_remaining_short`: apply 後の確認が合わない。DB が変わっている可能性があるため、`restore.sql` を検討する。

いずれも人が確認する。自動では再試行しない（翌日の 03:30 にもう一度動く）。

## 安全面で弱くなる点

- 残り 96 時間を切ると、人の操作なしで所有者 DB 接続を使い、期限を延ばす。
- 失敗の通知は直接は届かない（WSL から NixOS の Matrix・hermes へ届く経路が無いため）。診断の残り時間の警告で間接的に気付く。
- 異常の検出は、事実確認、生成ツールの検査、計画と予定表の識別の照合に依存する。

## 試験（記録）

- 単体（合成データ）: `tests/plan-migration/test_admission_auto_renew.py`（17件）。現行の世代への追従、期限が遠い、識別の不一致（Slack を呼ばない）、計画ファイルが無い、承認行の計画 SHA の混在、期限切れ、対象の不一致、非公開の件数の不一致、予定表が2行、適用前の DB の変化、`restore.sql` の件数、解析の拒否、ツールの版の不一致。
- 使い捨ての PostgreSQL（WSL の一時クラスタ、Unix ソケットのみ）での延長・再実行・中止・二重起動・dry-run・戻しは、2026-11-05 の追従の変更より前の版で行った。
- 本番では `--dry-run`（`--ignore-window` を含む）で確認した。実際の延長は 2026-11-07 に成功した。
