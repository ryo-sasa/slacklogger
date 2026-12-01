# 過去ログの取り込み（エクスポート・旧ログ）

Slack のエクスポートや旧ログのファイルを DB へ取り込む仕組みの正本。Slack API から定期取得する経路は [収集](collector.md) を参照する。

## 要点

- 公開チャンネルの Slack エクスポート（2024-03-21〜2026-09-19）は投入済み。これより前のエクスポートと Excel の旧ログは DB に入っていない。
- 非公開チャンネルにはエクスポートがなく、DB にあるのは収集を始めた 2026-08-01 以降だけ。
- 入口は `slacklogger ledger-import-public`（モード `production-public-import`）。1 回の実行で 1 原本を取り込み、結果を DB の台帳（ledger）に残す。
- 原本は変更しない。形式に合わない行や情報が足りない行は推測で補わず、理由を付けて保留する。

## 1. 取り込みの流れ

1. **inventory の生成**（読み取りのみ）：`scripts/generate_public_native_inventory.py` が、計画と承認済み metadata に合う日次 JSON（`チャンネル/YYYY-MM-DD.json`）を数え、`inventory.json`・`locators.json`・`pending.json` を作る。16 MiB または 1,000 件を超えるファイル、日次でない JSON などは `pending.json` に回す。
2. **原本の照合**（読み取りのみ）：`scripts/prepare-public-native.py --verify-originals` が原本の SHA・サイズ・件数を確かめ、manifest・wave と保留一覧を作る。
3. **1 unit ずつ実行**：`scripts/run_public_native_import.py` が `ledger-status-public` で状態を見て、未完了の unit を 1 つずつ `ledger-import-public` で実行する。非 0 終了・タイムアウト・状態の矛盾があれば止まる。

```sh
SLACKLOGGER_MODE=production-public-import slacklogger ledger-import-public \
  --plan PLAN --plan-sha256 SHA --wave WAVE --wave-sha256 SHA --reference-index 1 \
  --manifest MANIFEST --manifest-sha256 SHA --pin PIN --pin-sha256 SHA \
  --locators LOCATORS --locators-sha256 SHA --roots ROOTS --roots-sha256 SHA \
  --unit-index 1 --attempt-id FIXED_UUID --observed-at FIXED_RFC3339
```

- 入力ファイルはすべてリポジトリ外に置き、SHA-256 で固定する。DB 接続は環境変数 `DATABASE_URL` からだけ読む。
- 再開は同じ bundle・pin・`--observed-at` で同じコマンドを実行する。新しい attempt は、DB で失敗が確定した後に明示的に判断する。
- `ledger-status-public` は選んだ batch の数値と状態だけを返す。原本を開かず、Slack にも接続しない。

## 2. 取り込み台帳（ledger）

- DB が実行状態の正本（migration 0011）。1 batch は 1 つの workspace・channel に限る。
- 本文・inbox・取り込み報告・変換の出典・checkpoint・DB の受領記録（receipt）を同じトランザクションで書く。commit 成功後だけ receipt を返す。
- commit の結果が不明なときは、同じ attempt の receipt を DB で照合する。存在すれば確定、なければ失敗理由を追記する。DB に届かなければ planned のままにする。
- 適用結果は success（Applied・Stale・Tombstoned）、duplicate_skip、held に分けて記録する。held がある receipt は complete にしない。
- 同じ workspace への同時取り込みは DB lock で拒否する。上限は 1 原本 16 MiB・1,000 件、1 batch 最大 128 原本、1 wave 最大 128 batch。

## 3. 形式の扱い（parser）

- 標準の日次メッセージ配列と、`{"ok":true,"messages":[...]}` 形式の Web API 応答を受け付ける。parser は渡された bytes を解析するだけで、パスを開かず、URL も追わない。
- 所属は呼び出し側が渡す `ImportMapping`（workspace・channel の UUID、Slack の team・channel ID、allowlist）だけで決める。チャンネル名やファイル名から決めない。
- parser の版（`slack-standard-offline-v2`〜`v9`）ごとに受け付ける形が違う。エクスポートの公開の取り込みは `v5` 固定、定期収集は `v9`。取り込み済みの原本は、取り込んだ版のまま読み直さない。

| 種類 | 扱い |
|---|---|
| 通常投稿、`me_message`、`file_share`（`files` 配列） | 取り込む |
| `channel_*`・`group_*` の参加・名前・topic・archive 通知 | 種別付きの投稿として保存する。現在の権限やチャンネル状態には使わない |
| `thread_broadcast`・`reply_broadcast` | 投稿自身の本文・作者・ts と正しい thread_ts がある場合だけ（v4 以降） |
| `message_changed`・`message_deleted` | 編集・削除として扱う。v5 は削除対象の投稿時刻と削除時刻を区別し、不明なら保留 |
| tombstone、`slackbot_response`、未知の種別、識別情報の欠落 | 保留 |

- 元 bytes の SHA-256 と元の位置（ordinal）を保つ。`events_emitted + records_held == records_seen` を守り、保留があれば complete にしない。
- 添付の名前などが欠けているだけなら、本文と「未解決の添付」を分けて保存する（[添付](attachments.md)）。添付 ID が無い・値が不正な場合は投稿全体を保留する。

### 定期収集の版（v6〜v9）

定期収集（`slack-collect-public`）が取得したページだけに使う。

| 版 | 前の版との違い |
|---|---|
| v6 | 許可リスト外の subtype でも、識別子として正しい名前なら種別付きの投稿として保存する。`hidden` の記録はすべて保留 |
| v7 | 返信の付いた親が消されたときに Slack が残す記録（`type: message`、`subtype: tombstone`、`hidden: true`、`thread_ts == ts`）を投稿として保存する。本文は Slack の表示文、作者は Slack が付けた値。親として扱い、返信を取りに行く。この形でない `hidden` の記録は保留。返信 broadcast の `root` がこの記録でも、返信は保存する |
| v8 | 名前の無い添付の要素で `file_access` が `file_not_found` のものを、削除済み（`deleted`）として読む。名前のある要素と、`file_access` が別の値・無い要素の扱いは v7 と同じ |
| v9 | 読み方は v8 と同じ。イベント ID を `offline:v9:<ページの SHA-256>:<位置>` にする。v8 以前は `offline:<SHA-256>:<位置>` |

- 返信の付いた親の削除の記録は、保存済みのメッセージを置き換えない。置き換えなかった内容は `message_revisions` に並べて残す。
- v7 が `metadata_missing` で保存したメッセージを、v8 以降が同じ版で `deleted` と読み直した場合と、後で `tombstoned` に変わった場合は、削除だけが違う重複にする。完全な metadata で戻った場合は食い違い（uncertain）にし、保存済みの記録を残して区間を止める。
- 版はチェックポイントの鍵に入らないので、途中の区間の再開には影響しない。`import_page_reports` は（原本の SHA、版）で一意で、同じページを別の版で読むと別の行になる。受信箱（`event_inbox`）は同じイベント ID の最初の payload を保持するので、v9 は版をイベント ID に入れる。別の版で読んだ投稿は別のイベントになり、保存側がメッセージの版・内容の hash・添付を比べる。メッセージは（workspace、チャンネル、投稿時刻）で一意で、同じ投稿の行は増えない。
- イベント ID の形を変えるときは版も上げる。版を変えずに ID だけを変えると、未解決の添付があるページの読み直しが毎回 `invalid_unresolved_audit` で失敗する。
- 保留した記録は、ログに形だけを出す（`slack-import: <history|replies> held_record index=… reason=… subtype=… type=… hidden=… thread=… root=… files=… keys=…`）。subtype は識別子として正しい名前だけ、keys は小文字の英数字と `_` のキー名で、本文・ID・時刻・名前は出さない。ページの報告の JSON には含めない。

## 4. 旧ログ資料の棚卸し（2026-10-03 の集計）

Mac 上の旧ログ集を読み取りで集計した結果。投入の承認数ではない。

| 区分 | 件数 | 扱い |
|---|---:|---|
| 日次 JSON：全行が取り込み候補 | 51,173 | 通常投稿の候補 |
| 日次 JSON：本文は候補、未解決添付あり | 5,997 | 本文を使い、添付の欠落を残す |
| 日次 JSON：候補と保留が混在 | 335 | 候補行だけ使う |
| 日次 JSON：全行が保留 | 226 | 補助情報として保持 |
| Excel：セル内に投稿 JSON が残る | 58 | 抽出すれば通常形式にできる（未実施） |
| Excel：投稿 JSON なし | 1 | 独立した過去資料として保持 |
| 投稿ではないファイル | 17 | 対象外 |
| **合計（重複を除く元ファイル）** | **57,807** | |

- 保留 1,889 行のうち 838 行は利用者・ファイルの補助情報で、投稿の欠損ではない。
- Excel のセル内 JSON は約 26 万件の候補を含むが、日次 JSON との重複は未照合。件数を足して総投稿数とはしない。

## 5. Excel・表形式の経路（試作・未使用）

- `crates/archive-sources/src/xlsx.rs`（上限付きの XLSX 読み取り）と `legacy_conversion.rs`（明示した列対応で表の行を取り込み形式へ変換）は合成データの試作。実際の旧 workbook の列対応は未確定。
- Excel を JSON ファイルへ整理する変換は、リポジトリ外の別ツールで一度行った（2026-10-03）。その出力は Slack の標準エクスポートと同じ形ではなく、DB には入れていない。
- 取り込むなら、セル内 JSON の抽出と、workbook・sheet・row・cell への出典の対応付けが要る。

## 6. 利用者名の補完

エクスポートの `users.json` から投稿者の表示名を補う仕組みは [名前の解決](user-resolution.md) を参照する。

## 7. 未決・未確認

- 2024-03-21 より前のエクスポートを取り込むか（利用者の判断待ち）。
- Excel の旧ログを取り込むか。取り込むなら抽出と出典対応の実装が要る。
- 非公開チャンネルの 2026-08-01 より前の履歴。エクスポートがなく、今は取れない。

## リアクションの取り込み

Slack の標準エクスポートのリアクションを、一回だけ取り込む。道具は `scripts/generate_reaction_import.py` で、DB に接続せず、所有者の SQL を標準出力に書く。

- エクスポートのチャンネル名を `channels.json`・`groups.json` で ID にし、チャンネル ID と投稿の `ts` が一致する保存済みのメッセージに、`source = 'export'` の行を足す。
- 行のあるメッセージは変えない。収集が読んだ内容（空を含む）が、エクスポートより優先される。後で収集が読み直せば、`export` の行は置き換わる。
- 一覧に無いディレクトリ、削除された親の記録、読めない形の記録は飛ばす。件数は標準エラー出力に出る。
- SQL にはチャンネル ID、`ts`、絵文字の名前、利用者 ID が入る。ファイルに保存せず、暗号化した書き出しを復号しながらパイプで渡す。復号した内容はメモリーの上だけに置く。

```sh
# 件数だけ（DB に接続しない）
age -d -i <鍵> <export.zip.age> | python3 -I -B scripts/generate_reaction_import.py --export - --summary
# 確認のみ（ROLLBACK）。適用は psql に -v apply=1 を足す
age -d -i <鍵> <export.zip.age> | python3 -I -B scripts/generate_reaction_import.py --export - \
  | ssh slacklogger-wsl '~/plan-migration-2026-10-24/tools/owner-psql.sh -q -f -'
```

確認のみの出力は件数の 1 行で、順に、対象の行、DB に無いチャンネル、DB に無いメッセージ、収集の行があるので残した数、取り込み済み、追加した数。

戻すときは、所有者の接続で `DELETE FROM message_reactions WHERE source = 'export';` を実行する。

