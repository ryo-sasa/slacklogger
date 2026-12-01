# SlackLoggerのWeb提供方式：Cloudflareと他サービスの比較

調査日：2026-10-08。設計比較・提案であり、サービスの登録、契約、外部公開、実機設定、構成変更を実施した記録ではない。金額は原則USD、税別の公開価格。既存のAWS鍵管理、PCの電気・回線、運用作業の費用は別。

**選択結果（2026-10-08）**：利用者は、購入ドメインなしの現在案（workers.dev＋Worker＋VPC＋Tunnel）で進める方針を選択した。この案は採用され、本番で稼働している（現行の構成は [Cloudflare 経由の公開](../cloudflare.md)）。以下の比較は選択理由と将来の見直し材料として保持する。

## 1. 結論

現在の「workers.dev＋小さなWorker＋Workers VPC＋Tunnel＋06上のRustアプリ」は、独自ドメインを購入せず、利用者にVPNを導入させず、既存のアプリ・DBを活用して試用する条件に適している。一方、Workers VPCはベータ版で、workers.devも公式には業務上重要な本番サービスより個人・試作用途を想定している。したがって、あらゆる条件で最善、または200人向けの正式提供まで検証済みの構成という評価にはしない。[S01–S04]

ドメインの取得・更新費用を許容できるなら、「独自ドメイン＋通常のCloudflare Tunnel＋06のRustアプリ＋Slack個人ログイン」の方が常用構成として単純になる。WorkerとVPC Serviceを経由せず、UI・認証・APIを一つのホスト名で提供できる。Cloudflare AccessはTunnelの必須構成要素ではないため、個人認証をアプリで実装する場合、200人分のAccess契約をこの構成の前提にしない。[S05–S07]

Cloudflareを利用できない場合は、小型VPSを公開入口にして、VPSと06だけをサーバー間トンネルで結ぶ構成が有力。ただしVPSのOS更新、公開ポート、証明書、トンネル再接続を管理する仕事が増える。VercelやNetlifyにUIだけを移す案は、06への接続問題を別途解決する必要があるため、現在の目的だけなら優先度が低い。

今回の優先順位は次の通り。

1. ドメイン費用ゼロで早く試す：現在案を限定試用に使う。
2. 小さな継続費用を許容して常用を単純化：独自ドメイン＋通常Tunnel。
3. Cloudflareを使えない：VPS＋サーバー間トンネル。
4. 06の停止から独立したい：アプリ・DBのクラウド移行を別の設計案件として評価。

## 2. 比較の前提

- 潜在利用者は約200人、同時利用は通常一桁。
- 利用者はブラウザだけでアクセスし、利用者端末へのVPN導入を要求しない。
- 現在は独自ドメインを所有していない。無料または低額を優先する。
- Rust API、Collector、PostgreSQLを06のWSLに置く既存構成をまず活用する。
- OpenBaoをWindows側へ配置し、TPM等と連携する方針は、Webの入口選定と別の設計事項。
- Slackで本人確認し、許可グループかつ現在参加している収集・閲覧許可済みチャンネルだけを見せる。
- UIの配置変更だけで、ログ・DB・復号鍵をクラウドへ移すとは決めない。
- 添付ファイルの実体保存・配信機能の拡張は今回の優先事項に含めない。

「VPNなし」は利用者の操作条件として扱う。VPSと06の間だけにトンネルやVPNを設けても、利用者がVPNクライアントを必要としなければ、この条件とは両立する。ただしサーバー側のネットワーク設置許可や運用作業は必要になる。

また、200人の登録者と、200人の同時アクセスと、200席のクラウド管理者契約は別の数値。価格を比較するときに混同しない。Vercelのデプロイ担当者席やTailscaleのtailnet参加者席を、そのままSlackLoggerの閲覧者200人へ掛け算しない。

## 3. 一覧比較

| 構成 | 購入ドメインなし | 06の非公開APIへの経路 | 公開価格の目安 | 主な評価 |
|---|---|---|---|---|
| workers.dev＋Worker＋VPC＋Tunnel | 対応 | VPC Service＋Tunnel | Workers無料枠、Paidは月$5〜。VPCはベータ中無料 | 初期費用に強い。ベータとWorker制限を考慮 |
| 独自ドメイン＋通常Cloudflare Tunnel | 通常の公開ホスト名方式にはドメインが必要 | Tunnel | ドメイン実費。TunnelはFreeプランでも利用可能 | 既存06構成を常用する場合の単純さに強い |
| VercelのUI＋別の接続経路 | vercel.appを利用可能 | 別途必要 | 業務用途ならPro月$20〜＋接続経路 | UI開発支援は強いが、今回の接続問題は残る |
| NetlifyのUI＋別の接続経路 | netlify.appを利用可能 | 別途必要 | Freeあり、300クレジット制＋接続経路 | 無料の商用利用は候補。構成要素が増える |
| 小型VPS＋06への逆向きトンネル | 技術的な選択肢はあるが、通常は管理可能なDNS名を推奨 | 自分で構成する | 例：DigitalOcean Basic月$4〜＋名前・追加費用 | Cloudflareから独立。OSと接続の運用負担が増す |
| ngrok＋06 | サービス提供名を利用可能 | ngrok Agent | Free、Hobbyist月$10、Pay-as-you-go月$20＋従量 | 接続開始は容易。無料の月間要求数が小さい |
| Tailscale Funnel＋06 | ts.netを利用可能 | Tailscale Funnel | 業務向けプランを確認 | 利用者VPN不要、リレーで本文を復号しない。ベータ・帯域制限あり |
| Render等へアプリ・DBを移す | onrender.com等を利用可能 | 06に依存しない設計へ変更 | アプリ、DB、Collector等の費用を積算 | 06依存を減らせるが、今回の入口追加より変更が大きい |

上の最低価格は負荷試験済みの推奨スペックではない。たとえば月$4のVPSや最小サイズのマネージドDBで、SlackLoggerの必要性能を満たすという意味ではない。

## 4. 現在案の強みと弱み

```text
ブラウザ
  → workers.devのHTTPS URL
  → 静的UI／小さなWorker
  → Workers VPC Service
  → Cloudflare Tunnel
  → 06のRust認証・API
  → PostgreSQL
```

Workers VPCは、公開インターネットから直接到達できないサービスをWorkerから呼ぶ機能。対象のホストとポートをVPC Serviceとして登録できるため、Webアプリの入口だけを接続先にできる。利用者がAWSやVPNを用意するものではなく、AWS VPCを別途契約する意味でもない。[S01]

### 強み

- Cloudflareが提供する固定のworkers.dev名とHTTPSを利用できる。
- 外部から06へ新たに受信ポートを開く構成を避けられる。
- DBとCollectorの配置を活用し、Webの入口から先に実装できる。
- UIの静的ファイルはCloudflareから直接配信でき、06への転送負荷を減らせる。
- クラウド側の実装を小さな転送処理にとどめ、認証・認可・検索はRust側へ集約できる。
- 現在の想定では無料枠から試用し、計測を基に有料化を判断できる。

### 弱み

第一に、Workers VPCはベータ版である。公式は機能・APIが一般提供前に変わり得ると明記し、無料なのもベータ期間中という条件付き。公開資料から将来の料金やベータ終了日を確定できない。[S01][S02]

第二に、workers.devは購入ドメイン不要という利点と、サービス提供者の名前・運用条件に依存する側面を持つ。公式は業務上重要な本番サービスについて独自ドメインまたはルートを推奨している。利用禁止という記載ではないが、正式提供の安定性を判断する材料になる。[S03]

第三に、Workerには実行時間や要求数の制限がある。Freeはアカウント全体で1日10万要求、CPU時間は要求ごとに10ms。ネットワーク応答待ちの時間はCPU時間に含まれないが、認証や本文変換をWorkerへ大量に載せれば消費が増える。小さな中継に保ち、Rust側で主要処理を行う設計が合う。[S04][S28]

第四に、06が停止すればAPIと検索は停止する。CloudflareからWelcomeページを表示できても、ログを閲覧できることとは別。公開入口の可用性だけを改善しても、06、WSL、回線、DB、鍵取得の可用性は自動的には改善されない。

## 5. 通常Cloudflare Tunnelとの比較

```text
ブラウザ
  → https://logs.<管理するドメイン>
  → Cloudflare Tunnel
  → 06のWeb入口
       ├─ UI
       ├─ Slackログイン
       └─ Rust API → PostgreSQL
```

通常の公開アプリケーション用Tunnelでは、Cloudflare上のドメインと公開ホスト名を使う。cloudflaredが06側からCloudflareへ接続し、指定したローカルWebサービスへ要求を届ける。公開IPや受信用ポート開放を06に用意しないという性質は現在案と共通している。[S05][S06]

この構成の実務上の利点は、WorkerとVPC Serviceを置かずに済むこと。Workersの10万要求／日や10ms CPU上限を、通常Tunnelを通るだけの要求に適用してはいけない。Workers公式でも、Workerに到達した要求を課金・上限の対象としている。もちろん、他のサービス条件やアプリ側の負荷上限がなくなるわけではない。[S28]

SlackログインをRustで実装すれば、Cloudflare Accessは必須ではない。公式にもAccessは認証層として追加するものであり、Accessを作らずTunnelを公開すれば、ネットワークとしては誰でも到達できると説明されている。したがって、アプリ側は未認証アクセスを拒否する必要がある。Tunnel単独を「メンバーだけが利用できる仕組み」と評価しない。[S07]

費用はドメインの取得・更新実費が追加される。料金はTLD、登録事業者、初年度割引、更新額に依存するため、今回の調査で固定の年間額は見積もっていない。初年度価格だけを長期費用として使わず、利用する名前の更新額まで確認する。

常用時に管理する接続部品を減らしたい場合、この追加費用には合理性がある。独自ドメインは将来入口をVPSへ変える場合にも同じURLを維持しやすい。ただしCookieやSlackの登録戻り先、キャッシュなどの変更確認は必要で、「ドメインを追加すれば無試験で移行できる」という意味ではない。

## 6. Vercel・Netlifyと組み合わせる案

### 6.1 UIだけを移しても残る課題

```text
ブラウザ → Vercel／NetlifyのUI
                   │
                   └→ 別途用意したAPI接続経路 → 06
```

HTML、CSS、JavaScriptを配信するサービスと、06に到達する仕組みは別。利用者のブラウザから127.0.0.1へ接続すれば、それは利用者本人の端末を指す。VercelやNetlifyのサーバーから127.0.0.1へ接続しても06にはならない。静的UIを置くだけで、内部のWSLへ経路が作られることはない。

両サービスは外部APIへのプロキシ機能を備えるが、それは接続可能な宛先へ転送する機能。06に届くTunnel、公開ゲートウェイ、または専用のプライベート接続が別途必要になる。[S11][S16]

VercelにはEnterprise向けSecure Computeがあり、オンプレミスのsite-to-site VPN等を用いたプライベート接続も文書化されている。したがって「Vercelは内部APIに絶対接続できない」という説明は誤り。ただし今回の小規模・低費用のUIホスティングと同じものではなく、料金は問い合わせで、導入・運用するネットワーク構成も追加される。[S12]

### 6.2 費用の違い

Vercel Hobbyは非商用の個人用途に限定される。業務で使う場合はPro等を前提に確認する。現在のProは月$20のプラットフォーム料金にデプロイ担当者1席と利用クレジットを含み、追加のOwner／Member席は月$20ずつ。これはWebアプリを使う200人の閲覧者に対する席料金ではない。[S09][S10]

Netlifyは公式の説明でFreeプランの商用利用を認めている。ただし現行のFreeは300クレジット制で、要求数だけでなく、転送量、計算量、本番デプロイも消費対象。公開表では本番デプロイ15クレジット、転送1GBあたり20、要求1万回あたり2クレジット。大量の画像や頻繁なデプロイでは、API要求数だけを見た試算が外れる。[S13][S14]

Netlifyのnetlify.app URLは自動HTTPSに対応し、ドメイン購入は必須ではない。[S15] ただし無料でUIを配信できることと、06に接続するための追加費用が不要であることは同義ではない。

### 6.3 組み合わせが有利になる場面

Vercel等のプレビュー、共同開発、デプロイ履歴、フロントエンドのビルド環境をすでに組織が使っている場合は、それを活用する価値がある。また、将来フロントエンドを大きく変更し、アプリ配信の仕組み自体が主な開発課題になれば再評価できる。

現段階のSlackLoggerでは、既存UIを安全に配信し、RustのAPIへ接続することが中心。CloudflareでUIを配信できるのに別の静的ホストを足すと、URL、キャッシュ、認証Cookie、デプロイ先、ログの管理が増える。ブラウザから別オリジンのAPIを呼ぶならCORS・Cookie設計が必要で、同一オリジンのプロキシを置くなら転送段が増える。この追加負担に見合う開発上の利点があるかで判断する。

## 7. Cloudflareを使わないサーバー・Tunnel候補

### 7.1 小型VPSを公開入口にする

```text
利用者 → HTTPSのVPS入口
               ↓ サーバー間だけの暗号化トンネル
             06のRust API → DB

接続の開始：06側 → VPS
```

VPSにCaddy等のWeb入口を置き、06から逆向きSSHトンネル、WireGuard等のサーバー間接続を維持する構成。利用者は普通のHTTPS URLを開き、VPNアプリを導入しない。06が外から直接到達できるIPを持たなくても、06からVPSへの通信が許可されれば構成できる。

参考価格としてDigitalOceanのBasicの掲載最小構成は月$4、512MiB RAM、1vCPU、10GiB SSD、500GiBの月間転送枠。Bundled Planの公開IPv4は追加料金なしと説明される。転送超過やバックアップ等は別費用で、月$4はすべてを含む運用料金ではない。[S17][S18]

これはIaaSであり、OS、アプリ、データは利用者が管理する。VPS側のセキュリティ更新、管理アクセス、証明書、自動更新、トンネル監視と再接続、転送ルール、レート制御が必要。Cloudflareの依存を減らす代わりに、管理者の作業と責任が増える。小さなVMでHTTP中継をすることと、必要な運用を継続できることを分けて評価する。

VPSを使うなら購入ドメインが絶対必要、というわけではない。2026年にはLet's EncryptのIPアドレス証明書が一般提供されており、公開IPをHTTPSの宛先にする技術的な選択肢もある。ただし証明書は160時間の短期で、対応ACMEクライアント、自動更新、Webサーバーへの反映、Slackの戻り先との適合を確認する必要がある。[S29]

Caddyの通常の自動HTTPS説明は公開DNS名を前提としており、IPアドレス向けの既定ローカル証明書を、そのまま全利用者のブラウザで信頼される証明書と扱えない。[S30] 初回の常用導入では、管理しやすい安定したDNS名を用意する方が説明・保守が容易という判断になる。

### 7.2 ngrokを使う

ngrokは06のAgentから接続し、サービス側のHTTPS URLを提供する点で、最短の試用候補になる。Freeはアカウントに固定された自動割当の開発用ドメインを持ち、接続時間の一律タイムアウトはない。一方、現在の無料枠は月20,000 HTTP要求、送信1GBで、HTMLをブラウザで開く際に警告の中間画面が入る。[S19]

月$10のHobbyistは警告画面がなく、100,000要求・5GBを含む使用クレジット制。クレジットを使い切ると期間終了まで停止する。チームの本番トラフィック向けと位置づけられるPay-as-you-goは月$20の基本料金と従量課金で、ドメイン等も含めて必要構成を積算する。[S20]

Freeでずっと起動してよいことは、無料枠の量が200人向けの自動更新に足りることや、稼働保証があることを意味しない。今回のUIは継続的なAPI読み取りがあるため、無料要求数の「日」と「月」の違いが重要になる。短いデモには有力だが、常用候補としては先に要求数を見積もる。

### 7.3 Tailscale Funnelを使う

Funnelはインターネットからローカルサービスへ接続する仕組みで、閲覧する人がTailscaleを使う必要はない。Tailscale Serveはtailnet内の利用向けであり、Funnelとは区別する。Funnelでは端末側にTailscaleを導入し、tailnetのts.net名でTLS接続を提供する。[S21]

特徴はTLSの終端が公開リレーではなくホスト側のTailscaleサービスにあり、リレーは内容を復号できないと公式に説明されること。仲介サービスでログ本文を復号することを避けたい場合に、比較上の意味がある。これはSlackの個人認証やチャンネル認可を代行するという意味ではない。

一方、Funnelも現在ベータ版で、変更できない帯域制限があり、その数値は今回確認したページで示されていない。Personal無料プランは非商用向けであり、会社の利用を無料と仮定しない。公式のStandard掲載価格は月$8／tailnet利用者だが、Web閲覧者全員がtailnetに参加する構成ではないため、200人分と掛け算しない。必要な運用者席・契約条件を確認して見積もる。[S22]

以上から、FunnelはCloudflareの処理範囲と異なる有力候補ではあるが、現在案のベータ依存を避けたいという理由だけでは優位にならない。

## 8. Render等に全部移す場合

UIだけでなくRustアプリ、Collector、DBをクラウドへ移せば、06の停止・回線断からサービスを独立させることができる。ただしログ保存場所、秘密情報の管理、バックアップ、DB拡張、鍵取得の経路が変わる。公開入口を追加する案と同じ工数・変更範囲で比較しない。

Renderの掲載価格では、最小の有料Web／Worker計算資源は月$7、最小の有料Postgres計算資源は月$6。別サービスとしてCollectorを常駐させれば、そのサービスの費用も別。したがって月$7をSlackLogger全体のクラウド運用料金と説明するのは不正確である。最小の2項目を足した月$13も、性能やDB容量を確認した正式見積もりではない。[S23]

永続ディスクは別料金で、無料Webサービスには付けられない。通常のサービスのローカルファイルは、永続ディスク外に書くと再デプロイや再起動で失われる。永続ディスクは一つのサービスインスタンスだけから利用でき、ディスクを付けるとゼロダウンタイムデプロイの制約も生じる。[S25]

無料Webサービスは15分アクセスがないと停止し、再起動に約1分かかると説明される。Free Postgresは1GB固定で30日後に期限切れとなり、バックアップも提供しない。長期のSlackアーカイブ保存先として、これらの無料試用条件をそのまま採用しない。[S24]

既存設計のpg_tdeやWindows TPMに結びつけた認証を、マネージドPostgresや任意のクラウドへそのまま持ち込めるとは未確認。必要な拡張の対応、鍵管理の代替、復旧手順、移行中の整合性を設計することになる。既存のTPM認証に引き続き06を必要とするなら、アプリをクラウドへ移しただけで06依存が完全になくなるともいえない。

将来、常時提供が優先され、06に保管する要件を変更できるなら再評価する価値が高い。今回の動くプロトタイプを先行する方針では、まず入口と個人認証を完成させる方が変更範囲を抑えられる。

## 9. セキュリティの公平な比較

### 9.1 どの入口でもSlackLoggerの認可は必要

Sign in with SlackはOIDCに基づく本人確認であり、ワークスペースIDとユーザーID等を得られる。ログイン用のopenid／profile等と、投稿取得・チャンネル情報取得のAPI権限は別のOAuthフローで扱う。ホスティング先を変えても、これらが不要になるわけではない。[S26]

さらに、チャンネルAPIの結果はトークンの権限と参加状況に依存する。たとえばusers.conversationsをBotトークンで呼ぶ場合はBotが参加する会話が対象であり、user指定もBotとその利用者が共有する会話の絞り込みになる。ログイン用のIDトークンを受け取るだけで、全チャンネルの正確な閲覧許可一覧が得られると設計してはいけない。[S27]

必要なのは、許可されたワークスペースと利用者、収集許可、閲覧許可、鮮度のある参加情報を、サーバーで一貫して照合すること。チャンネル一覧、本文、スレッド、検索、件数、画像等の付随APIにも同じ判定を使う。現在の本人用Mac自動認証は、この多人数認証の代わりにならない。

### 9.2 暗号化通信の終端を比較する

Cloudflareの通常のWebプロキシは、キャッシュや検査等のために通信を復号すると公式に説明される。DBを06に置いていても、ブラウザに表示するログの通信はCloudflareが処理する。HTTPSや暗号化されたTunnelがあることと、仲介者が一切内容を扱えないことは別。[S08]

Tailscale Funnelは、リレーが通信を復号せず、ホストのTailscaleサービスがTLSを終端する。この違いは、組織が許容する第三者処理の範囲に関係する。[S21] VPSもHTTPSをVPSで終端するか、TLSを通したまま06で終端するかで処理範囲が異なる。後者は証明書や転送方式の設計が増えるため、単純なCaddy HTTPプロキシと同じものとして扱わない。

したがって「Cloudflareなら常に最も安全」「自分のVPSなら仲介者に一切見えない」という単純な順位は付けない。TLS終端、公開範囲、認可、管理者、ログ保存、更新責任を具体的に比較する。

### 9.3 検索避けとキャッシュ

noindexは検索エンジンへの掲載抑制であり、アクセス制御ではない。どの方式でも共通の説明・ログイン画面を表示し、未認証のAPIには本文・チャンネル情報を返さない設計にする。

認証済みAPI応答を利用者間で共用キャッシュしないことも共通。VercelとNetlifyの外部プロキシにも上流のキャッシュ指定を利用する機能があるため、単に「APIを中継するだけ」として設定を省略しない。[S11][S16] ブラウザへ配信する静的ファイルには、実ログ、利用者別情報、Botトークン、Client Secretを含めない。

## 10. 費用と性能の受け止め方

仮の例として、9人が1日8時間、1分ごとに2要求を送るなら、定期更新だけで次の量になる。

```text
9人 × 8時間 × 60分 × 2要求 = 8,640要求／日
30日間の同条件利用 = 259,200要求／月
```

これは実測ではなく比較用の計算。ログイン、画面切替、検索、過去ページ、画像、再試行、複数タブ、未認証アクセスは別で、実際には一更新で追加要求が出る場合もある。200人の全員が一日中使うとは仮定していない。

この例だけでも、Workersの10万要求／日とngrok Freeの2万要求／月は同じ大きさの枠ではないと分かる。Netlifyは要求数に加えて転送量やデプロイ等もクレジットを消費する。VPSは一般にWorkerの要求数課金とは違うが、CPU・メモリ・回線・転送枠という制約がある。料金表の「無料」だけで比較しない。[S04][S13][S19]

WorkersのFree日次上限はアカウント全体でUTC午前0時にリセットされ、超過時にはエラーになる。ルート向けにはfail-open設定の説明もあるが、workers.devのみのVPC中継に、無条件で使える代替経路があると解釈しない。上限到達で認証を迂回する設計は採用しない。[S28]

一方、有料Workersの月$5はアカウントの基本料金で、200人分を掛けるものではない。無料枠で十分か、有料化が必要かは、通常利用・ピーク・不正な要求を含めた実測で判断する。ベータ終了後のVPC料金は、現在の月額見積もりで保証しない。[S02][S04]

性能について最も大きい未確認項目は、06のCPU・ディスク・メモリ、DBの索引と検索計画、同時検索、上り回線、Collectorとの競合。入口をVercelへ移すだけでDB検索が速くなる根拠はない。同時9人という条件は負荷試験の入力として使い、200人以下だから無試験で問題ないとはしない。

## 11. 今後の実装に反映する設計

入口の選択を後から変えられるよう、認証と認可をRust側に置き、Cloudflare独自のユーザー情報ヘッダーを唯一の本人確認にしない。外部URLは設定として管理し、workers.devから独自ドメインへ移る場合はSlackの登録戻り先とセッションCookieを合わせて変更する。

優先作業は次の順とする案が妥当。

1. 対象グループを定義する。最初はSlackユーザーIDの明示リストと、少数の収集許可済みチャンネルで検証する。
2. RustでOIDCの署名・発行者・対象アプリ・有効期限・state／nonceを検証し、個別セッション、ログアウト、失効を実装する。実績あるOIDCライブラリを利用する。
3. 許可者、部外者、別ワークスペース、期限切れ、チャンネル離脱、権限の古い状態を合成データで確認する。本文と検索・件数・スレッドで判定が食い違わないことを確かめる。
4. UIとAPIの06上の入口を整え、Macの本人用中継を使わずに動かす。既存の1人・1チャンネル制限は、単に削除せず明示的な対象集合へ置き換える。
5. 選択した公開入口を合成データで接続し、Cookie、HTTPS戻り先、キャッシュ、本文を残さないログ、通信断時の動作を検証する。
6. 少人数の試用で要求数・転送量・検索応答・同期の遅れを計測し、段階的に対象を増やす。

200人へ広げる工程と、全チャンネルを収集する工程は同一ではない。人数を増やしても、収集・閲覧の許可集合を無条件に広げない。Slack APIの制限は、UIのCloudflare要求数とは別の予算として扱う。

正式常用では、06の無人起動・再接続、DB・鍵取得の復帰、バックアップからの復旧、未完了の保存時暗号化に関する検証を引き続き整理する。これは入口の選定だけで完了する項目ではなく、既存の検証計画と整合させる。現在のプロトタイプで達成した動作と、正式提供の保証範囲を区別する。

## 12. 最終判断と未確認事項

サービスを多く組み合わせること自体は、安全性や信頼性の向上を意味しない。今回必要な「HTTPSで06へ届く」「Slackの本人とグループを判定する」「現在参加しているチャンネルだけ返す」を、少ない管理対象で実現する構成を優先する。

当面の費用ゼロとドメイン不要を強く優先するなら現在案は合理的で、VercelやNetlifyをさらに足す積極的な理由は小さい。常用時の簡潔さを優先できるなら、ドメイン実費を払って通常Tunnelへ寄せる方が、VPCベータ・Workerコード・Worker課金制限を構成から外せる。その費用を避けたいという希望がどれほど強いかが分岐点になる。

Cloudflareによる閲覧通信の処理が組織の条件に合わない場合は、料金とは別軸で選び直す。VPSのTLS終端位置を含めた構成や、Funnelのホスト側TLS終端を比較する。組織に既存の公開HTTPSゲートウェイがあるなら、その運用基盤を使えるか確認することにも価値がある。

未確認のまま残る事項は、実際の利用量と06の性能、必要なサービスの組織利用条件、選ぶドメインの更新価格、各有料契約の税・追加費用、VPCベータ終了後の価格、Funnelの数値的な帯域上限、完全な復旧試験である。公式料金表やドキュメントの確認は、これらの実測・実機検証を代替しない。

## 13. 公式資料

- [S01] Workers VPC：<https://developers.cloudflare.com/workers-vpc/>
- [S02] Workers VPC価格：<https://developers.cloudflare.com/workers-vpc/platform/pricing/>
- [S03] workers.devの用途・名前：<https://developers.cloudflare.com/workers/configuration/routing/workers-dev/>
- [S04] Workers価格：<https://developers.cloudflare.com/workers/platform/pricing/>
- [S05] Cloudflare Tunnel：<https://developers.cloudflare.com/tunnel/>
- [S06] 通常Tunnelの公開手順・ドメイン要件：<https://developers.cloudflare.com/tunnel/get-started/>
- [S07] Accessによる追加認証：<https://developers.cloudflare.com/cloudflare-one/access-controls/applications/http-apps/self-hosted-public-app/>
- [S08] Cloudflare TLS復号の説明：<https://developers.cloudflare.com/ssl/faq/>
- [S09] Vercel Hobby商用制限：<https://vercel.com/docs/limits/fair-use-guidelines>
- [S10] Vercel Pro：<https://vercel.com/docs/plans/pro-plan>
- [S11] Vercel外部プロキシ：<https://vercel.com/docs/routing/rewrites>
- [S12] Vercel Secure Compute：<https://vercel.com/docs/networking/secure-compute>
- [S13] Netlify価格：<https://www.netlify.com/pricing/>
- [S14] Netlify Free商用利用の説明：<https://www.netlify.com/knowledge-base/migrate-to-netlify-from-vercel/>
- [S15] Netlify既定URLのHTTPS：<https://docs.netlify.com/manage/domains/secure-domains-with-https/https-ssl/>
- [S16] Netlify外部プロキシ：<https://docs.netlify.com/manage/routing/redirects/rewrites-proxies/>
- [S17] DigitalOcean Basic価格・管理責任：<https://www.digitalocean.com/pricing/droplets>
- [S18] DigitalOcean課金・転送：<https://docs.digitalocean.com/products/droplets/details/pricing/>
- [S19] ngrok Freeの制限：<https://ngrok.com/docs/pricing-limits/free-plan-limits>
- [S20] ngrok価格：<https://ngrok.com/pricing>
- [S21] Tailscale Funnel：<https://tailscale.com/docs/features/tailscale-funnel>
- [S22] Tailscale価格・Personal用途：<https://tailscale.com/pricing>
- [S23] Render価格：<https://render.com/pricing>
- [S24] Render Freeの停止・DB期限：<https://render.com/docs/free>
- [S25] Render永続ディスク：<https://render.com/docs/disks>
- [S26] Slack OIDC：<https://docs.slack.dev/authentication/sign-in-with-slack/>
- [S27] Slack users.conversations：<https://docs.slack.dev/reference/methods/users.conversations/>
- [S28] Workers上限・CPU時間の定義：<https://developers.cloudflare.com/workers/platform/limits/>
- [S29] Let's Encrypt IP証明書一般提供：<https://letsencrypt.org/2026/01/15/6day-and-ip-general-availability>
- [S30] Caddy自動HTTPS：<https://caddyserver.com/docs/automatic-https>
- [S31] Workers静的配信の課金条件：<https://developers.cloudflare.com/workers/static-assets/billing-and-limitations/>

Workersの静的配信が無料・無制限という記述は、直接静的アセットとして配信する場合を指す。run_worker_first等でWorkerを実行する経路やWorkers Cachingの計上条件は別途確認する。[S04][S31]

## 付録：調査の範囲と問い合わせ

比較の成功条件は、各候補の「利用者VPN不要」「既定URL」「06への到達」「追加費用」「個人認可」「ベータ・運用依存」を公式本文で区別できることとした。Webドキュメントだけを確認し、サービスアカウントや実Slack APIへ接続していない。

初期調査：`site:developers.cloudflare.com workers VPC beta pricing`、`site:developers.cloudflare.com cloudflare tunnel prerequisites domain public hostname workers dev`、VercelのHobby商用制限・Pro・generated URLs・rewrites、RenderのFree・pricing。

追加確認1：ngrokの固定開発ドメイン・月間要求数・警告画面・課金。DigitalOcean Basicの価格・公開IPv4・転送枠・OS管理責任。

追加確認2：Tailscale Funnelの利用者クライアント不要・ベータ・帯域・Personal用途。Netlifyの既定URL・クレジット課金・外部プロキシ。

追加確認3：Cloudflare AccessとTunnelの関係、CloudflareとFunnelのTLS終端の違い。Vercel Secure Computeのオンプレミス接続、Netlifyの商用Free・HTTPSを本文で補完。

追加確認4：Workers Freeの日次枠・CPUとネットワーク待ち・超過挙動。RenderのDB追加費用・無料DB期限・永続ディスク。

追加確認5：VPSと購入ドメインの必要性をIP証明書とCaddyの公式資料で区別。Slack OIDCとチャンネル参加APIの権限を確認し、ホスティングによらない実装課題を整理。

検索スニペットだけで見つかったNetlifyの商用Free・既定HTTPSについては後続で本文を確認した。明確な資料がなかったVPCの将来価格、Funnelの数値帯域、06の性能は推測値で埋めていない。サイトごとの公開価格や条件は変更され得るため、契約時に対象プランの最新条件を再確認する。
