# 収集（Collector）

Slack の Web API でチャンネルの履歴と返信を定期的に取得し、DB へ保存する処理の正本。運用手順（許可の延長、計画の移行、blocked の扱い）は [docs/ops/README.md](ops/README.md) を参照する。

## 要点

- 本番の入口は `slacklogger slack-collect-public`（モード `production-public-collector`）。07PC の WSL2 の system unit `slacklogger-k22-public-collector` が常駐する。
- 対象は bot が参加しているチャンネル 172 件（公開 155、非公開 17）。1 つの process が全対象を順番に処理する。
- 各チャンネルに「観測」と「補完（backfill）」の 2 レーンがある。観測は新着を追い、補完は過去の範囲を埋める。
- 観測の周期は 4 時間。
- Slack の応答の `is_limited` は `source_limited` として扱う。補完レーンはこれで blocked（SourceLimited）になる。

## 1. 本番の現況

| 項目 | 内容 |
|---|---|
| 実行場所 | 07PC の WSL2（`Ubuntu-24.04`、利用者 slackdev）。構成は [常駐の仕組み](ops/persistent-services-and-keepalive.md) |
| 実行中の版 | バンドル `slacklogger-collector-runtime-a0774f0f77bb`（ソースは commit `cd3936e`。parser は v9） |
| 計画・窓 | 対象 172 件、全件有効。窓は v4-fast10 の値（自動登録が対象を足すたびに、同じ値の新しい窓を作る） |
| 周期 | 観測 4 時間（`interval_seconds = 14400`） |
| 窓の値 | 最小休止 10 秒、継続休止 10 秒、ラウンド間隔 5 秒、1 ターンのデータ要求 5 件、ターンの時間切れ 90 秒、重なり 300 秒。方式別の最小間隔は history・replies が 5000 ms、`conversations.list` が 60000 ms、ほかは 3000 ms |
| 収集の許可（admission） | チャンネルごとの有効期限。timer で自動延長する（[admission の自動延長](ops/admission-auto-renew.md)） |
| 新しいチャンネルの自動登録 | timer で 10 分ごとに実行（[自動登録](ops/auto-register-new-channels.md)） |
| 診断 | NixOS から `python3 -B scripts/ops/slacklogger_health.py`（読み取りのみ） |

- 収集の実行ファイルは、ビルド元のディレクトリが無くても動く。07PC に残る旧いバンドル `1a619d32364a`・`5e232384aad3` はビルド元が要るので、残す間は `~/projects/slacklogger/verification-latereplies-2026-11-16`・`verification-latescanwait-2026-11-19` を消さない。
- turn が失敗するたびに、journal へ `slack-collect-public: turn_failed lane=<observation|backfill> class=<区分> [detail="<値>"]` を 1 行出す。区分は `filesystem`・`config`・`db`・`archive`・`parse`・`runtime`・`slack_http`（detail は状態番号）・`slack_api`（detail は Slack の `error` のうち表にある値）・`timeout`・`slack_transport`・`slack_source`・`collector_state`・`collector_persistence` など。チャンネル ID・名前・本文・token・URL・Slack の応答文は出さない。

## 2. 対象の範囲

- bot が参加している公開・非公開チャンネル。DM、グループ DM、Slack Connect などの共有チャンネル、アーカイブ済み、一般チャンネルは対象外。
- 非公開チャンネルはワークスペース単位の設定（`private_channel_policies`、所有者だけが変更、既定は無効）が有効なときだけ扱う。無効にすると、非公開チャンネルは同じトランザクションで `kind='unknown'` に降格し、収集対象も無効になる。再有効化しても自動では戻らない（migration 0022）。
- 対象の追加は、計画（後述）・収集対象（`collection_targets`）・admission の 3 つを揃えて行う。手順は [計画の移行](ops/plan-migration-runbook.md) と [自動登録](ops/auto-register-new-channels.md)。
- チャンネル名から ID を推測しない。Slack の team・channel ID と DB の UUID の対応は計画に明示する。

## 3. 設定：計画と窓

起動時に 2 つのファイルを SHA-256 で固定して渡す。どちらもリポジトリ外の 0700 ディレクトリに 0600 で置く。

```text
slacklogger slack-collect-public \
  --plan /PRIVATE/public-collection-plan.json --plan-sha256 PLAN_SHA256 \
  --windows /PRIVATE/public-collector-windows.json --windows-sha256 WINDOWS_SHA256 \
  [--once | --max-rounds N] [--retry-blocked | --reissue-blocked-observation CHANNEL_UUID ...]
```

- 計画（`PublicCollectionPlan` v1）：全対象のチャンネル対応（DB の UUID、Slack の ID、`mapping_evidence_hash`、非公開なら `"channel_kind": "private"`）。
- 窓（`PublicCollectorWindows` version 2）の主な項目：

| 項目 | 意味 |
|---|---|
| `interval_seconds` | 各チャンネルの観測周期。14400 だけを受理する |
| `schedule_epoch` | 開始枠の基準時刻。配置時に固定し、再起動で変えない |
| `minimum_turn_gap_seconds` | 処理間の最小休止。10〜3600 秒で、周期÷対象数以下（172 件では 83 秒以下） |
| `continuation_gap_seconds` | 取得途中の対象を再開するまでの休止。最小休止以上 3600 秒以下 |
| `round_interval_seconds` | 次の実行対象を確認する間隔（5〜60 秒）。取得周期ではない |
| `max_turns_per_round` | 1 |
| `page_requests_per_turn` | 1〜10。1 回の処理で出せるデータ要求（history のページ・スレッドの返信）の数。開始できるスレッド数の上限も兼ねる |
| `turn_timeout_seconds` | 1〜180 秒 |
| `overlap_seconds` | 区間の境界を重ねる幅（1〜3600 秒） |
| `method_minimum_intervals_ms` | Slack の 8 メソッドごとの最小間隔（各 1〜3600000 ms。順は auth.test、conversations.list、conversations.info、conversations.members、conversations.history、conversations.replies、users.list、users.info）。DB の共有予算（migration 0017）と組み合わせる |
| `targets` | 計画の全対象。各要素に `enabled`、`bootstrap_start`、`observation_start`、`backfill`（`oldest`・`latest`） |

- 計画・窓の生成は `scripts/generate_public_collection_plan.py`（オフライン、Slack・DB に接続しない）。窓だけを変えるときは `scripts/generate_window_only_migration.py`、対象を足すときは `scripts/generate_target_addition_migration.py` と `scripts/generate_plan_migration.py`。予定表（DB）の識別は計画・窓の内容から決まるので、切替では予定表の移行も行う。
- `--once` や `--max-rounds` の正常終了は、全チャンネルの取得完了を意味しない。失敗・拒否・保留がある場合は非 0 で終わる。

### 速度の設定と Slack の制限

- Slack の案内では、社内で作った配布しないアプリの `conversations.history`・`conversations.replies` は Tier 3（毎分 50 回以上）で、`limit` の上限は 1000。毎分 1 回・15 件の制限は、Marketplace 外で商用配布するアプリが対象。
- 本番の窓の history・replies の最小間隔は 5000 ms で、各メソッド毎分 12 回が上限。
- 取得の速さは、最小休止・継続休止・1 ターンのデータ要求の数で決まる。観測の遅れは周期で決まり、速さを上げても短くならない。

## 4. 実行の仕組み

- 開始枠を、固定した基準時刻とチャンネル順で周期内に均等に分散する。再起動で、停止中に枠を逃した待機レーンは直ちに対象になるが、最小休止ごとに 1 件ずつ処理するので一斉には取得しない。取得途中のレーンは継続休止の後に再開する。
- 同時処理は 1 チャンネル。観測を優先するが、観測を 4 回続けて選んだら、期限の来た補完レーンを 1 回選ぶ（`OBSERVATION_TURNS_BEFORE_BACKFILL = 4`。補完は全体の約 20% 以下）。取得途中のレーンが区切り（cutoff）に達したとき、新しい開始枠が過ぎていれば、待たずに最新の枠まで続ける。
- 実行予定を DB に保存してから取得する。ワークスペース単位の実行ロックと、チャンネル単位の書込み世代番号（fence）で二重実行を防ぐ。
- ページの保存と取得位置の更新は同じトランザクションで行う。保存時にも、計画・admission の有効期限・チャンネル対応を再確認する。
- 429 の `Retry-After` は待機期限として DB に保存し、再起動後も守る。内部で sleep して再試行はしない。
- 1 チャンネルの一時障害は他へ波及させず、待ち時間を置いて再試行する。bot の脱退、非公開化、共有化などの取得拒否は別に扱う。
- 返信の取得は、history の応答で Slack が親と印を付けたメッセージ（`thread_ts` が `ts` と同じ、`reply_count` が 1 以上、`latest_reply` がある、のどれか）だけに出す。
- 区間の history を読み終えたら、区間の始まりより前の history を読む。各チャンネル 48 時間に 1 区間は 90 日分（最大 30 ページ、1 ページ 999 件）を読み、返信の読み直しも行う（読み返す区間）。ほかの区間は新しい順に 200 件の 1 ページだけを読む。返信数か最後の返信が保存済みより進んだ親はスレッド全体を読む。保存していない記録と版の新しい記録だけを保存する。
- 返信の読み直し（読み返す区間だけ）：最後の返信が 14 日以内のスレッドと、親が 88 日より古く最後の返信が 90 日以内のスレッドを全体で読み直す。読み直しを一度も終えていないチャンネルは、最後の返信が 180 日以内のスレッド全部を読む。
- Slack への接続は 1 本を使い回し、確立の失敗は別の接続で試し直す（`crates/archive-sources/src/slack_http.rs`）。
- 本番のモードでは削除を反映しない。削除された親の記録は tombstone として残し、返信も残す。同じ版の読み直しで添付の名前・MIME・大きさ・削除の状態だけが違う場合は、重複として扱う。
- parser は v9。版ごとの違いは [過去ログの取り込み](import.md) の「定期収集の版」。
- ページ送りの cursor が失効した場合の自動復旧は未実装。元の範囲と位置を保持して `cursor_recovery_held` で保留する。

### リアクション

- `conversations.history` と `conversations.replies` の応答の `reactions` を、ページの保存と同じトランザクションで `message_reactions`（移行 0026）に保存する。1 メッセージに 1 行で、Slack の順の `[{name, count, users}]` を持つ。`users` が `count` より少ない場合があるので、数は `count` を使う。
- 読み直しで見えた内容にそのまま置き換えるので、付いたものも外れたものも反映する。内容が同じ行は書かない。エクスポートから入れた行は、内容が同じでも Slack で確認したときに `source` を `slack` にする。リアクションが無いと読んだメッセージは、空の配列の行になる。
- Slack の無料プランは 90 日より前を見せないので、空の内容は 90 日より古いメッセージを変えない。削除された親の記録と、読めない形の `reactions` は、保存済みを変えない。
- 本文の版、内容の hash、`message_revisions`、取り込みの event、区間の完了の判定には入らない。
- 反映の時期は読み直しの時期で決まる。区間の前の新しい順 200 件は 4 時間ごと、90 日分は 48 時間ごと。返信は、スレッドを読んだとき（区間の親と、読み返す区間の読み直し）に反映する。最後の返信から 14 日を超えたスレッドの返信は、次の条件の読み直しを除いて反映しない。
- 一度も読んでいない返信のリアクション：直近 89 日の返信に収集が書いた `message_reactions` の行が無いスレッドは、読み返す区間で一度全体を読み直す。そのチャンネルで保存を始めた後に全体を読んだスレッドと、無くなっていたスレッドは読まない。配置の直後は、静かになったスレッドの分だけ `conversations.replies` が増える。
- 移行 0026 を当てた DB で、この版の収集を動かす。0026 より前の DB では、ページの保存が失敗する。収集は起動のときに移行の番号を調べない。
- Web のロールの SELECT は `scripts/ops/owner-grants/reactions_web_grant.sql` が付ける。エクスポートからの過去の分は [過去ログの取り込み](import.md) の「リアクションの取り込み」。

## 5. 完了の判定と blocked

- レーンが「完了」として前へ進むのは、区間の全ページを検証・保存し、Slack のページ終端を確認でき、保留・不確定が無いときだけ。短いページや空の応答だけでは終端としない。
- 欠けが削除済みの添付だけのページ（未解決の添付の理由が `tombstoned`・`deleted` だけ）は、区間の完了を妨げない。
- 進めない理由は `BlockedReason` として保存する：`enumeration_incomplete`、`source_limited`、`page_coverage_incomplete`、`held_records`、`store_uncertain`、`unavailable_threads`。
- `is_limited`（Slack 側の制限の印）は `source_limited` になる。
  - 観測レーン：`source_limited` だけなら次の区間へ進める（欠けた事実は記録に残す）。
  - 補完レーン：例外なく blocked（SourceLimited）になる。
- 本番の補完レーンの blocked の大半はこの区分で、無料プランの 90 日の閲覧制限によると見られる（推定。Slack の仕様は未確認）。補完の件数は診断の `collector.lanes` が、観測の blocked の理由別の件数は `collector.observation` が出す。`--retry-blocked` で再試行しても、同じ理由ならすぐ blocked に戻る。
- 観測レーンの `store_uncertain` は、`--retry-blocked` では戻らない（同じ受領記録で再評価して同じ理由に戻る）。`--reissue-blocked-observation` で取り直す（[手順](ops/recovery-playbook.md)の §4.7）。
- `--reissue-blocked-observation` は繰り返し指定でき（32 件まで）、`--retry-blocked` と併用できない。指定したチャンネルの止まった観測区間を、同じ終端で始端が 1 マイクロ秒前の区間に 1 回だけ置き換えて取り直す。古い区間の取り込み記録は引き継がない。取り直しが始まったら指定を外して再起動する。
- 同じ版で内容の食い違う記録を受けて本文が空になったメッセージ（`uncertain` で `body_text` が NULL）は、`SLACKLOGGER_MODE=production-public-collector slacklogger restore-blanked-messages --export-root DIR` で戻せる。取り込んだページの原本を SHA-256 で `DIR` の下から探し、parser v5 で読み直して、保存済みの版と内容の hash が一致したものだけを戻す。既定は確認だけで、`--apply` で書き込む。出力は件数だけ。
- 遅れが 90 日を超えた範囲は、Slack から取れないまま残る。取得できない期間を完了と表示しない設計だが、気付くには観測遅れの監視が必要（[今後の計画](plan/roadmap.md)）。

## 6. 取得しないもの・保証しないもの

- 添付は metadata（ID、名前、MIME、サイズ）だけを保存する。本体の取得は別の仕組み（[添付](attachments.md)）。
- 窓より古い投稿の編集と、古い親への新しい返信は、読み返す区間が 90 日の範囲で拾う。削除は反映しない。Events API・Socket Mode は未導入。
- 取得できるのは Slack が現在返す範囲だけ。無料プランでは 90 日より前を閲覧できない。

## 7. Slack アプリと権限

- 既存の社内 Slack アプリの bot token を使う。token はリポジトリ外の所有者専用ファイルで渡し、引数・ログ・文書に出さない。
- 収集に使う bot scope：公開は `channels:history`・`channels:read`、非公開は `groups:history`・`groups:read`。参加情報と利用者情報の同期は `users:read` も使う。
- 既存アプリにはイベント購読などの他の設定もあるが、SlackLogger はそれを使わない。既存設定を置き換えない。
- `config/slack-app-manifest.json` は新規アプリ用の参考で、既存アプリへ適用する手順ではない。
- 社内向けアプリとして Slack の rate limit の扱いを受けるかは、Slack の管理画面で未確認。

## 8. 旧い入口（単一チャンネル用）

- `slacklogger slack-collect`（1 プロセス 1 チャンネル、`--phase legacy|backfill|continuous`）は最初の 1 チャンネル用の入口。本番では使っていない。
- `deploy/linux/slacklogger-k22-collector.service` はこの入口用の旧 unit、`deploy/linux/slacklogger-collector-d0-synthetic.service` は合成データ用の試作 unit で、どちらも現行の稼働構成ではない。
- 状態の保存（`collector_state`、migration 0008）と、完了判定・fence の仕組みは公開用の入口と共通。
