---
title: SlackLogger データモデル・取得整合性・API契約
version: 1.1
as_of: 2026-09-20
status: 実装前の具体仕様案
primary_design: SlackLogger_Detailed_Design.md
---

# SlackLogger データモデル・取得整合性・API契約 v1.1

> **状態（2026-11-08 追記）**：本書は 2026-09-20 の設計 v1.1 で、当時の計画として残す。その後、合成データの開発（D0）を経て、実 Slack からの収集と Slack ログインによる公開を本番で運用している。保存保護（G05・F1）、AWS KMS・TPM による自動 unseal、独立 DR は未達・未導入のまま。現行の構成は [構成と現行仕様](../architecture.md)、実装の状況は [実装状況](../status.md) を参照する。「次のチャット」「P0」などは当時の表現。
> 実装した API は `contracts/` と `apps/slacklogger/src/api.rs`、schema は `migrations/` が正。


本書は[主設計](SlackLogger_Detailed_Design.md)第12〜16章の実装用分冊である。**ここに示すAPIやテーブルは未実装の契約案であり、既存DBに対してそのまま適用するDDLではない。** P0で実コードを確認してから差分を実装する。

## 1. 境界と不変条件

アーカイブが正式に保存するのは、許可されたSlackデータと取得・認可・保持・処理の状態である。UI製品やチャットサーバーのスキーマは採用しない。外部利用者はアーカイブAPIを使い、DBや原本フォルダへ直接接続しない。

### 1.1 IDの分離

| ID | 意味 | 規則 |
|---|---|---|
| `principal_id` | アーカイブにログインする人／主体 | 内部UUID等。IdPの`issuer＋subject`を検証して対応付ける |
| `workspace_id` | アーカイブ内部のworkspace | source側のSlack team IDと対応するが同一文字列を強制しない |
| `channel_id` / `message_id` / `file_id` | アーカイブ内の資源 | UIや別製品のIDに依存しない |
| `slack_user_id` | 過去投稿者・Slackメンバー | authorの存在だけでログイン権を発行しない |
| `slack_team_id` / `slack_channel_id` | Slack側の外部ID | 全てのsource recordにworkspace境界を持たせる |
| `ts` / `thread_ts` | Slack側の投稿・親識別 | 原文文字列を保持。floatへ変換しない |
| `event_id` | Events APIの重複判定 | workspaceと組み合わせてuniqueにする |
| `envelope_id` | Socket Modeの受信確認単位 | event IDと同一視しない。再送の監査metadataに使う |

Slack messageの自然キーは`(slack_team_id, slack_channel_id, ts)`。原文`ts`を正本とし、日時表示用の`created_at`や比較用の精度保証付き値と分ける。変換で丸めが生じる形式は、原文を捨てず検証エラーとして扱う。表示時刻だけで重複排除しない。

### 1.2 絶対に崩さない規則

同じsource recordの再投入で重複メッセージを作らない。古い履歴で新しい本文や削除を戻さない。DBの確定前にcheckpointを進めない。親の未取得で返信を捨てない。認可されない本文・件数・添付をAPI・reranker・LLMへ出さない。モデル版・原文版の違うvectorを同じものとして検索しない。

## 2. 論理データモデル

初期は1つのPostgreSQLクラスタ内に必要な論理表を置く。用途別roleを使う。以下は論理責務の一覧であり、表の結合・分割は不変条件を守ったうえでP1で決めてよい。

| 論理表 | 主な属性 | 制約／注意 |
|---|---|---|
| `principals` | id, status, authz_epoch, created_at | disabledの利用者は既存sessionでも拒否する設計 |
| `identity_links` | principal, issuer, subject, verified_at | `UNIQUE(issuer,subject)`。emailだけで自動連携しない |
| `workspaces` | id, slack_team_id, state, policy_id | Slack team IDの重複とtenant混在を防ぐ |
| `slack_users` | workspace, slack_user_id, display_name, deleted, bot_id | bot／app／退職済み投稿者を許す |
| `slack_identity_links` | principal, workspace, slack_user_id, verified_at | 所有を検証した対応。履歴ユーザーからの自動アカウント作成は禁止 |
| `channels` | id, workspace, slack_channel_id, kind, archived, collected | `kind=unknown`はアクセス許可を出さない |
| `collection_targets` | workspace, channel, approved_scope, enabled | channel allowlist。未登録の内容を勝手に保存しない |
| `memberships` | workspace, channel, slack_user_id, state, checked_at, generation | 部分取得中の一覧を完全なmember一覧と扱わない |
| `channel_grants` | principal/group, channel, policy_version, expiry | Slack membership以外の社内ポリシーを使う場合のみ明示。初期は原則現在の参加者 |
| `messages` | id, workspace, channel, ts, thread_root_ts, author, subtype, body, blocks, source_version, visibility, content_hash | 自然キーunique。versionと受信時刻を分離 |
| `message_revisions` | message, revision, old_body, observed_at, expires_at | 保持承認があるときだけ保存する |
| `deletion_tombstones` | source key, deleted_version, policy_version, applied_at | bodyを消した後も再取込による復活を防ぐ最小metadata |
| `reactions` | message, emoji key, actor ID, state, source_version | 名称・custom emojiを正規化。actor不明を推測補完しない |
| `event_inbox` | workspace, event_id, envelope metadata, raw, received_at, state, attempts, expires_at | rawも機密・保持対象。bodyを運用ログに出さない |
| `source_records` / `import_sources` | source kind, file hash, parser revision, ordinal, raw ref, policy | 同じ原本からの再実行を追跡 |
| `ingest_checkpoints` | target, method, window_start/end, cursor, committed_boundary, state | cursor失効時は時間窓から再走査 |
| `sync_coverage` | target, method, interval, status, reason, checked_at | APIが返した範囲と不明・取得不能を区別 |
| `source_capabilities` | app/token kind, scope names, target, method, result code, checked_at | tokenの生値やAPI本文を記録しない |
| `files` / `message_files` | workspace, Slack file ID, object ref, mime, size, checksum, crypto format/key version, state | authorized message参照がある場合にのみ配信 |
| `jobs` | kind, unique_key, target/revision, state, lease, attempts, next_run_at, error_code | at-least-onceを前提に結果を冪等化 |
| `embedding_models` | name, revision, dimensions, tokenizer, digest, license, runtime, state | 実モデルとfakeを区別する |
| `embeddings` | message/chunk, model, source_hash/version, vector, state | current本文と一致し、readyかつ未削除のみ検索 |
| `archive_policies` / `retention_runs` | policy version, scope, retention, approved_by, run/result | raw・本文・添付・vector・backupへ適用 |
| `audit_events` / `key_references` | actor, action, target, result / provider,key_id,version | 本文・秘密鍵・tokenは通常ログに含めない |

### 2.1 threadの表現

Slackのトップレベル投稿と返信の関係を維持する。`thread_root_ts`は同じworkspace／channelの親source keyを指す。親が未取得なら内部parent IDをNULLにできるが、外部の親キーと`parent_missing=true`を残す。親到着後に結び直す。

返信をチャンネルの通常一覧にも含めるかは`view=timeline|all`などの明示契約で決める。初期のチャンネルtimelineはトップレベル投稿を返し、返信はthread endpointで取得する。Slackのbroadcast subtypeは失わず、表示規則を後のUIへ伝える。

### 2.2 原本と本文の保持

rawは再処理のための資料であり、削除不能の永久原本ではない。`expires_at`とpolicy versionを記録する。原本が期限で削除されると、その期間の再パース能力が失われることも記録する。保持目的が異なるbackupと通常原本を同じルールで無意識に永久保存しない。

## 3. 取り込み・順序・重複の処理規則

### 3.1 イベント受信とACK

受信サイズ・workspace・targetを検証し、許可されたイベントをdurable inboxへcommitした後にACKする。Slackの応答期限に余裕を持つ小さな予算に限定し、ダウンロード・model推論・重い正規化をACK前に実行しない。使用ライブラリの自動ACKタイミングも試験する。[S31]

同じイベントの再送ではunique keyで検知し、既存の耐久保存が確認できたらACKする。DB未準備・保存失敗では成功を装わず、backoffと監視を行う。ただしSlackの再送は永久ではなく、停止中の全イベント復元は保証しない。allowlist外や未対応イベントは本文を恒久保存せず、承認された最小metadataで理由を記録する。

### 3.2 正規化transaction

一つの適用操作に、対象行の整合確認、message／reaction／membershipの更新、必要なjob作成、inbox処理済み更新を含める。確定前の部分状態をAPIへ見せない。異なるmessageの並列処理は可能だが、同じsource keyの状態変更は直列化する。

### 3.3 更新版とsnapshotの競合

以下は初期規則であり、Slackから得られる版時刻とイベント形状をG13/G14で検証する。

| 入力状況 | 処理 |
|---|---|
| 同じevent ID／同じsource版 | 二重更新しない。新しい配送記録だけ必要に応じ追加 |
| 新しいeditイベント | sourceの編集時刻等を比較してcurrent更新。古いembeddingを無効化 |
| 古いeditが遅れて到着 | currentを戻さない。保持方針内の受信記録だけ残す |
| deleteイベント | tombstoneを作り、本文・検索・file参照を非公開化。保持削除jobを発行 |
| tombstone後に旧history/import | 自動復活させない |
| history要求中に新editイベント | request開始・完了時刻とsource版を照合し、古いsnapshotで戻さない |
| 版比較ができない矛盾するsnapshot | uncertain状態／再照合job。単純な受信順勝ちにしない |
| membership取得が途中で失敗 | 成功済みの完全snapshotを上書きしない。freshness期限を管理 |

`message.ts`は作成識別子であり編集順序ではない。`received_at`は受信順でありSlackでの発生順ではない。`content_hash`の一致は内容判定であり、異なるhashの新旧判定には使えない。source版が不十分なら、その制限と欠損を明示する。

### 3.4 backfillとイベントを重ねる

イベント受信を耐久化し、初回backfillの上限T0を記録する。historyの走査窓と確定区間を保ち、取得ページの保存とcheckpointを同一transactionで確定する。

cursorは短期のページ移動用として扱う。`invalid_cursor`ならcheckpointの時間窓から再開し、境界を重ねて重複排除する。返却件数がlimit未満だから終端とは判断せず、公式pagination metadataを見る。[S45]

親に新返信が付く可能性があるため、トップレベルの`ts`だけを進めて完全同期としない。新着イベント、返信情報の変化、再確認対象のthreadを補完する。古い全threadを毎回全走査する方針にはせず、対象・頻度・rate budgetを設定する。

### 3.5 429と恒久失敗

Rate limiterはworkspaceとmethod単位で共有する。429は`Retry-After`を尊重し、指数backoffとjitterを加える。内部アプリへ商用配布用の制限を無条件に当てはめない。[S33]

`token_revoked`、`account_inactive`、`missing_scope`等は設定・権限の解消待ちに分け、毎秒永久retryしない。本文・tokenを含まないcode、対象、最終成功時刻で通知する。Slack側で取得不能な履歴を「空だった」と処理しない。

## 4. 認証・認可の契約

### 4.1 信頼する文脈

`AuthContext`は検証済みsessionまたは正しく検証したIdP tokenからサーバーが作る。主体の有効性、workspace、必要なscope、許可channel、policy version/freshnessを照合する。

クライアントの`user_id`、`is_admin`、`allowed_channels`、任意のheaderを権限として信用しない。APIでデータが取れるかどうかと、CollectorがSlackから取れるかどうかは別である。

D0ではin-processテストから偽のIdentity Providerを注入できる。**本番ビルドが外部headerだけで任意ユーザーへ切り替われる認証bypassは作らない。**

### 4.2 初期の閲覧ポリシー案

許可されたworkspaceに所属し、検証済みSlack IDを持ち、対象チャンネルの現在の参加者として確認できる利用者にreadを与える。これは今回の対象メンバーに限定する初期提案であり、Slackの全public channelを全員へ公開する仕様と同一ではない。

退職・無効化・脱退の失効はAPI・検索・添付・cacheに反映する。membership取得失敗で権限を増やさない。新たなgrantは確認完了後に有効化する。期限切れ・unknownはdenyを基本とし、猶予時間はQ13で承認する。

メンバー200人が同一channelを読める場合でも、workspace境界と有効アカウント確認は省かない。DMやprivate channelの追加はQ07/Q08の再承認事項である。

### 4.3 DB roleとRLS

通常アプリはsuperuser、BYPASSRLS、テーブル所有者で運転しない。migration owner、ingest writer、archive reader、backup等を用途分離する。RLSは追加防御の候補としてG06で検証し、業務側の認可を省かない。[S11]

接続poolを使う場合、認証文脈はtransactionローカルに設定・検証し、別利用者へ漏らさない。ユーザー指定のGUCだけで権限を成立させない。最小権限roleで実際のAPIテストを行い、migration用ownerの成功だけで済ませない。

### 4.4 件数・検索・添付も同じ境界

認可は一覧、ID指定、thread、snippet、件数、status、export、file direct URL、範囲指定配信へ適用する。認可後の資源数だけを返し、他channelの存在をエラー文や内部統計で漏らさない。

近似vector indexの物理scanが全体を参照することと、APIが未認可の本文を返すことは別である。SQL等で絞り込まれた結果だけを後段へ渡す。filter下のANNで結果が不足する場合は、exactや追加scanを検討して評価する。[S44]

## 5. 初期API契約

### 5.1 共通事項

baseは`/api/v1`。HTTPS公開、検証済み主体、workspace境界、件数・timeout・bodyサイズ制限を前提とする。公開前はloopback／制限された管理経路でも同じ認可を試す。

内部IDは例としてUUIDを使う。Slack IDと原文timestampは`source`属性に保持する。`raw`の全量取得endpointは初期公開しない。投稿・編集・削除のwrite APIは作らない。検索のPOSTはread-only処理である。

| method / path | 返すもの | 権限／備考 |
|---|---|---|
| `GET /api/v1/me` | principalと利用可能workspace | 未認証には401 |
| `GET /api/v1/workspaces/{workspace_id}/channels` | 閲覧可能なchannelだけ | 他channelの総数を返さない |
| `GET /api/v1/workspaces/{workspace_id}/channels/{channel_id}/messages` | timeline、次ページcursor | defaultでトップレベル。順序を固定 |
| `GET /api/v1/workspaces/{workspace_id}/messages/{message_id}` | 単一messageとsource | 個別照会でも認可 |
| `GET /api/v1/workspaces/{workspace_id}/messages/{message_id}/thread` | 親と返信、親欠損の状態 | 同一channel認可、paginationあり |
| `POST /api/v1/workspaces/{workspace_id}/search` | 許可対象内の検索結果 | literal／semanticを初期必須、hybridは別途有効化 |
| `GET /api/v1/workspaces/{workspace_id}/files/{file_id}/content` | 認証付き復号配信 | 許可されたmessage参照が必要 |
| `GET /api/v1/workspaces/{workspace_id}/status` | 当人に許可された範囲の鮮度・機能状態 | 他channelや秘密管理詳細を返さない |
| `GET /internal/health/live` | プロセス生存 | 管理経路、秘密値なし |
| `GET /internal/health/ready` | DB／鍵／schema等の準備 | 管理経路。一般利用者へ詳細を公開しない |

### 5.2 messageレスポンス例

以下は合成例であり、実会社データではない。`body`は未信頼テキストとして扱い、UIがそのままHTMLとして挿入してはならない。

```json
{
  "id": "33333333-3333-4333-8333-333333333333",
  "workspace_id": "11111111-1111-4111-8111-111111111111",
  "channel_id": "22222222-2222-4222-8222-222222222222",
  "source": {
    "type": "slack",
    "team_id": "T_TEST",
    "channel_id": "C_TEST",
    "ts": "1789916400.123456",
    "thread_ts": null
  },
  "author": {"slack_user_id": "U_TEST", "display_name": "テスト利用者"},
  "body": {"text": "動作確認用の合成メッセージです。", "format": "slack_mrkdwn"},
  "thread": {"parent_missing": false, "stored_reply_count": 2},
  "files": [],
  "state": "visible",
  "content_version": "example-v1"
}
```

`stored_reply_count`は保存・閲覧できる返信数で、Slack上の真の全件数を無条件に保証しない。ソース上の期待数と保存数が違う場合は別のcoverage情報で表す。削除本文や権限不明の本文は返さない。

### 5.3 検索リクエスト例

```json
{
  "query": "勤務時間の変更手続き",
  "mode": "semantic",
  "channel_ids": ["22222222-2222-4222-8222-222222222222"],
  "sender_ids": [],
  "from": null,
  "to": null,
  "limit": 20,
  "cursor": null
}
```

queryはURLではなくbodyで受ける。bodyも通常ログへ保存しない。期間はUTCを明示したRFC 3339形式を受け付け、UIの日本時間表示とは分ける。未認可channelの指定を黙って全channel検索へ変換しない。

初期提案：メッセージ一覧limitは既定50／最大200、検索は既定20／最大100、queryは最大2,000文字。**性能保証値ではなく、Q21で確定する保護用の試験初期値**である。

literalの`%`・`_`等は文字どおりとしてescapeし、SQLはparameter化する。semanticは選定モデルと同じrevision／次元でqueryを埋め込む。未準備は`semantic_unavailable`を返す。fake vectorだけで本番modeをreadyにしない。

hybridを公開する場合は`executed_modes`と`partial`を返し、意味検索に失敗したのに完全成功と称さない。未実装modeは明示的なエラーにする。

### 5.4 ページング

チャンネル一覧／timeline／threadはkeyset方式を基本とし、opaque cursorに資源・利用者・並び順・filter hash・policy版・期限を結び付ける。署名／サーバー検証を行い、cursorを認可そのものとして信用しない。

同時更新下の表示安定性を試験する。初期semantic検索は上位K件を返し`next_cursor=null`としてよい。安定した意味検索paginationを未設計のままoffsetで保証しない。後に導入するなら検索snapshotと順位の有効範囲を定義する。

### 5.5 エラーと存在情報

```json
{
  "error": {
    "code": "resource_not_found",
    "message": "対象を取得できません。",
    "request_id": "example-request-id"
  }
}
```

| HTTP | code例 | 扱い |
|---|---|---|
| 400 | `invalid_query`, `invalid_cursor`, `unsupported_mode` | 入力値やcursorが無効 |
| 401 | `authentication_required`, `session_expired` | ログインが必要 |
| 403 | `operation_forbidden` | 一般的な操作権限不足。資源存在が漏れない範囲で使用 |
| 404 | `resource_not_found` | 存在しない／その利用者には不可視を区別しない |
| 409 | `cursor_stale` | policy更新等で再取得が必要 |
| 429 | `rate_limited` | API側の保護。必要な再試行情報だけ返す |
| 503 | `archive_unavailable`, `semantic_unavailable` | DB／鍵／model等の未準備。内部秘密は返さない |

## 6. 添付・暗号化オブジェクト

DB transactionとファイル保存は一体にできないため、`pending → downloading → ready`と`retry_wait / failed / purged`を分ける。認証付き暗号化と完全性確認を終え、atomicなobject確定が済んだ後にreadyへする。中断・孤児objectの回収jobを用意する。

暗号形式はQ17で決め、独自暗号プロトコルを作らない。小さなファイルなら完全性検証後に配信し、大きなファイルには認証済みchunkを扱える既存形式を選ぶ。認証タグの検証前に未検証の平文をクライアントへ流さない。全量をRAMへ載せる前提も置かない。

外部から渡された任意URLをサーバーでfetchしない。Slack metadataのURLでもscheme・host・redirect先を検証し、別hostへSlack Authorizationを転送しない。private networkへのSSRF、巨大ファイル、サイズ偽装、圧縮爆弾、path traversalを試験する。

同じ実体を複数messageが参照しても、file IDだけでアクセスを許可しない。少なくとも一つの可視message参照と保持方針を満たすことを確認する。閲覧可能な参照がなくなれば配信不可。すでに配信済みのbyteを回収できるとは保証せず、長時間転送中の失効チェック方式はQ13/Q17で定める。

## 7. 初期ベクトル検索の保存・更新

### 7.1 model registry

モデル名、固定revision、license、tokenizer revision、次元、正規化規則、query/document prefix、最大入力長、runtime、checksumを記録する。異なるmodel revisionのvectorを同じ検索空間へ混ぜない。

D0では固定の小さなfake vectorを注入し、dimension不一致・NaN等の拒否を試験できる。ただし実モデルの日本語品質や運用負荷の証明にはしない。初期公開前に実モデルの評価とG15を必須にする。

### 7.2 非同期生成の整合性

jobの識別は`message_id＋content_version＋chunker_revision＋model_revision`等を含める。同じjobの再試行でvectorを重複作成しない。

生成開始時と保存直前に、本文版、削除状態、保存対象、policyを確認する。途中で変更されていれば旧結果を破棄／cancelし、現在版を再queueする。削除本文や旧版vectorを有効な索引へ戻さない。

### 7.3 実装の初期選択

小規模のpgvector exact searchを基準にし、必要に応じてHNSW等を追加する。ベクトル検索を初期導入することと、近似索引を初日から構築することを同一視しない。ANNのfilter後候補減少、モデル次元と索引の対応、TDEのbuild tempを測定する。[S44]

複数modelを評価するときは、model別のテーブル・partition・適切なexpression index等を設計する。次元が未確定の段階で本番dimensionを適当に固定しない。

## 8. 背景ジョブと停止復帰

| state | 意味 |
|---|---|
| `queued` | 実行待ち |
| `running` | workerとlease期限を保持 |
| `retry_wait` | 一時失敗で次回時刻を待つ |
| `blocked` | 認証・承認・鍵・model等の解消待ち |
| `succeeded` | 結果のcommitが完了 |
| `failed` | 試行上限／恒久不整合。運用者対応が必要 |
| `cancelled` | 削除・版変更等で不要になった |

job取得はtransactionとleaseで競合を防ぐ。lease更新、lease喪失後の結果commit拒否、再実行時の冪等性を試験する。DB schemaや実行方式に合う`SKIP LOCKED`等の採用を実装時に検討するが、SQL断片だけでexactly-onceを保証しない。

優先順位は受信耐久化・認可失効を高く、backfill／添付／embedding／旧importを制御する。低優先処理が受信を圧迫しないようqueue数、並列数、CPU/RAM、失敗通知を持つ。worker停止で未確定cursorを進めない。

## 9. 保持・削除・復元

一つの削除を、通常表示からの除外、vector等の派生データ無効化、raw／revision／objectの保持期限処理、backup保持／復元後再適用に分ける。`DELETE FROM messages`だけで削除完了としない。

復元先は公開停止で立ち上げる。復元backup以降の削除・失効を管理する台帳を確認し、最新の許可／保持方針を適用してから索引を再構築する。最新の削除状態が取れない場合は、旧本文を全員へ自動公開しない。

保存原本と独立復旧backupはそれぞれ機密データであり、コピー範囲F1と復元試験G08/G09/G11の対象に含める。秘密鍵そのものはこのDBや通常backupへ平文同梱しない。

## 10. 契約テストと未決事項

最低限、API全経路の未認証・他tenant・他channel・disabled principal・stale membership・file直リンクを試験する。json例をOpenAPIへ反映し、実装と契約を同時に更新する。仕様例の存在を、HTTPサーバーが動作済みの証拠として扱わない。

UIに依存せず決める項目はsource ID、取り込みの原子性、AuthContext、read-only API、保持状態、model版追跡である。IdP（Q13）、model（Q15）、日本語検索方式（Q16）、暗号化形式（Q17）、公開経路（Q18）、API上限（Q21）は試験・承認後に固定する。

技術的な値は理由付きで具体化して進められるが、組織の収集許可、retention、課金、公開範囲を実装者が代わりに承認してはならない。[検証台帳](SlackLogger_Decisions_and_Validation.md)の期限・ゲートを使用する。

## 11. 参照

主設計第12〜16章・第19〜24章、および下記公式資料。文書はいずれも固定ページ番号なし。外部仕様と、本書が提案するアプリ独自の契約を区別する。


<!-- 公式資料のIDは主設計26章と共通。Web資料のため固定ページ番号なし。 -->

[S11]: https://www.postgresql.org/docs/18/ddl-rowsecurity.html "PostgreSQL 18 — Row Security Policies (§5.9)"
[S31]: https://docs.slack.dev/apis/events-api/using-socket-mode/ "Slack — Using Socket Mode"
[S33]: https://docs.slack.dev/apis/web-api/rate-limits/ "Slack — Web API rate limits"
[S44]: https://github.com/pgvector/pgvector "pgvector — Official README"
[S45]: https://docs.slack.dev/apis/web-api/pagination/ "Slack — Pagination"
