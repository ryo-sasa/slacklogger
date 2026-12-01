---
title: SlackLogger 決定・未決・検証台帳
version: 1.1
as_of: 2026-09-30
status: 全体統合未検証・実装着手可能
primary_design: SlackLogger_Detailed_Design.md
---

# SlackLogger 決定・未決・検証台帳 v1.1

> **状態（2026-11-08 追記）**：本書は 2026-09-30 時点 の設計 v1.1 で、当時の計画として残す。その後、合成データの開発（D0）を経て、実 Slack からの収集と Slack ログインによる公開を本番で運用している。保存保護（G05・F1）、AWS KMS・TPM による自動 unseal、独立 DR は未達・未導入のまま。現行の構成は [構成と現行仕様](../architecture.md)、実装の状況は [実装状況](../status.md) を参照する。「次のチャット」「P0」などは当時の表現。
> ゲートの現在値は [実装状況](../status.md) の「設計 v1.1 の受入ゲート」にまとめている。


[主設計](SlackLogger_Detailed_Design.md)第21・24章の運用用分冊。**未決だから全て停止することも、未検証だから要件を黙って削ることもしない。** この台帳の担当者欄は役割であり、実際の人物が決まったという意味ではない。

## 1. 合意と具体案の区別

| 項目 | 状態 | 現在の扱い |
|---|---|---|
| バイト先のSlackを自社側へ保存し、対象メンバー約200人にWeb提供 | 合意 | 人数は登録想定。全workspace／DM収集許可や同時人数ではない |
| 共有Windows PC、既存管理者、新しい人間用ログイン不要 | 合意 | サービスIDの分離は検証。権限削除を導入条件にしない |
| WSL2＋Rust＋PostgreSQL | 合意 | 通常処理と頻繁なI/OはWSL内に集約 |
| pgvectorを初期から組み込む | 合意 | 実モデル・認可付き意味検索まで初期受入に含む |
| UI／チャットOSSは保留 | 合意 | P0〜P4に導入・forkを追加しない |
| 保存物コピー対策、暗号化漏れ確認、無人再起動、復旧可能性 | 合意 | 開発を進めても本番ゲートから外さない |
| pg_tde＋OpenBao＋AWS KMS＋TPM／Roles Anywhere | 採用方針 | A/B経路、OS境界、固定版は未検証 |
| OpenBaoのWindows配置（P1） | 2026-09-30利用者決定 | 通常処理はWSL。TPM認証・KMS自動解除・経路B・無人起動は未検証。現在のWSL合成labを移行済みと扱わず、定期Collectorの実装を先行 |
| 生成AIからの検索（外部のAIに本文を渡す） | 2026-11-08利用者決定 | 本人の開発用の試作に限って可。Claudeだけ（学習への利用はオフ）、本人が参加しているチャンネルだけ、読み取りのみ。主設計の「外部へ本文を送る生成AIは初期状態で無効」の例外。次はリーダーの試用で意見を聞く（[AIからの検索](../ai-search-mcp.md)） |
| 単一Rust repo、PostgreSQL jobs、交換Provider | 設計提案 | P1で具体化。必要性なく分散serviceへ増やさない |
| Socket Mode＋history/replies＋旧import | 第一検証案 | 実tokenの能力はG13。Collectorの読取と閲覧者の権利を分離 |
| ローカルEmbedding Provider、exact search先行 | 設計提案 | モデル未選定。fakeを品質確認の代わりにしない |
| OIDC等の会社IdP | 候補 | 利用するIdPや本番の連携先は未確定 |
| 同一ホスト管理者から完全に秘密を隠す | 非目標 | F1コピー対策は維持し、稼働ホスト支配は別問題 |

## 2. 作業の状態表記

`未着手 / 実装中 / 合成テスト合格 / 実機合格 / 組織承認待ち / 外部接続待ち / 不合格 / 保留`を使う。「完了」一語で区分を失わない。

**このv1.1の作成時点**：計画ファイルを更新したのみ。新しいソフトウェア、Slack接続、AWS資源、WSLサービス、DB migration、負荷試験は実施していない。G01だけは旧計画にある利用者提示のテスト鍵生成／PFX export拒否の実機記録を継承する。

## 3. 未決事項と期限

| ID | 決めること | 今進められる範囲／暫定案 | 必要時期 | 判断する役割・根拠 |
|---|---|---|---|---|
| Q01 | 既存repo・実装・編集場所 | 実際のREADME・Git状態を読む。既存なら置き換えない | P0 | 実装担当／実ファイル |
| Q02 | Windows配置P1は決定済み。TPM補助境界・実行IDの実証が残る | AWS初期認証はWindows内で完結させる方針。経路Bのtoken受け渡し・HTTPS鍵取得は別途検証。配置P2は比較資料 | D1 | 利用者の2026-09-30決定／実装・セキュリティ担当／G02〜G04/G07 |
| Q03 | distro、登録ユーザー、Windows起動監督 | WSL/systemdだけで無人起動完了としない | D1→R1 | 運用担当／ログインなし再起動 |
| Q04 | ソフトウェア固定版と互換性 | D0は候補版で可。D1前にmanifestを作る | 最初の統合前 | 実装担当／公式対応・署名・試験 |
| Q05 | TDE対象外・temp・swap等の保護 | 合成データのcopy／復元検証を継続 | R0前 | セキュリティ担当／G05/G11 |
| Q06 | UI／チャット製品 | **保留。現フェーズのblockerではない** | P5 | 利用者／実装量・保守・UX比較 |
| Q07 | 対象workspace/channel、scope、token、app所有 | allowlistなしで実会社データを集めない。fixtureで続行 | 実Slack接続前 | Slack管理者・データ責任者／G13 |
| Q08 | raw・編集前・削除後・添付・backupの保持期間 | 実データの恒久蓄積を止め、合成でpolicyを実装 | R0前 | データ責任者／承認済み保存方針 |
| Q09 | AWS/CA所有者、権限、予算、作成許可 | 秘密Providerをmock。課金資源は作らない | 資源作成前 | AWS管理者・組織承認者 |
| Q10 | 独立復旧秘密の保管・責任・取出し | 合成データで復旧設計を試験する | R0前 | 復旧管理者／G09 |
| Q11 | データ量、同時数、CPU/RAM、RPO/RTO | 数値を性能保証としない。合成負荷を計測 | R0容量、R1受入 | 運用責任者／実測 |
| Q12 | MR KMS切替とOpenBao復元 | 未実証の自動切替を保証しない | R1前 | AWS・運用担当／G10 |
| Q13 | IdP、本人対応、失効、session、membership鮮度 | AuthContextとdeny testsを先行。公開認証bypassは禁止 | R1前 | IdP/Slack管理者・実装担当 |
| Q14 | WSL内packages／containers | 既存方式と無人復旧を優先。Docker Desktop必須にしない | D1前 | 実装・運用担当 |
| Q15 | Embedding model、license、revision、次元、runtime | P1でfakeとjob整合性。P3までに実モデル合格 | P3完了前 | 実装担当＋外部送信時は組織承認 |
| Q16 | 日本語通常検索の索引／辞書 | literalを基準にpg_trgm等を比較 | P3完了前 | 実装担当／短語・記号・p95 |
| Q17 | 添付・rawの暗号形式、一時領域、配信 | 標準ライブラリで合成object試験。独自暗号は作らない | R0前 | セキュリティ・実装担当 |
| Q18 | 一般Web公開と管理経路、TLS | D0/D1は非公開。Tailscale全員必須は未決 | R1前 | ネットワーク・組織責任者 |
| Q19 | 旧ログ形式、取得済み範囲、添付、権利 | 新着系とは独立してサンプル解析 | 旧実ログimport前 | データ管理者・実装担当 |
| Q20 | 継続運用担当、通知先、更新・退職時の移管 | 秘密なし運用手順と通知IFを先行 | R1前 | 組織・運用責任者 |
| Q21 | API limit・mode・timeout・response上限 | API分冊の試験初期値。literal/semanticは初期必須 | P3→R1 | 実装・運用担当／負荷とUX |

### 3.1 値を勝手に確定しない項目

会社の保存許可、保存期間、削除要請、課金、一般公開範囲、復旧秘密の担当者は実装者の技術判断だけで承認しない。反対に、内部型やfixture命名、仮の並列数などは設計提案として記録し、外部許可なしに安全な開発を進められる。

## 4. 検証ゲート

主設計のG番号を維持し、新規項目をG13〜G18として追加する。

| ID | 対象 | 合格基準 | v1.1作成時 |
|---|---|---|---|
| G01 | TPMテスト鍵 | Platform Crypto Provider・非exportable・通常PFX export拒否 | 旧実機記録あり。今回再試験なし。本番鍵ではない |
| G02 | サービスIDとTPM | 人のログインなしで必要な署名ができ、許可先を限定できる | 未検証 |
| G03 | 経路A | 長期AWS secret常置なしでRoles Anywhere→KMS→OpenBao cold start | 未検証 |
| G04 | 経路B | TPM認証→Bao token→pg_tde、更新・失効・atomic置換・再読込・OS境界 | 未検証 |
| G05 | 全保存物の暗号化漏れ | table/index/TOAST/WAL/統計/temp/raw/file/log/swap/dumpを点検 | 未検証 |
| G06 | アーカイブ認可と検索 | 普通／意味検索、件数、snippet、thread、fileで越権なし | 未検証 |
| G07 | 無人起動 | Windowsサインイン画面のまま、ネット復旧後に収集・APIが再開 | 未検証 |
| G08 | 通常復元 | 正しいDB/WAL/file/Bao snapshot/key versionから復元 | 未検証 |
| G09 | KMS/TPM独立復元 | 元KMS・TPM・Baoなしで系統Eから再構築 | 未検証 |
| G10 | MR切替 | 主region不通の実Bao保存物を副region設定で解除 | 未検証 |
| G11 | F1コピー対照 | 整合したコピーを、正しい鍵ありでは復元でき、鍵なしでは不可 | 未検証 |
| G12 | 更新・故障時の動作 | 証明書・依存更新、network断、容量、rollback | 未検証 |
| G13 | Slack能力・承認 | 最小対象・scope、history/replies/file/member/eventを実確認 | 未検証 |
| G14 | 取り込み整合性 | duplicate、逆順、cursor失効、crash、partial data、coverageを試験 | 未検証 |
| G15 | 意味検索の初期完成 | 実モデル、TDE、編集/削除/権限、再構築、exact/必要ならANN、負荷 | 未検証 |
| G16 | 保存・削除・復元方針 | raw・本文・file・vector・backupの扱いが一貫、旧本文の再公開なし | 未検証 |
| G17 | Web公開の防御 | session失効、cache、XSS/CSRF/SSRF、添付直リンク、request上限 | 未検証 |
| G18 | 容量・性能・業務影響 | 登録数と同時数を分け、受信遅延・検索p95・CPU/RAM等を測定 | 未検証 |

### 4.1 G14の投入前必須ケース

R0前に少なくとも、同じmessage/eventの再送、親後着、古いhistoryと新editの逆順、delete後の旧import、commit失敗時のcheckpoint不変、worker lease失効回収、cursor失効後の時間窓再走査、unknown／不足権限のcoverage記録を合成環境で合格させる。R1前には実運用を模した切断・再接続・大量backfill競合を含む全対象を合格させる。

### 4.2 G16の投入前必須ケース

Q08でpolicyを承認し、raw/revision/file/vectorそれぞれの保持設定、delete後の通常閲覧拒否、非同期embeddingによる復活防止、保持期限処理、backup復元の公開停止・最新削除台帳の再適用を合成データで確認する。D0のテストは実際の会社方針の承認を代替しない。

### 4.3 G15の意味

pgvector拡張がインストールできる、vector列がある、fake vectorで結果が返る、の3点だけではG15合格ではない。実モデルとtokenizerの固定、日本語言い換え検索、原文更新への追従、失効・削除、再生成、TDE併用と復元、資源負荷を必要とする。モデルの精度基準はQ15で決め、サンプルだけ良い結果になったことを汎用精度として宣伝しない。

## 5. データ区分別の開始条件

| 区分 | データと公開 | 進む条件 | 停止条件 |
|---|---|---|---|
| D0 | 合成fixture、ローカル非公開 | P0確認、秘密なし、使い捨てテスト環境 | 実会社データ混入、認証bypassの公開、既存DBへの破壊操作 |
| D1 | 合成データで本番相当構成、テスト用Slack | 使用するtoken／資源の承認、対象を合成に限定 | 合成外データ取得、平文を本番領域へ混ぜる |
| R0 | 承認済み少数channelの実データ、一般公開なし | Q07/Q08/Q09/Q10/Q17の必要項目確定、G02〜G05/G08/G09/G11/G13、G14/G16投入前ケース | 鍵不足の平文fallback、保存承認なし、復元不能、raw等の漏れ |
| R1 | 約200人の対象メンバーへの認可付き公開 | R0＋Q13/Q18確定、G06/G07/G12/G14〜G18、MRを要件に残すならG10 | 失効不明、direct fileや検索漏えい、初期semantic未完成、無人復旧未達 |

R0を「試運転だから保護不要」と扱わない。逆に、R0が未達だからdomain・API契約・fake providerの開発を全部止める必要もない。未決の項目は影響する経路だけ止める。

## 6. 証跡のテンプレート

```text
test_id:
phase_and_data_class:
related_requirement_ids:
related_decision_ids:
software_versions_and_digests:
host_runtime_and_service_identity:
dataset_id:                # 合成か承認済みか。本文は貼らない
preconditions:
steps:
expected_result:
actual_result:
commands_executed:
evidence_paths:            # 秘密・本文を除いた記録
result:                    # pass / fail / not_run
remaining_risks:
reviewer_and_date:
```

ファイルを作成しただけで`pass`にしない。Markdown・HTMLのリンク検証は文書の検証であり、G01〜G18のシステム試験とは別である。

## 7. 要件変更と不合格時

固定版同士が動かない、TPMへの無人アクセスが成立しない、TDE対象外から本文が出る等の場合、該当経路の本番化を停止する。原因、試した版、代替案の利点・新しいリスクをADRに書き、要件変更の承認を得る。

暗号化を外す、秘密鍵をexportする、root tokenを常置する、データを無承認で外へ移す、管理者権限を一方的に削る等で合格にしない。

MR構成が未成立なら、主region設定を変えれば必ず動くと書かず、G10を未合格のまま残す。独立復旧系を含む代替DRを設計変更として明示した場合にのみ要件を更新する。

## 8. 初回に埋める進捗記録

| 項目 | v1.1作成時の値 |
|---|---|
| 現在phase | 計画改訂完了。P0の実環境調査は未実施 |
| 既存repoパス | 未確認 |
| 次の作業 | P0→P1/I01〜I06の最小slice |
| 作業に使うデータ | 合成fixture |
| Slack接続 | この改訂では未実施 |
| AWS／TPM統合 | この改訂では未実施 |
| 本番DB・migration | この改訂では未操作 |
| UI／チャット選定 | 保留を維持 |
| 実モデルsemantic | 未実装・モデル未選定。初期必須のまま |

## 9. 参照

旧版のR01〜R10・G01〜G12・Q01〜Q12を維持し、後の合意に合わせて更新した。[主設計](SlackLogger_Detailed_Design.md)第2・21・24章、[実装計画](SlackLogger_Implementation_Plan.md)、[API分冊](SlackLogger_API_Data_Model.md)を併読する。Markdownのため固定ページ番号なし。
