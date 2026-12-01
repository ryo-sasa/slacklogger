#!/usr/bin/env python3
"""SlackLogger の診断（slacklogger_health.py）と復旧（slacklogger_recover.py）で共有する部品。

標準ライブラリのみ。外部へ接続するのは run_ssh() だけで、テストでは runner を差し替える。
出力は件数・時刻・区分だけにする。接続文字列・トークン・パスワード・チャンネル名・ID・本文は
表示も記録もしない。念のため redact() を通す。
"""
from __future__ import annotations

import argparse
import base64
import datetime as _dt
import re
import subprocess
from dataclasses import dataclass, field
from typing import Any, Callable, Optional

OK = "OK"
WARN = "WARN"
FAIL = "FAIL"
UNKNOWN = "UNKNOWN"

HOST_WIN = "slacklogger-win"
HOST_WSL = "slacklogger-wsl"
WSL_DISTRO = "Ubuntu-24.04"
PUBLIC_URL = "https://slacklogger.team-logbook.workers.dev"

KEEPALIVE_TASK = "\\SlackLogger-WSL-Keepalive"
WATCHDOG_TASK = "\\SlackLogger-WSL-Watchdog"

# 起動の依存順（docs/ops/restart-after-wsl-or-capacity-stop.md §3.1 の確認済みの順序）
SYSTEM_UNITS = (
    "slacklogger-k22-bao",
    "slacklogger-k22-postgres",
    "slacklogger-k22-capacity",
    "slacklogger-k22-public-collector",
)
COLLECTOR_UNIT = "slacklogger-k22-public-collector"

# 起動順（docs/ops/persistent-services-and-keepalive.md §4）。web は tunnel より先。
USER_UNITS = (
    "slacklogger-team-directory",
    "slacklogger-team-membership",
    "slacklogger-trial-avatars",
    "slacklogger-trial-web-team",
    "slacklogger-trial-tunnel",
)

# capacity-monitor-v2.py の c_floor_reserve（11005853696 + 128 MiB）の複写。監視側を変えたら同期する。
C_FLOOR_BYTES = 11005853696 + 128 * 1048576
# 止まる前の通知。C: の空きがこれを下回ると WARN。
C_WARN_BYTES = 50 * (1 << 30)
# 本番の pgdata と合計が、効いている上限のこの割合を超えたら WARN。上限は 07PC の台本から読む。
CAPACITY_LIMIT_WARN_PERCENT = 80
# 台本が監視の起動より新しい間は、効いている値を台本から読めない。台本の値とこの値の小さいほうで判定する。
# 上限をこれより下げるときは、先にこの値を下げる。順は pgdata、合計。単位は MiB。
CAPACITY_FALLBACK_LIMITS_MIB = (8192, 10240)
# 添付の置き場は容量監視の合計の外。これを超えると WARN。何も止めない。
ATTACHMENT_STORE_DIR = "/srv/slacklogger/attachments"
ATTACHMENT_STORE_WARN_BYTES = 100 * (1 << 30)

COLLECTOR_ENV = "/home/slackdev/.config/slacklogger/public/public-collector.env"
MEMBERSHIP_SETTINGS = "/home/slackdev/.config/slacklogger/team-membership/settings-multi.v3.json"
OWNER_URL_FILE = "/home/slackdev/.config/slacklogger/trial-admin/owner.database-url"
CAPACITY_RECEIPT = "/srv/slacklogger/k22/evidence/capacity-monitor.safe.json"
RESOURCE_LOG_GLOB = "/home/slackdev/resource-log/logs/resource-*.log"

SSH_OPTS = [
    "-o", "BatchMode=yes",
    "-o", "ConnectTimeout=15",
    "-o", "ServerAliveInterval=10",
    "-o", "ServerAliveCountMax=2",
]


@dataclass
class Proc:
    """外部コマンドの結果。stdout/stderr は呼び出し側で解析するだけで、そのまま表示しない。"""

    rc: int
    stdout: bytes = b""
    stderr: bytes = b""
    timed_out: bool = False


def run_ssh(host: str, command: str, stdin: Optional[bytes] = None, timeout: int = 60) -> Proc:
    """ssh で host 上にコマンドを実行する。標準入力を渡さない場合は DEVNULL にする。"""
    kwargs: dict[str, Any] = {"input": stdin} if stdin is not None else {"stdin": subprocess.DEVNULL}
    try:
        cp = subprocess.run(
            ["ssh", *SSH_OPTS, host, command],
            capture_output=True,
            timeout=timeout,
            check=False,
            **kwargs,
        )
        return Proc(cp.returncode, cp.stdout, cp.stderr)
    except subprocess.TimeoutExpired:
        return Proc(124, b"", b"", timed_out=True)
    except OSError:
        return Proc(127, b"", b"")


Runner = Callable[..., Proc]

_HOST_RE = re.compile(r"[A-Za-z0-9][A-Za-z0-9._@-]{0,127}")


def host_arg(value: str) -> str:
    """--win-host / --wsl-host の値を検査する（argparse の type 用）。

    ssh の第1引数になるため、先頭が - のもの（ssh のオプションとして読まれる）や空白・記号を含むものは拒否する。
    """
    if not _HOST_RE.fullmatch(value):
        raise argparse.ArgumentTypeError("ssh の接続先名として使えない文字を含む（英数字と . _ @ - のみ、先頭は英数字）")
    return value


def bash_command(script: str) -> str:
    """複数行のbashスクリプトを、標準入力を使わずに1つのssh用コマンドにする。

    bash -s は標準入力からスクリプトを読むため、途中のコマンドに読まれる危険がある。
    base64 で包んで bash -c に渡す。
    """
    encoded = base64.b64encode(script.encode("utf-8")).decode("ascii")
    return 'bash -c "$(echo %s | base64 -d)"' % encoded


def ssh_category(p: Proc) -> str:
    """ssh の結果を区分だけにする（生のstderrは返さない）。"""
    if p.timed_out:
        return "timeout"
    if p.rc == 0:
        return "ok"
    if p.rc == 127:
        return "no_ssh"
    if p.rc == 255:
        err = p.stderr.decode("utf-8", "replace").lower()
        if "permission denied" in err:
            return "auth"
        return "unreachable"
    return "failed"


_SECRET_PATTERNS = [
    re.compile(r"postgres(?:ql)?://\S+", re.IGNORECASE),
    re.compile(r"xox[abprs]-\S+"),
    re.compile(r"(?i)(password|passwd|token|secret|cursor_signing_key|database_url)\s*[=:]\s*\S+"),
    re.compile(r"-----BEGIN [A-Z ]+-----.*?-----END [A-Z ]+-----", re.DOTALL),
]


def redact(text: str) -> str:
    """表示する文字列から、秘密らしい部分を取り除く（最後の防波堤）。"""
    out = str(text)
    for pattern in _SECRET_PATTERNS:
        out = pattern.sub("<redacted>", out)
    return out


def parse_kv_lines(text: str) -> dict[str, str]:
    """key=value 形式の行を読む。値に = が含まれても最初の = だけで分ける。"""
    kv: dict[str, str] = {}
    for line in text.splitlines():
        if "=" in line:
            key, value = line.split("=", 1)
            kv[key.strip()] = value.strip()
    return kv


def parse_db_rows(text: str) -> dict[str, list[list[str]]]:
    """'db.<tag>|a|b|c' 形式の行を、tag ごとの行（フィールドの配列）にする。"""
    rows: dict[str, list[list[str]]] = {}
    for line in text.splitlines():
        if not line.startswith("db.") or "|" not in line:
            continue
        tag, rest = line.split("|", 1)
        rows.setdefault(tag[len("db."):], []).append(rest.split("|"))
    return rows


def to_float(value: Optional[str]) -> Optional[float]:
    if value is None or value.strip() == "":
        return None
    try:
        return float(value)
    except ValueError:
        return None


def to_int(value: Optional[str]) -> Optional[int]:
    if value is None or value.strip() == "":
        return None
    try:
        return int(value)
    except ValueError:
        return None


def wsl_running_has(data: bytes, distro: str = WSL_DISTRO) -> bool:
    """wsl.exe --list --running の出力（Windows では UTF-16LE）に、ディストリビューションがあるか。"""
    if b"\x00" in data:
        text = data.decode("utf-16-le", "replace")
    else:
        text = data.decode("utf-8", "replace")
    return distro in text.replace("\x00", "")


_JST = _dt.timezone(_dt.timedelta(hours=9))
_WATCHDOG_RE = re.compile(r"^(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}) (\S+)")


def parse_watchdog_tail(line: str, now_epoch: float) -> Optional[tuple[float, str]]:
    """見張りのログの末尾行（'2026-10-21 22:32:30 Running' 形式）から、経過秒と状態を返す。"""
    match = _WATCHDOG_RE.match(line.strip())
    if not match:
        return None
    stamp = _dt.datetime.strptime(match.group(1), "%Y-%m-%d %H:%M:%S").replace(tzinfo=_JST)
    return now_epoch - stamp.timestamp(), match.group(2)


def parse_collector_summary(text: str) -> Optional[dict[str, Any]]:
    """'slack-collect-public: round=... key=value ...' の行から、数値と真偽だけを取り出す。"""
    marker = "slack-collect-public: round="
    if marker not in text:
        return None
    body = text.split("slack-collect-public: ", 1)[1]
    out: dict[str, Any] = {}
    for token in body.split():
        if "=" not in token:
            continue
        key, value = token.split("=", 1)
        if value in ("true", "false"):
            out[key] = value == "true"
        else:
            number = to_int(value)
            if number is not None:
                out[key] = number
    return out


def effective_exec_start(unit_text: str) -> Optional[str]:
    """systemctl cat の出力から、drop-in を含めた有効な ExecStart を返す（空の ExecStart= で打ち消す）。"""
    value: Optional[str] = None
    for line in unit_text.splitlines():
        stripped = line.strip()
        if stripped == "ExecStart=":
            value = None
        elif stripped.startswith("ExecStart="):
            value = stripped[len("ExecStart="):]
    return value


_PLACEHOLDER_APPROVALS = {
    "承認", "承認済み", "承認済", "承認します", "了解", "はい", "ok", "yes", "y", "approved", "お願いします",
}
MIN_APPROVAL_CHARS = 8


def validate_approval(quote: Optional[str]) -> tuple[bool, str]:
    """承認の引用の形式だけを確認する。本当に利用者本人の文言かは、このプログラムでは検証できない。"""
    text = (quote or "").strip()
    if not text:
        return False, "承認の引用が空のため拒否。利用者本人の回答の文言を --i-have-user-approval に渡してください。"
    if text in _PLACEHOLDER_APPROVALS or text.lower() in _PLACEHOLDER_APPROVALS:
        return False, "「承認済み」などの定型語は承認の引用として扱いません。利用者の回答の文言をそのまま渡してください。"
    if len(text) < MIN_APPROVAL_CHARS:
        return False, "承認の引用が短すぎるため拒否。利用者の回答の文言をそのまま渡してください。"
    return True, "承認の引用の形式を確認（真偽は本プログラムでは検証できない）"


@dataclass
class Check:
    key: str
    title: str
    level: str
    message: str
    facts: dict[str, Any] = field(default_factory=dict)
    next_cmd: list[str] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        return {
            "key": self.key,
            "title": self.title,
            "level": self.level,
            "message": redact(self.message),
            "facts": self.facts,
            "next": [redact(c) for c in self.next_cmd],
        }


def exit_code_for(levels: list[str]) -> int:
    """0=全OK、1=WARN（UNKNOWN を含む）、2=FAIL。"""
    if FAIL in levels:
        return 2
    if WARN in levels or UNKNOWN in levels:
        return 1
    return 0


def jst_now_iso(epoch: Optional[float] = None) -> str:
    import time

    ts = time.time() if epoch is None else epoch
    return _dt.datetime.fromtimestamp(ts, _JST).isoformat(timespec="seconds")
