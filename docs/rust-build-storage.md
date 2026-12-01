# Rustビルド容量の再発防止

06PC の WSL で build するときの容量の規則。本番機の 07PC では build しない。WSL は Windows の C ドライブを消費し、同じドライブを 06PC の ICE マスタも使う。NixOS 機での日常の build は対象外だが、キャッシュを増やし続けない方針は同じ。

## 今後の方針

ソースの固定・隔離と、毎回新しい巨大なCargo targetを作ることを分離する。

1. **コンパイルキャッシュを再利用する。** 専用poolの`cache-a/target`、`cache-b/target`の最大2枠とし、snapshotごとのtarget複製を標準手順にしない。同時に同じtargetへbuild／testしない。
2. **互換性を識別する。** cache keyはtoolchain、host／target triple、Cargo.lock、feature設定、profileから作るSHA256。ソースsnapshot IDとは別に記録する。不一致なら使い回さず、空き枠への切替・整理の承認を確認する。
3. **実行用の成果物は別に保持する。** 最新成功版と直前成功版を基本とし、必要なbinary／library／harnessを確認してimmutableなbundleへ保存する。serviceは可変cache内のbinaryを直接参照しない。既存serviceの移行は別途承認・検証が必要。
4. **軽い開発profileを使う。** 通常の補助検証は`CARGO_INCREMENTAL=0`、`CARGO_PROFILE_DEV_DEBUG=0`、`CARGO_PROFILE_TEST_DEBUG=0`を候補とする。debug情報が必要な試験では例外を記録し、既存Cargo.tomlのprofileを無断で変更しない。
5. **容量を確認してから開始する。** 暫定pool上限8GiB、予定増加512MiB、host空き下限10GiB。稼働サービスの停止下限がこれより高ければ、その値と実行中の余裕を加えた下限を使う。上限へ近づいたら追加build／新target作成を停止し、対象を限定した整理を先に行う。設定値は見積りで、filesystem quotaではない。
6. **作業終了時にも確認する。** キャッシュ容量・成果物・保持理由を記録し、不要生成物の対象を確定する。source、DB、鍵、ログ、検証記録はcacheに同居させない。失敗stageの検証記録を、不要compiler生成物と混同しない。

稼働中、再開用、依存物としてpinされたもの、明示的な保留は世代数だけで削除しない。今回の残存約3.96GBも利用者の指示で保持する。既存targetはこのpoolへ自動登録・移動しない。

既存の再開用targetを同一固定版の明示された続きを実行するために使うことと、別sourceの可変cacheへ流用することは区別する。既存pinの再開は、その工程のsource照合・従来の容量予算を記録して個別に扱い、新poolへの登録を理由に既存保護を解除しない。

## ソースを切り替えて build するとき

cargo はファイルの更新時刻で変更を判定する。cache を共有したまま別のソースに切り替え、切り替え先のファイルの更新時刻が前の build より古いと、cargo は前のソースの生成物を使い、試験も成功と出る。`git archive` で展開したファイルの更新時刻はコミットの時刻になる。

1. build の直前に、そのソースの全ファイルの更新時刻を今にする。内容は変わらないので、ソースの識別は変わらない。target はソースの外に置く。

   ```sh
   find <ソースのディレクトリ> -type f -exec touch {} +
   ```

2. build の後、cargo の標準エラー出力の `Compiling <crate> v<版> (<パス>)` の行で、対象の workspace の crate がすべてそのソースのディレクトリから compile されたことを確かめる。出ていない crate があれば、試験の結果を成功にしない。

## 読み取り専用の開始前ガード

`scripts/check-rust-build-budget.sh`は、登録済みpool・2枠制限・cache key・容量を検査する。**作成、削除、Cargo実行、service操作を一切行わない。** 同期・poolの初回作成・運用への組込みは別の承認範囲である。

poolはcanonicalな絶対path、owner自身のdirectory0700。登録markerはpool直下の`.slacklogger-rust-cache-v1`（0600、single-link）に`slacklogger-rust-cache-v1`＋LFだけを保存する。各slotはdirectory0700、内部は`.cache-key`（0600、64桁lowercase SHA256＋LF）と`target`（0700）だけ。markerとkeyはtargetの**外側**に置き、整理途中でも識別情報を失わない。

```sh
bash scripts/check-rust-build-budget.sh \
  --pool /APPROVED/EXISTING/slacklogger-rust-cache \
  --slot cache-a \
  --cache-key ACTUAL_64_CHARACTER_LOWERCASE_SHA256
```

例はplaceholderで、そのまま実行できない。poolやtargetが未作成なら拒否し、勝手に作成しない。

- poolのallocated使用量＋予定増加が上限を超えるとexit78。
- host空きが10GiB＋予定増加を下回るとexit78。`/mnt/c`が存在する環境ではCを確認し、WSL ext4の仮想空きを代用しない。
- 追加slot、unknown entry、key不一致、symlink／special file、permission不備、計測失敗も拒否する。出力は固定codeと容量だけで、path／key／生エラーを出さない。
- `--max-cache-mib`、`--reserve-mib`、`--min-host-free-mib`で見積りを変更できる。host下限10GiB未満は拒否する。

このガードは**開始前の観測**であり、排他lock、実行中の自動停止、ハードquota、自動世代削除ではない。実際のbuild時は担当の排他と容量監視を継続し、予算超過なら自分のbuildだけを停止する。複数互換性classが必要なら、poolを無制限に増設せず全体予算と保持理由をレビューする。

削除が必要な場合も、明示登録された生成物だけを別手順で検証して整理する。parent runtime、共有`.cargo`／`.rustup`、稼働serviceのtarget、DB／Bao／鍵／ログ／source／evidenceへ範囲を広げない。登録markerだけを削除承認や全host未使用証明として信用しない。

## 実行中の空きの確認

06PC に SlackLogger の稼働サービスと容量監視は無い。build の実行中は、担当が host の空きと cache の容量を見て、下限を下回りそうなら自分の build を止める。

- `--min-host-free-mib` は、host の下限に、計測の間隔の中の増加と他のプロセスの分の余裕を加えた値にする。
- `--reserve-mib` には、コンパイルのほかに、同時に作る試験 DB・WAL・実行の bundle の予定の増加を含める。
- 実行中の停止の判定は、開始前と同じ下限にする。

## CドライブとWSLの空き

WSL内部でファイルを削除するとext4内で再利用できる領域が増えるが、C内のVHDXが自動で縮むとは限らない。10/3の整理ではWSL使用量が約78.47→28.27GBへ減り、C空きの増加は観測されなかった。実際のVHDX物理割当量は未確認。

TRIM／VHDX compactは別の操作で、停止・service・DBへ影響し得る。この予防策を根拠に実行せず、復旧条件・backup・対象WSLとVHDX・停止範囲を確認してから扱う。

## 初期ガードの検証範囲（2026-10-04）

Mac側の合成contractで登録・2枠・境界値・予算不足・key／permission不備・symlink・非変更・安全出力を確認した。この初期検証は実Cargo build、WSLへの導入、既存serviceの変更、自動cleanup成功を含まない。当時のWSL新files禁止とprototype作業停止を解除する操作も含まない。

2026-10-04のMac補助確認：shell／Node syntaxはexit0、合成contractは**36 checks PASS**。実Macの`stat`／`find`／`du`／`df`による読み取り確認も通り、host空き不足ではexit78で拒否し、fixture poolのmetadataが不変だった。実Cargoは起動していない。この段階ではLinux branch、WSL Cでの実測、buildへの組込み、実行中の監視・世代整理は未検証／未導入だった。10-10のWSLビルドと容量監視の不足は上記の導入記録を参照。

```sh
SLACKLOGGER_BUILD_BUDGET_TEST_TMPDIR=/APPROVED/MAC/TEMP \
  node tests/build-budget/contract.cjs
```

contractは指定したtemp内に新規合成fixtureだけを作る。登録済み既存targetを整理せず、WSL側でこのfixtureを作成しない。
