# AWS費用の概算（2026-09-30）

> **状態（2026-11-08）**：未導入の検討資料。AWS の資源は作っていない。方式の比較は [AWS 鍵管理方式の比較](aws-key-management-comparison.md)。

公式公開料金に基づく見積り。AWSアカウント・無料枠残量・請求は未確認であり、資源作成や契約変更は行っていない。

## 前提と結論

- OpenBaoは共有PCのWindows、PostgreSQL/Rust Collector/APIはWSL。AWSにEC2/RDSを置かない。
- KMS対称customer managed keyを1リージョンに1本作り、OpenBaoのAWS KMS sealに使う。初回見積りは未rotation。
- TPM/CNGでの署名、Roles Anywhere認証には組織の既存CAまたは別途管理する外部CAを使う想定。AWS Private CAは必須ではなく、今回見積りには含めない。CA秘密の別保管・発行/失効の運用は別途必要。
- KMSの対象API操作がaccount全リージョン合計の月20,000件無料枠内なら、KMS料金は月1 USD。これは全構成の費用上限ではない。
- 200人の閲覧・5分ごとのSlack取得を、同数のKMS操作として数えない。DB鍵はOpenBaoから取得し、KMSはseal wrapping用。OpenBao/プラグインの実際のAPI回数は導入検証で計測する。

## 単価と計算

| 項目 | 公開料金／前提 |
|---|---|
| KMS鍵保管 | 1 USD/鍵/月、時間按分。無料リクエスト枠とは別 |
| 対称暗号操作 | 通常商用リージョンでは無料枠超過分0.03 USD/10,000件 |
| KMS対象操作の無料枠 | account全リージョン合計20,000件/月。非対称暗号操作など例外あり |
| IAM Roles Anywhere | 追加利用料金なし。呼び出すKMS等の料金は別 |
| CloudTrail Event history | 最近90日の管理イベントは追加料金なし |
| EC2/RDS | 今回は使用しないため0 USD |

対象操作だけを使い、他のAWS用途が無料枠を消費していない条件で、

`KMS月額 = 鍵数に応じた保管費 + max(0, 対象リクエスト数 - 20,000) / 10,000 × 0.03 USD`

| 対象リクエスト/月 | 鍵1本のKMS月額（未rotation） |
|---:|---:|
| 1,000 | 1.00 USD |
| 10,000 | 1.00 USD |
| 100,000 | 1.24 USD |
| 1,000,000 | 3.94 USD |

為替を説明用に1 USD=150円と置けば、1 USDは税抜150円、消費税10%なら165円。実際の換算・課税は請求条件による。

## 見落としやすい追加費用

- **鍵rotation**：最初と2回目のrotationは、それぞれ1 USD/鍵/月を加算。基本1 USDが2 USD、3 USDとなる。増加は2回目で上限となる。セキュリティ要件に沿ってrotationを設定し、費用だけで無効化しない。
- **multi-Region**：primaryとreplicaは別々に課金。primary1本＋replica1本なら未rotationで2 USD/月。復旧構成の自動切替実証とは別。
- **AWS Private CA**：general-purposeは400 USD/CA/月、short-livedは50 USD/CA/月（証明書有効期間最大7日）。証明書発行も別料金。30日trialはCA運転費のみの免除で、発行費は有料。期限後の料金に注意。Roles Anywhereに必須ではない。
- **監査の長期保管**：CloudTrail管理イベントのS3への最初の1コピーの配信は無料だが、S3保存/リクエスト等は別。90日履歴と長期・独立保存の運用要件は別。
- **DB/添付backupのS3保存**：保存容量・世代・PUT/GET・取得/転送量で変わるため本見積りには含めない。ローカル原本のサイズをそのままbackup総量としない。
- CloudWatch、Secrets Manager、有料サポート、PrivateLink/NAT/CloudHSM等は採用する場合に別計算。今回自動的に追加しない。

## 無料枠と新規アカウント

- KMSの20,000件無料枠は**リクエスト**が対象で、customer managed keyの月1 USDは無料にならない。AWS-managed keyの無料保管と混同しない。
- 新規顧客は100 USDの初期クレジットと追加条件により最大100 USDのクレジットを得られる。対象サービス・残高・資格が確認できれば、一時的に鍵保管費を相殺できる。既存/過去のAWS利用者への自動付与を前提にしない。
- Free planは開設6か月またはクレジット枯渇で終了し、accountは閉じられ資源へのアクセスを失う。継続するDBの自動解除を期限付きplanに依存させない。Paid planでも新規顧客の対象クレジットは利用可能だが、資格/残高/有効期限は実accountで確認が必要。
- 費用はクレジットなしで予算化し、無料枠/クレジットは割引として扱う。月5 USD程度の予算通知を候補にするが、通知は課金の強制停止ではない。KMS鍵を削除/無効化して費用を抑えると復旧不能になり得るため行わない。

## 根拠

1. [AWS KMS pricing](https://aws.amazon.com/kms/pricing/) — 鍵保管、rotation、replica、20,000件無料枠、対称操作の例。
2. [AWS CFM KMS spend guidance](https://catalog.workshops.aws/awscff/en-US/playbooks/security/kms/1-general-spend) — 商用リージョンの操作単価。
3. [AWS公式：IAM Roles Anywhere](https://aws.amazon.com/about-aws/whats-new/2023/09/iam-roles-anywhere-govcloud-regions/) — Roles Anywhereの追加料金なし、外部CAの登録とPrivate CA別料金。
4. [AWS Private CA pricing](https://aws.amazon.com/private-ca/pricing/) — CA運転費、発行費、trial。
5. [AWS CloudTrail pricing](https://aws.amazon.com/cloudtrail/pricing/) — 90日履歴、最初の管理イベントコピー、S3別料金。
6. [AWS Free Tier FAQ](https://aws.amazon.com/free/free-tier-faqs/) — 新規資格、クレジット、Free plan期限、Paid plan。
7. [OpenBao AWS KMS seal](https://openbao.org/docs/configuration/seal/awskms/) — seal wrapping、Encrypt/Decrypt/DescribeKey。ページは2.7.x。導入版の互換性・呼出回数を実証したものではない。

これらは2026-09-30確認の公開情報。概算は料金改定・為替・税・組織の既存利用状況で変わる。
