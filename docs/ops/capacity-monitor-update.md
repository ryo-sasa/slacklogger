# 容量監視（slacklogger-k22-capacity）の上限変更手順

本番 WSL（Ubuntu-24.04）の容量監視の unit は、root 権限で動く複製スクリプトを実行します。監視対象の上限や閾値を変えるときは、**root 権限で複製を更新します**。slackdev が書けるファイルを変えても、本番の unit には反映されません。

本番操作は 1 つの担当だけが行い、利用者の明示の承認を得てから行います。秘密値（トークン、鍵、パスワード）を、この手順の記録や出力へ含めません。

## 前提

- 実行するスクリプト: `/usr/local/libexec/slacklogger/capacity-monitor-v2.py`（root:root 755）。unit の drop-in `/etc/systemd/system/slacklogger-k22-capacity.service.d/20-root-owned-script.conf` がこれを指す。
- `/srv/slacklogger/k22/config/capacity-monitor-v2.py`（slackdev 所有）は**参照用で、使われない**。
- 停止の下限: `c_floor_reserve`（11005853696 B + 128 MiB、約 10.4 GiB）。C: の空きがこれを下回ると、`stop_reason` を書いて終了する。
- 診断（`scripts/ops/slacklogger_health.py`）は、下限の値を `scripts/ops/slacklogger_ops_common.py` の `C_FLOOR_BYTES` に複写して持つ。下限未満で FAIL。下限を変えたら、こちらも合わせる。
- pgdata と合計の上限は台本の中の数字で、監視は**起動した時の値**を使う。台本を置き換えても、次に起動するまで効かない。
- bao・postgres・public-collector は `BindsTo=slacklogger-k22-capacity.service`。capacity が止まると三つも止まる。
- root の操作は `ssh slacklogger-win` 経由で `wsl -d Ubuntu-24.04 -u root -- ...` を使う。

## 止まる前の通知

診断が次の場合に WARN にする。15 分ごとの通知は、WARN が新しく出たときに知らせる。何も止めない。

| 項目 | 条件 |
|---|---|
| wsl.capacity | C: の空きが 50 GiB 未満 |
| wsl.capacity | pgdata か合計が、判定に使う上限の 80% を超えた |
| wsl.capacity | pgdata・合計の大きさか上限を読めない |
| wsl.attachment_store | 添付の置き場 `/srv/slacklogger/attachments` が 100 GiB を超えた |

- 上限は root 側の台本から読む。台本の更新時刻が監視の起動より新しい間は、効いている値を読めないので、台本の値と `CAPACITY_FALLBACK_LIMITS_MIB` の小さいほうで判定し、次の起動から効く値を分けて表示する。
- 上限を `CAPACITY_FALLBACK_LIMITS_MIB` より下げる場合は、先にこの値を下げる。
- 台本の上限の行の書き方を変えると、診断は上限を読めず WARN になる。診断の読み取りも合わせる。
- 報告と引き継ぎでは、上限を「効いている値」と「次の起動から効く値」に分けて書く。

## 大きく書く作業の前の確認

07PC に GiB 単位で書く作業は、始める前に書く量を見積もり、次を確かめる。満たさなければ始めない。監視は 2 秒ごとに測るので、15 分ごとの診断の通知は書いている途中の超過に間に合わない。

- 書き先が `/srv/slacklogger/k22` か `/srv/slacklogger/ledger-test` の中：今の合計＋書く量＋2 GiB が、効いている合計の上限以下。pgdata に書く場合は、pgdata でも同じ式を満たす。
- 書き先がどこでも：今の C: の空き−書く量が 50 GiB 以上。WSL の仮想ディスクは、中で消しても C: の空きに戻らない。
- 一時の置き場と本番の置き場の両方に書く場合は、両方の量を足す。
- 効いている上限：監視の起動が台本の更新より後なら台本の値。前なら、台本の値ではなく、起動した時の値を記録で確かめる。

今の値は、読み取りだけの次のコマンドで分かる。

```sh
python3 -B scripts/ops/slacklogger_health.py --only wsl.capacity
```

## 手順

1. 変更後のスクリプトを用意し、sha256 を記録する。上限の変更は、利用者の承認と、監査済みの runtime policy の SHA の更新（レビュー）を先に済ませる。
2. root 経由で複製を置き換える（stdin でスクリプトを渡す。所有者と権限を明示する）。

   ```sh
   ssh slacklogger-win 'wsl -d Ubuntu-24.04 -u root -- install -o root -g root -m 755 /dev/stdin /usr/local/libexec/slacklogger/capacity-monitor-v2.py' < 新しいスクリプト
   ```

3. 配置後の確認: sha256 が記録値と一致すること、`python3 -c "import ast,sys;ast.parse(open(sys.argv[1]).read())" <複製>` で構文が通ること、`stat` で `root:root 755` であること。
4. 反映には `systemctl restart slacklogger-k22-capacity` が要る。ただし BindsTo により、**capacity を再起動すると bao・postgres・public-collector も止まる**（自動で起動し直されるかは要確認）。DB を使う user unit（directory・membership・avatars）も失敗し、Restart で再試行する。再起動は、DB・収集・OpenBao を止める計画として別に承認を受けてから行う。
5. 再起動の後: `docs/ops/restart-after-wsl-or-capacity-stop.md` §3.1 の順で 4 本の active を確かめる。`/proc/<pid>/cmdline` で複製のパスを確かめる。
6. 監視の結果は `/srv/slacklogger/k22/evidence/capacity-monitor.safe.json` に出る。`stop_reason` が空であることを確かめる。

## 注意

- 複製を更新しても、動いているプロセスは旧版のまま。反映は次の再起動のとき。
- `/srv/slacklogger/k22/evidence` は slackdev 所有のため、スクリプトの一時ファイル（`capacity-monitor.safe.tmp`）を slackdev がシンボリックリンクにできる。**残るリスク**: `evidence` 内の別ファイル（例: `bao.private.txt`）へのリンクは、root の書き込みで上書きされ、所有者も変わる（2026-10-15、一時 unit で確認）。`evidence` の外への書き込みは、下の書き込み制限で拒否される。根本対策はスクリプト側（`O_NOFOLLOW` での書き込み、または root 所有のディレクトリへの一時ファイルの移動）で、スクリプトの変更が承認されるまで未対応。

## 書き込み制限（drop-in `30-write-restrictions.conf`）

2026-10-15 作成（root:root 644）。2026-10-20 の確認で反映済み。`ProtectSystem=strict`、`ReadWritePaths=/srv/slacklogger/k22/evidence`、`PrivateTmp`、`NoNewPrivileges`、`ProtectHome`、`CapabilityBoundingSet=CAP_CHOWN CAP_DAC_OVERRIDE CAP_DAC_READ_SEARCH CAP_FOWNER` など。スクリプトの内容は変えていない（sha256 `b9678cccaae31ea9578438d242f11318100928c29c77f8d6eceb296fdc793d11`）。

- 効果: `systemd-analyze security` のスコアは 8.9（EXPOSED）から 3.6（OK）。
- 上限を変えるときの注意:
  - `ReadWritePaths` は `evidence` だけに保つ。監視対象（`/srv/slacklogger/k22`、`ledger-test`、`/mnt/c`）を書き込み可能に広げない。
  - 監視対象を `InaccessiblePaths` で隠さない。スクリプトは `k22` の配下を丸ごと `rglob` で数えるため、隠すと計測値が静かに減る。
  - `CapabilityBoundingSet` を削らない。出力の `chown` と、`evidence`（slackdev 所有 700）への書き込みに、`CAP_CHOWN` と `CAP_DAC_OVERRIDE` が要る。
  - 変更の後は一時 unit（`systemd-run -p ...`）で、正常動作と書き込みの拒否を確かめてから置く。
