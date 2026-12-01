# 実装状況

何が本番で動き、本番の版のソースがどれで、何が未実装かの正本。構成は [構成と現行仕様](architecture.md)、今後の順序は [今後の計画](plan/roadmap.md) を参照する。

## 要点

- 本番は実 Slack からの収集と、利用者への公開（Slack ログイン付き）を行っている。合成データだけの開発段階（D0）は終わっている。
- 設計 v1.1 の保存保護の受入（G05 など）は不合格のまま。所有者がこの制約を受け入れて運用している。
- 本番は 07PC の WSL2。本番の各バンドルのソースは main に含まれる（§2）。
- 06PC は Rust の build と pg_tde の試験に使う。06PC の SlackLogger の unit とデータは片付けてあり、本番の戻し先ではない。ICE マスタは 06PC に残る。

## 1. 本番で動いているもの

| 機能 | 状態 | 正本 |
|---|---|---|
| 公開・非公開チャンネルの定期収集（172 件） | 稼働中。周期 4 時間、観測と補完の 2 レーン。窓より古い投稿の編集と古い親への返信は、48 時間ごとの 90 日分の読み返しで拾う。リアクションも保存する | [収集](collector.md) |
| 収集許可（admission）の自動延長 | timer で稼働中（毎日 03:30） | [ops](ops/admission-auto-renew.md) |
| 新しいチャンネルの自動登録 | timer で 10 分ごとに稼働中。候補が出たときの登録も動く（世代 1、対象 172） | [ops](ops/auto-register-new-channels.md) |
| Slack エクスポートの取り込み | 公開チャンネルの 2024-03-21〜2026-09-19 を投入済み。同じ期間のリアクションも投入済み | [取り込み](import.md) |
| Slack ログイン・閲覧・文字列検索 | 稼働中（workers.dev 経由）。リアクション、オリジナルの絵文字、ワークスペースのアイコン（左上とブラウザーのタブ）、検索で一致した文字の色付けを表示する。ファイル一覧は送った人と日時を表示し、そのメッセージやスレッドを開ける | [ログイン](slack-login.md)、[公開経路](cloudflare.md) |
| メンションの集計 | 稼働中。一覧に載せた 10 人だけが使える。一覧は 07PC の Web の設定の隣のファイル | [メンションの集計](mention-stats.md) |
| 利用者登録・参加情報の同期 | 稼働中（利用者登録は 6 時間周期・96 時間有効、参加情報は 48 時間周期・72 時間有効） | [ログイン](slack-login.md)、[参加情報](slack-membership-sync.md) |
| 投稿者アイコン | 稼働中 | [アイコン](slack-avatar-cache.md) |
| オリジナルの絵文字の画像 | 稼働中。user timer が毎日 04:40 に新しい分を 07PC のファイルに保存し、Slack で消された絵文字も残す。NixOS への写しは手の操作 | [アイコン](slack-avatar-cache.md) |
| AI からの検索（MCP、本人用の試作）と AI 用のログイン | 稼働中。許可は試作の利用者 1 人 | [AI からの検索](ai-search-mcp.md) |
| 添付本体の取得・保存・配信 | NixOS が日次で取得する。日次の timer で暗号化して 07PC へ送って取り込み、Web が権限を確かめて配信し、画面でプレビューできる。写しと週 1 回の照合も timer で動く | [添付](attachments.md) |
| 診断・通知・復旧の補助 | NixOS の `slacklogger_health.py`（35 項目）、`slacklogger-notify` timer、`slacklogger_recover.py` | [ops](ops/recovery-playbook.md) |
| 常駐 | system unit 4 本、user unit 5 本と user timer 4 本（linger 有効）、Windows の Keepalive タスク 1 つ | [構成](architecture.md) |

## 2. 本番の版とソース

| 本番のもの | 版 | ソースの commit |
|---|---|---|
| 収集 | `slacklogger-collector-runtime-a0774f0f77bb` | `cd3936e` |
| Web | `slacklogger-web-runtime-381abc5348b6` | `2db60e2` |
| 添付の取り込みの道具 | `slacklogger-attachments-runtime-a0774f0f77bb` | `cd3936e` |
| 添付の送り・写し・照合（NixOS の固定の写し） | `~/.local/share/slacklogger-attachments/current` | `cd3936e` |
| Worker と画面のファイル | NixOS の `scripts/ops/cloudflare_worker_deploy.py` で反映 | `26f2d4c` |
| オリジナルの絵文字の取得の台本と user unit | `~/custom-emoji/` の 2 本と `slacklogger-custom-emoji` の service・timer | `812a227` |
| 利用者登録（directory） | `slacklogger-multi-runtime-886dcdf1b174` | `66abb86` |
| 投稿者アイコン | `slacklogger-multi-runtime-c3fa4c7e5c4f` | `888612b` |
| 参加情報の同期 | `slacklogger-multi-runtime-971e40a8a9a8` | `a6fb28e` |
| 自動登録の補助 | 07PC の SHA-256 は `1222af22` | `01b5219` の補助の、収集のバンドル名だけを今の版にしたもの |
| 自動登録の雛形と sudoers | [自動登録](ops/auto-register-new-channels.md) の値 | main と同じ |
| 生成の道具と admission の延長 | [自動登録](ops/auto-register-new-channels.md) と [admission の自動延長](ops/admission-auto-renew.md) の表 | 表のとおり |
| DB の移行 | 0026 まで適用済み | `migrations/` |

- main の Rust のコードは Web の版と同じ。収集の版との違いは、directory の接続の直し（`66abb86`）、[メンションの集計](mention-stats.md)、[オリジナルの絵文字](slack-avatar-cache.md#オリジナルの絵文字)の配信。
- リポジトリの `deploy/linux/auto-register/auto-register-priv.py` は、利用者を分けた配置への対応を含み、07PC の補助とは違う。自動登録の `auto_register_new_channels.py` も同じ理由で違う。
- 容量監視の `capacity-monitor-v2.py` と資源ログの `resource-sample.sh` はリポジトリに無い。

次は本番への適用の有無を文書から確認できていない（要確認）：`users.json` の取り込みと、アイコン設定 version 3。

## 3. 本番の数値

件数、観測の遅れ、admission と参加情報の残りは変わり続けるので、ここには書かない。診断（`scripts/ops/slacklogger_health.py`）の `collector.lanes`・`collector.lag`・`db.admission`・`db.membership` で見る。

- DB の範囲：公開は 2024-03-21 以降、非公開は 2026-08-01 以降。

## 4. 実装していない・導入していないもの

- 変更の網羅的な捕捉：Events API・Socket Mode は未導入。削除は反映しない。90 日より古い投稿の編集と、読み返しの対象外のスレッドの変化は拾わない（[収集](collector.md) §4・§6）。
- ページ送りの cursor が失効したときの自動復旧。
- 意味検索の本番運用（推論サービスと Web は未接続。文字列検索のみ）。
- 添付の、NixOS の平文の削除と、NAS への写し（[添付](attachments.md)）。
- ダンプと鍵の別の場所への保管、本番相当の復元（[バックアップと復元](recovery.md)）。
- 鍵管理の自動化（AWS KMS による OpenBao の自動 unseal、TPM、IAM Roles Anywhere）と、それを前提にした独立 DR（[AWS 鍵管理の比較](plan/aws-key-management-comparison.md)）。
- Windows の再起動（07PC は隔週月曜 03:00 と更新）からの自動復帰の実証。常駐は linger と Keepalive（ログオン時と 5 分ごと）に依存する。`wsl --terminate Ubuntu-24.04` からは約 46 秒で収集まで戻ることを確かめた。
- Excel の旧ログと、2024-03-21 より前のエクスポートの取り込み。
- 用途を制限した SSH 鍵（運用の読み取り経路）。

## 5. 設計 v1.1 の受入ゲート

ゲートの定義は [決定・未決・検証台帳](plan/SlackLogger_Decisions_and_Validation.md)。主なものの現在値：

| ゲート | 現在値 |
|---|---|
| G05（全保存物の暗号化） | **不合格**。pg_tde でも `pg_statistic`・一時 spill・論理 dump に平文が残る（[暗号化 DB の試験](crypto-lab.md)） |
| G11／F1（鍵なしコピーからの読み出し防止） | **不合格**。鍵なしコピーにも統計の平文が残る |
| G07（無人起動） | 未達。WSL・Windows の再起動後の自動復帰は Keepalive と手順で補っている |
| G08／G09（復元） | 合成データの PG16 と PG17 の隔離環境で確認。本番 DB のダンプは、`pg_tde` なしの PG17 へ復元して全表の行数まで照合できる（`k22_encrypted_dump.py verify`）。`pg_tde`・OpenBao を含む復元は未実施 |
| G01〜G03、G10（TPM・KMS・AWS） | 未着手 |
| R0（実データ投入）・R1（利用者公開） | 設計上の条件は未達のまま、所有者の判断で運用している |

アプリ側で保存前に暗号化する方式（F1 を満たす候補）は未選定・未実装。

## 6. 既知の不具合・観察中の事項

- WSL の VM が起動し直すことがある（06PC で記録。原因は未解明）。収集と timer は自動で戻る。
- Docker Desktop の Resource Saver が、同じ VM の cgroup を凍結すると SlackLogger 全体が止まる（06PC の 4.27.1 で発生）。07PC の Docker Desktop（別の人が使う）は Resource Saver が無効。見分け方と解除は [復旧の入口](ops/recovery-playbook.md) §3.9。
- 07PC から slack.com への新規接続は、止まることがある。収集・directory・admission の延長は接続を使い回し、確立できない接続は打ち切って別の接続で試し直す。
- 補完レーンの大半は blocked（SourceLimited）になる（[収集](collector.md) §5）。
- Slack エクスポートの終端（2026-09-19）から 90 日の 2026-12-18 を過ぎると、09-19 より後で保存していないものは Slack から取れなくなる。
- 暗号化ダンプは `scripts/ops/k22_encrypted_dump.py` が、NixOS の user timer で毎日 02:00、復元の照合は日曜 02:30 に動く。ダンプと鍵は同じ NixOS のディスクにある。
