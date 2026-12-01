#!/usr/bin/env python3
"""06PC に残すディレクトリが、基準を取ったときと同じかを確かめる。NixOS で実行する。06PC は読み取りだけ。

  （指定なし）          基準と比べる。終了コード 0 は同じ、4 は増えただけ、3 は変化か消失がある。
  --accept-added <指紋>  増えただけで、増えた一覧の指紋が前の確認と同じときに、基準を取り直す。
  --record              最初の基準を作る。すでにあれば何もせず失敗する。

比べるのは、種類・権限・内容の SHA-256・symlink の参照先。基準の横の `<基準>.id` に件数と SHA-256 を残し、
合わない基準は使わない。表示するパスは UUID と Slack の ID を伏せる。区別はパス全体の指紋でする。
終了コード: 1 は 06PC を読めなかった、2 は基準か引数の問題。どちらも「確かめられていない」。
手順は docs/ops/pc06-cleanup.md。
"""
from __future__ import annotations

import argparse
import datetime as dt
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

EXIT_SAME, EXIT_REMOTE, EXIT_BASELINE, EXIT_DIFFERENT, EXIT_ADDED = 0, 1, 2, 3, 4
HOST = "slacklogger06-wsl"
REMOTE_PROGRAM = "pc06_keep_check_remote.py"
# /home/slackdev からの相対パス。
ROOTS = [
    "ab-revisit-evidence", "tls-hotfix-2026-11-27-evidence",
    "rust-cache-pins-20261127", "rust-cache-pins-cache-b-20261127", "rust-cache-pins-cache-b-20261127-integ",
    # 4 時間の版。配置が終わるまで。
    "period4h-101364b6b6a8-evidence", "rust-cache-pins-cache-b-20261127-p4h1013",
    "slacklogger-auth-verification-p4h-1013", "projects/slacklogger/verification-period4h-101364b6b6a8",
    "period4h-ca0932e35ce1-evidence", "rust-cache-pins-cache-b-20261127-p4hca09",
    "slacklogger-auth-verification-p4h-ca09", "projects/slacklogger/verification-period4h-ca0932e35ce1",
    "period4h-4b759bd7fbe0-evidence", "rust-cache-pins-cache-b-20261128-p4h4b75",
    "slacklogger-auth-verification-p4h-4b75", "projects/slacklogger/verification-period4h-4b759bd7fbe0",
    # A・B の版。配置が終わり、戻しの見込みが無くなるまで。
    "ab-revisit-2274e6894b98-evidence", "rust-cache-pins-cache-b-20261127-ab2274",
    "slacklogger-auth-verification-ab2274-1127", "projects/slacklogger/verification-revisit-2274e6894b98",
] + ["projects/slacklogger/" + name for name in (
    "verification-tls-collector-26aa0f53ae17", "verification-tls-directory-c3fa4c7e5c4f",
    "verification-tls-membership-971e40a8a9a8", "verification-tls-web-94642c74e04b",
    "verification-attach-baa9d5f")]
UUID_RE = re.compile(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}")
# `_` が隣にあっても伏せる。
SLACK_ID_RE = re.compile(r"(?<![A-Z0-9])[CUTWGD](?=[A-Z0-9]*[0-9])[A-Z0-9]{8,}(?![A-Z0-9])")
LINE_RE = re.compile(r"^[0-9a-f]{32}\t[dflo]:[0-7-]+:(?:[0-9a-f]{64}|-)\t[^\t]+$")


class Failure(Exception):
    def __init__(self, reason: str, code: int):
        super().__init__(reason)
        self.reason, self.code = reason, code


def say(message: str) -> None:
    print(message, flush=True)


def mask(text: str) -> str:
    text = SLACK_ID_RE.sub("<id>", UUID_RE.sub("<uuid>", text))
    return "".join(c if c.isprintable() else "?" for c in text)


def read_remote(args) -> dict:
    """{パスの指紋: (値, 表示するパス)}。"""
    program = Path(__file__).with_name(REMOTE_PROGRAM).read_text(encoding="utf-8")
    source = ("CONFIG = %s\n" % ascii({"roots": ROOTS}) + program).encode()
    ssh = shutil.which("ssh")
    if not ssh:
        raise Failure("ssh_missing", EXIT_REMOTE)
    command = [ssh, "-o", "BatchMode=yes", "-o", "ConnectTimeout=20", "-o", "ServerAliveInterval=15",
               "-o", "ServerAliveCountMax=8", args.ssh_host or HOST, "ionice -c3 nice -n 19 python3 -I -"]
    try:
        done = subprocess.run(command, input=source, capture_output=True, timeout=args.timeout_s)
    except subprocess.TimeoutExpired:
        raise Failure("remote_timeout", EXIT_REMOTE)
    if done.returncode != 0:
        raise Failure("remote_failed_rc_%d" % done.returncode, EXIT_REMOTE)
    entries: dict = {}
    count = None
    try:
        for line in done.stdout.decode("ascii").splitlines():
            row = json.loads(line)
            if row[0] == "DONE":
                count = row[1]
                continue
            kind, mode, value, path = row
            key = hashlib.sha256(path.encode("utf-8", "surrogateescape")).hexdigest()[:32]
            entries[key] = ("%s:%s:%s" % (kind, mode, value), mask(path))
    except (ValueError, IndexError, TypeError, KeyError):
        raise Failure("remote_bad_output", EXIT_REMOTE)
    # 途中で切れた出力は使わない。
    if count is None or count != len(entries) or not entries:
        raise Failure("remote_incomplete", EXIT_REMOTE)
    return entries


def serialize(entries: dict) -> str:
    rows = sorted(entries.items(), key=lambda kv: (kv[1][1], kv[0]))
    return "".join("%s\t%s\t%s\n" % (key, value, shown) for key, (value, shown) in rows)


def identity(text: str) -> str:
    return "entries=%d sha256=%s" % (text.count("\n"), hashlib.sha256(text.encode()).hexdigest())


def id_path(baseline: Path) -> Path:
    return baseline.with_name(baseline.name + ".id")


def load_baseline(baseline: Path) -> tuple:
    """(項目, 件数と SHA-256 の行)。件数・SHA-256・行の形が合わなければ使わない。"""
    try:
        text = baseline.read_bytes().decode("utf-8")
        recorded = id_path(baseline).read_text(encoding="utf-8").strip()
    except (OSError, UnicodeDecodeError):
        raise Failure("baseline_missing", EXIT_BASELINE)
    if not text or identity(text) != recorded:
        raise Failure("baseline_broken", EXIT_BASELINE)
    entries: dict = {}
    for line in text.split("\n")[:-1]:
        if not LINE_RE.match(line):
            raise Failure("baseline_broken", EXIT_BASELINE)
        key, value, shown = line.split("\t")
        if key in entries:
            raise Failure("baseline_broken", EXIT_BASELINE)
        entries[key] = (value, shown)
    return entries, recorded


def write_new(path: Path, text: str) -> None:
    temporary = path.with_name(path.name + ".new")
    fd = os.open(str(temporary), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(text)
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(str(temporary), str(path))


def added_fingerprint(now: dict, added: list) -> str:
    rows = sorted("%s %s" % (key, now[key][0]) for key in added)
    return hashlib.sha256("\n".join(rows).encode()).hexdigest()[:16]


def run(args) -> int:
    baseline = Path(args.baseline)
    if args.record:
        if baseline.exists() or id_path(baseline).exists():
            raise Failure("baseline_exists", EXIT_BASELINE)
        now = read_remote(args)
        missing = [r for r in ROOTS if not any(shown == mask(r) for _, shown in now.values())]
        if missing:
            raise Failure("root_missing_%d" % len(missing), EXIT_BASELINE)
        text = serialize(now)
        write_new(baseline, text)
        write_new(id_path(baseline), identity(text) + "\n")
        say("result=recorded %s" % identity(text))
        return EXIT_SAME

    before, recorded = load_baseline(baseline)
    say("baseline " + recorded)
    now = read_remote(args)
    changed = [k for k in before if k in now and before[k][0] != now[k][0]]
    removed = [k for k in before if k not in now]
    added = [k for k in now if k not in before]
    for label, keys, source in (("changed", changed, now), ("removed", removed, before), ("added", added, now)):
        for shown, key in sorted((source[k][1], k) for k in keys):
            say("%s %s %s" % (label, source[key][0].split(":", 1)[0], shown))
    counts = "entries=%d changed=%d removed=%d added=%d" % (len(before), len(changed), len(removed), len(added))
    if changed or removed:
        say("result=different " + counts)
        return EXIT_DIFFERENT
    if not added:
        say("result=same " + counts)
        return EXIT_SAME
    fingerprint = added_fingerprint(now, added)
    if args.accept_added is None:
        say("result=added_only %s added_fingerprint=%s" % (counts, fingerprint))
        return EXIT_ADDED
    if args.accept_added != fingerprint:
        # 前に見た一覧から変わった。もう一度見る。
        say("result=added_list_changed %s added_fingerprint=%s" % (counts, fingerprint))
        return EXIT_ADDED
    text = serialize(now)
    if len(now) < len(before):
        raise Failure("baseline_would_shrink", EXIT_BASELINE)
    suffix = ".before-" + dt.datetime.now().strftime("%Y%m%dT%H%M%S%f")
    for path in (baseline, id_path(baseline)):
        copy = path.with_name(path.name + suffix)
        if copy.exists():
            raise Failure("backup_exists", EXIT_BASELINE)
        shutil.copy2(str(path), str(copy))
    write_new(baseline, text)
    write_new(id_path(baseline), identity(text) + "\n")
    say("result=rebaselined %s previous=%s" % (identity(text), baseline.name + suffix))
    return EXIT_SAME


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description="06PC に残すディレクトリを基準と比べる")
    parser.add_argument("--baseline", required=True)
    parser.add_argument("--ssh-host")
    parser.add_argument("--timeout-s", type=int, default=1800)
    group = parser.add_mutually_exclusive_group()
    group.add_argument("--record", action="store_true")
    group.add_argument("--accept-added", metavar="指紋")
    return parser


def main(argv=None) -> int:
    args = build_parser().parse_args(argv)
    try:
        return run(args)
    except Failure as failure:
        say("result=ng reason=%s" % failure.reason)
        return failure.code


if __name__ == "__main__":
    sys.exit(main())
