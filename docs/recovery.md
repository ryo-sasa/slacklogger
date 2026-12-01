# バックアップと復元

本番 DB のバックアップと復元の照合の正本。サービスが止まったときの診断と復旧（WSL・unit・容量・admission など）は [停止時の診断と復旧](ops/recovery-playbook.md) と [docs/ops/README.md](ops/README.md) を参照する。

## 要点

- 本番 DB（07PC）のバックアップは `scripts/ops/k22_encrypted_dump.py`（NixOS で実行）。1 つのスナップショットで全表の行数を取り、同じスナップショットの `pg_dump` を ssh で NixOS へ流して `age` で暗号化する。平文のダンプはどこにも書かない。
- 保持は日次 7 本と週次 4 本。NixOS の user timer が、dump を毎日 02:00、verify を毎週日曜 02:30（JST）に実行する（unit は `deploy/nixos/`）。
- 復元の照合は、使い捨ての PostgreSQL 17（`/dev/shm`）へ復元して全表の行数をダンプ時の件数と比べる。
- `scripts/recovery/recovery.py` の `k22` profile は本番では使えない（§6）。
- 添付本体は、07PC の暗号化した保存先と暫定の写しにある（[添付ファイル](attachments.md) §5・§4）。ダンプと復号の鍵は同じ NixOS のディスクにある。暫定の写し（新しい添付は足さない）の復号にも同じ鍵が要る。保存先の本体は、07PC のサービス用の鍵でも復号できる。

## 1. 暗号化ダンプ（dump）

```sh
cd ~/src/slacklogger
python3 -B scripts/ops/k22_encrypted_dump.py dump
```

- 07PC へ `ssh slacklogger-wsl` で `scripts/ops/k22_encrypted_dump_remote.py` を渡して実行する。07PC では、所有者のソケット接続（パスワードなし）の 1 セッションが `BEGIN ISOLATION LEVEL REPEATABLE READ READ ONLY` でスナップショットを書き出し、同じセッションで app スキーマの全表（通常表とパーティション）の `count(*)` を取る。このセッションを開いたまま `pg_dump --format=custom --snapshot=<id>` を走らせ、終わってから `ROLLBACK` する。07PC にファイルは作らず、DB は読み取りだけ。
- `slacklogger_backup_ro` は本番の DB に無いので使わない。Percona のビルドに libxml が無いため、`query_to_xml` による件数の取得はできない。
- NixOS 側は、ssh の標準出力を `age -R ~/.local/share/slacklogger-backup-key/recipient.pub` へ渡す。`age` が PATH に要る（例：`nix profile install nixpkgs#age`）。宛先ファイルは `age1…` の行が 1 つ以上あること。
- 出力は `~/slacklogger-backup-<日付>/`（0700）の下に、次の 3 つ（0600）。`.partial` で書いてから名前を確定し、`.pgdump.age` を最後に確定する。

  | ファイル | 内容 |
  |---|---|
  | `k22-<UTC>.pgdump.age` | 暗号化したダンプ（custom 形式） |
  | `k22-<UTC>.pgdump.age.sha256` | 暗号化したファイルの SHA-256（`sha256sum` の形式） |
  | `k22-<UTC>.counts.txt` | 表名と件数（タブ区切り）。先頭の `#` 行に、スナップショットの時刻、サーバーの版、ダンプの SHA-256 |

- 目安：暗号化後 約 180 MB、全体で約 22 秒（`pg_dump` が約 19 秒）、56 表・約 141 万行。07PC には読み取りの 1 セッションと `pg_dump` が約 20 秒かかる。
- 成功したら保持を整理する（§2）。失敗したら、そのダンプの `.partial` を消し、整理はしない。
- 状態は `~/.local/state/slacklogger-ops/k22-backup-status.json`（0600）。`dump` の欄に、最後の試行と結果、最後の成功の時刻、ファイル名、大きさ、表数、行数、失敗した段階（`failure.phase`）が入る。標準出力と状態には、件数・区分・時刻・ファイル名だけを書く。外部コマンドの出力は、識別子と数字を伏せた要約だけを残す。
- 終了コード：0 成功、1 失敗（ssh・07PC・age の失敗、スナップショットが読み取りでない、件数が揃わない、時間切れ 30 分）、2 前提が足りず何も始めていない（age が無い、宛先が不正、空きが 2 GiB 未満）、3 復元の照合で件数が合わない、4 別の dump・verify・prune が動いている。

## 2. 保持（prune）

```sh
python3 -B scripts/ops/k22_encrypted_dump.py prune --dry-run   # 消す対象のファイル名を見る
```

- 日次：直近 7 日それぞれの最新 1 本。週次：日次より古いもののうち、直近 4 つの ISO 週それぞれの最新 1 本。同じ日の 2 本目以降は消す。
- 消すのは、名前が `slacklogger-backup-<日付>` で、中身がすべて `k22-<UTC>.(pgdump.age|pgdump.age.sha256|counts.txt)`（`.partial` 可）のディレクトリの組だけ。鍵（`identity.txt` など）や別の形のダンプが 1 つでもあるディレクトリには触れない。シンボリックリンクはたどらない。
- ダンプ本体が無い部品（失敗の残り）は、1 日置いてから消す。空になったディレクトリも消す。

## 3. 復元の照合（verify）

```sh
python3 -B scripts/ops/k22_encrypted_dump.py verify            # 最新のダンプ
python3 -B scripts/ops/k22_encrypted_dump.py verify --file <ダンプ>
```

1. `.sha256` と暗号化したファイルを突き合わせる（合わなければ復元しない）。
2. `/dev/shm` に `k22-verify-*`（0700）を作り、TCP を開かない PostgreSQL 17 を `initdb` と `pg_ctl` で起動する。前の実行が残した `k22-verify-*` があれば、先に止めて消す。
3. `age -d | pg_restore -l` で目次を取り、`pg_tde` の 3 エントリ（拡張、そのコメント、関数の権限）をコメントアウトする。
4. `age -d | pg_restore --no-owner --no-privileges --no-table-access-method -L <編集した目次>` で復元する。平文は pipe だけを通る。
5. 復元先の全表の件数を `.counts.txt` と比べる。表の過不足、件数の違い、`pg_restore` のエラー、`age` や `pg_restore` の終了コードが 0 でないことのどれかがあれば不一致（終了コード 3）。
6. クラスターを止めて `/dev/shm` の下を消す。

- 結果は状態ファイルの `verify` の欄（`result` は `match` / `mismatch` / `failed`、表数、行数、不一致の表名、`pg_restore` のエラーの要約、`last_match_utc`）。
- 目安：約 21 秒、`/dev/shm` を約 1.6 GB 使う（空きが 4 GiB 未満なら始めない）。復号に `~/.local/share/slacklogger-backup-key/slacklogger-backup.agekey` を使う。
- これで確かめるのは、素の PostgreSQL 17 へ全表が行数どおりに入ること。`pg_tde` を有効にした DB、OpenBao、設定、unit、バンドルを含む復元は確かめていない（§5）。

## 4. 定期実行

NixOS の user timer（`~/.config/systemd/user/`、`slacklogger-notify.timer` と同じ置き方）が、dump を毎日 02:00、verify を毎週日曜 02:30（JST）に実行する。unit の原本は `deploy/nixos/`。

- 02:00 にしているのは、07PC の毎日 03:30 からの admission の延長（長いと 70 分）と、隔週月曜 03:00 の 07PC の再起動を避けるため。dump は約 25 秒で終わる。
- `Persistent=true`。NixOS が止まっていて逃した分は、起動後に 1 回だけ取る。
- 07PC が止まっていて取れなかった日は、dump が失敗（終了コード 1、unit は failed）になり、状態ファイルの `dump.result` が `failed` になる。診断が WARN にし、次の dump が成功すると戻る。
- `age` は利用者のプロファイルに入れず、nix の gc root に置く。unit の PATH の先頭が `~/.local/share/slacklogger-ops/age/bin`。

```sh
nix build nixpkgs#age --out-link ~/.local/share/slacklogger-ops/age
cp deploy/nixos/slacklogger-k22-backup*.service deploy/nixos/slacklogger-k22-backup*.timer ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now slacklogger-k22-backup.timer slacklogger-k22-backup-verify.timer
systemctl --user list-timers 'slacklogger-k22-*'          # 次回の時刻
systemctl --user start slacklogger-k22-backup.service     # 手で 1 回（journalctl --user -u slacklogger-k22-backup で結果）
```

- unit は `~/src/slacklogger` の main を実行する。
- 診断（`scripts/ops/slacklogger_health.py` の `backup.age`）は、`~/slacklogger-backup-*/*.pgdump.age` の最新の更新時刻（7 日超で WARN、30 日超または無しで FAIL）に加えて、状態ファイルを読む。直近のダンプの失敗、最後の復元の照合の不一致・失敗、照合の成功から 8 日超、のどれかで WARN。

## 5. 未実証・未決

- 07PC が壊れた場合に切り替える先は無い。新しい環境を作る。材料は、NixOS の暗号化ダンプと添付、リポジトリ、07PC の設定の書庫。pg_tde・OpenBao・token の作成と unit の導入は作り直しになる。ダンプから動くサービスまでの復元は試していない。
- `pg_tde` を有効にした DB への復元、OpenBao・WAL・鍵の版を揃えた復元、PITR。収集の計画・窓・自動登録の世代、system の drop-in、unit、Bao の初期化ファイル、token 類、バンドルは、DB のダンプに入らない。このうち設定と unit は、[書庫の道具](ops/file-archive.md)の `pc07-config` で NixOS に写してある（写した時点の内容）。Windows 側の台本は、この書庫に入らない。秘密のファイルは入らない。秘密の判定は形だけを見るので、判定を通った秘密が書庫に残ることがある。
- ダンプと復号の鍵は、同じ NixOS のディスク（暗号化なし）にある。鍵の写しを NixOS の外に置くこと、ダンプの別の場所への保管は未実施。このため、NixOS のディスクを失うと、07PC の添付の写しも復号できない。
- 添付本体の、NixOS と 07PC の外への写し。今あるのは NixOS の平文と暗号文の写し、07PC の暗号化した保存先と暫定の写し（[添付ファイル](attachments.md) §4・§5）。

## 6. recovery.py と k22_plain_backup.py

- `scripts/recovery/recovery.py` は、合成データの開発 DB（`d0`）と隔離した復元の検証（`pg17-scratch`）に使う。`k22` profile は、使えるロールが `slacklogger_backup_ro` だけで、本番の DB にそのロールが無いため、本番では接続できない。書き込み元を止める宣言（`--writers-quiesced`）も必須で、収集を動かしたままでは取れない。
- `scripts/recovery/k22_plain_backup.py` は、暗号化しない写しを Mac の外付け SSD へ置く。Mac を使わなくなったので、現在の本番のバックアップには使わない。

`recovery.py` の主な内容：`pg_dump --format=custom` の出力を、ディスクへ平文を書かずに `age` へ流す。`backup`、`manifestverify`、`restore`（`d0` と `pg17-scratch` だけ）、`review-synthetic`、`testkeygen --synthetic-only`。接続は `PGHOST` などの分解した環境変数で渡し、`k22`・`pg17-scratch` では `PGPASSWORD` を受け付けない。復元後は全セッションの失効、利用者の無効化、参加情報を `unknown`、収集対象の無効化、削除台帳の再適用を行う。

## 7. 試験

```sh
python3 -B -m unittest discover -s tests/ops               # k22_encrypted_dump.py を含む
python3 -m unittest tests/recovery/test_recovery.py tests/recovery/test_k22_plain_backup.py
```

`tests/ops/test_k22_encrypted_dump.py` は、ssh・age・pg_restore・psql などを偽物に差し替えて、呼び出しの引数、パイプ、ファイルの名前と権限、状態ファイル、保持、終了コードを確かめる。実際の ssh・age・PostgreSQL での動作は、実機で `dump` と `verify` を実行して確かめる。`recovery.py` の隔離した PostgreSQL での結合試験は `tests/recovery/integration_runner.py`。
