# WSL ext4.vhdx 圧縮（compact）手順書

共有 Windows PC 上の WSL2 の仮想ディスク（ext4.vhdx）を圧縮して、C: の空きを戻す手順です。**実行は利用者本人が行います。** AI は `wsl --shutdown`・diskpart・サービスの停止と起動を実行しません。個別の実績値は `.local-notes/handoff.md`（Git 管理外） を参照してください。

WSL を止めるため、SlackLogger 全体と、同じ VM の別の人の `Ubuntu`・Docker Desktop が止まります。共有 PC 全体の停止にあたるため、利用者の明示の判断で、別の人の合意を取って行います。仮想ディスクが小さい間は要りません。

## 0. 結論と前提

- 流れ: 事前確認 → サービスの計画停止 → Keepalive を止める → `wsl --shutdown` → diskpart で圧縮 → Keepalive を戻す → 自動起動の確認。
- 対象: `C:\Users\<Windows 利用者>\AppData\Local\wsl\<配布の GUID>\ext4.vhdx` の形式のファイル。GUID は `wsl -l -v` や `reg query` で確かめ、文書には書かない。
- `Optimize-VHD` は Hyper-V モジュールが無いので使えない。diskpart を使う。
- 圧縮の前に記録する値: vhdx のサイズ、WSL 内 `/` の使用量、C: の空き。回収の上限の目安は「vhdx のサイズ − WSL 内の使用量」。
- 所要時間は未計測（見積りは作業全体で 30〜60 分）。始める前に目安を利用者に伝える。
- vhdx の控えは取れていない（C: の空きの制約）。圧縮の失敗によるデータ損失のリスクは未評価。

06PC での実績:

- きれいな `wsl --shutdown` のたびに vhdx が縮み、C: に約 2 GB 戻った。
- diskpart の compact が途中でプロセス終了したため、detach して状態を戻した（C: は約 15 GiB から約 35 GiB）。

## 1. 止まるもの

- system unit 4 本（capacity、bao、postgres、public-collector）と user unit 5 本（directory、membership、avatars、web、tunnel）。一覧は `docs/ops/persistent-services-and-keepalive.md`。
- 公開 URL（停止中は応答しない）。
- 別の人の `Ubuntu` と、Docker Desktop の配布（docker-desktop、docker-desktop-data）。事前に知らせて合意を取る。
- Keepalive の `wsl.exe ... sleep infinity`。

## 2. 手順

### (i) 事前確認（NixOS）

1. 診断を実行し、異常が無いことを確かめる: `cd ~/src/slacklogger && python3 -B scripts/ops/slacklogger_health.py`
2. 収集許可と参加情報の期限が、停止中に切れないことを確かめる（診断の db.admission と db.membership の残り時間）。
3. 07PC の別の利用者（別の人）へ停止を知らせ、合意を取る。

### (ii) 共有 PC の利用者の確認（Windows・cmd）

```
query user
```

他の利用者のセッションがあれば、停止の前に連絡する。

### (iii) サービスの計画停止

`docs/ops/restart-after-wsl-or-capacity-stop.md` §6 の段階 1・段階 2 で、収集を区切りで止め、DB を止める。DB のバックアップを取るかは利用者が決める。

### (iv) Keepalive を止める（Windows・cmd）

Keepalive のラッパーは、wsl.exe が終わると 3 秒後に WSL を起動し直します。タスクの 5 分ごとのトリガーも、ループが無ければ起動し直します。圧縮の間に WSL が起動しないよう、先にタスクを無効にして終了します。

```
schtasks /change /tn "\SlackLogger-WSL-Keepalive" /disable
schtasks /end /tn "\SlackLogger-WSL-Keepalive"
```

Watchdog のタスクがある機械（06PC）では、`schtasks /change /tn "\SlackLogger-WSL-Watchdog" /disable` も行う。

要確認: `schtasks /end` でラッパー（PowerShell）と、その子の wsl.exe の両方が終わるか。残る場合は (v) の確認で見つけ、`sleep infinity` の wsl.exe の PID だけを終了する。Docker Desktop が起動している場合は、終了しておく（Docker Desktop が VM を起動し直さないか要確認）。

### (v) WSL を停止（Windows・cmd。管理者でなくてよい）

```
wsl --shutdown
wsl -l -v
```

すべての配布が `Stopped` であることを確かめる。

```
powershell -NoProfile -Command "Get-CimInstance Win32_Process -Filter \"Name='wsl.exe'\" | Select-Object ProcessId,CommandLine | Format-List"
```

wsl.exe が残っていれば、次へ進む前に終了する（終了は残っている `sleep infinity` の PID に限る）。

### (vi) 圧縮（Windows・管理者として開いた cmd）

台本を `%TEMP%` に作り、終わったら消す。

```
(
echo select vdisk file="<ext4.vhdx の絶対パス>"
echo attach vdisk readonly
echo compact vdisk
echo detach vdisk
echo exit
) > "%TEMP%\compact-wsl.txt"
diskpart /s "%TEMP%\compact-wsl.txt"
```

完了の表示（「正常に圧縮しました」など）が出るまで待つ。途中で止まって見えても、すぐに終了しない。圧縮中は wsl コマンドを実行しない。完了の後に台本を消す。

```
del "%TEMP%\compact-wsl.txt"
```

### (vii) Keepalive を戻す（Windows・cmd）

```
schtasks /change /tn "\SlackLogger-WSL-Keepalive" /enable
schtasks /run /tn "\SlackLogger-WSL-Keepalive"
wsl -l -v
```

Watchdog のタスクがある機械（06PC）では、`schtasks /change /tn "\SlackLogger-WSL-Watchdog" /enable` も行う。

Ubuntu-24.04 が Running になることを確かめる。Keepalive のタスクで起動する（手で `wsl.exe ... sleep infinity` を別に起動しない。二重になる）。

### (viii) 自動起動の確認（NixOS）

- 数分待つ。system unit と user unit は自動で起動する。
- 診断を実行する。止まっている unit があれば `docs/ops/restart-after-wsl-or-capacity-stop.md` §3 の順で起動する（system unit は承認が要る）。
- 公開 URL の `/` が 200、`/api/v1/me` が 401。容量監視の `stop_reason` が `null`。収集の要約行が出ている。
- 圧縮の前後の C: の空きと vhdx のサイズを記録し、回収量が見込みどおりかを確かめる。
- 本人のログインは利用者が行う。

## 3. 失敗したとき

- diskpart が途中で止まった、または失敗した: 別の diskpart を開き、仮想ディスクを切り離す。

  ```
  select vdisk file="<ext4.vhdx の絶対パス>"
  detach vdisk
  exit
  ```

  vhdx は消さない。(vii) へ進むかは利用者が判断する。
- WSL が起動しない: `wsl -l -v` の状態と、`wsl -d Ubuntu-24.04 -u root -- true` の結果を確かめる。vhdx の削除・再作成はしない。
- system unit が起動しない: `wsl -d Ubuntu-24.04 -u root -- journalctl -u <unit> -n 50 --no-pager` で確かめる（出力は貼り付けない）。容量監視の `stop_reason` も見る。
- user unit が起動しない: `ssh slacklogger-wsl 'systemctl --user status <unit> --no-pager | head -20'`。linger が yes か（`loginctl show-user slackdev -p Linger`）。
- Running なのに ssh できない: cgroup の凍結を疑う（`docs/ops/restart-after-wsl-or-capacity-stop.md` §5）。

## 4. 注意

- 圧縮中は WSL を起動しない。Keepalive を無効にしたまま放置しない（(vii) を必ず行う）。
- 別の人に、停止と再開の両方を知らせる。
