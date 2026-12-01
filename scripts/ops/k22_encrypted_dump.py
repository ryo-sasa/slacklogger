#!/usr/bin/env python3
"""本番 DB（07PC）の暗号化ダンプと、復元の照合。NixOS で実行する。標準ライブラリだけを使う。

サブコマンド:
  dump    07PC の DB を 1 つのスナップショットで読み、暗号化したダンプを NixOS に書く。成功したら保持の整理をする。
  verify  最新のダンプを、/dev/shm の使い捨ての PostgreSQL 17 へ復元し、全表の行数をダンプ時の件数と照合する。
  prune   保持の整理だけを行う（--dry-run で消す対象を見る）。

平文のダンプはどこにも書かない（ssh → age のパイプ、復元は age -d → pg_restore のパイプ）。
本番（07PC）は読み取りだけで、ファイルも作らない。標準出力・状態ファイルには、件数・区分・時刻・ファイル名だけを出す。
終了コード: 0 成功 / 1 失敗 / 2 前提が足りない（何も始めていない）/ 3 復元はできたが件数が一致しない / 4 別の実行が動いている。
手順と構成は docs/recovery.md。
"""
from __future__ import annotations

import argparse
import datetime as dt
import fcntl
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Callable, Optional

EXIT_OK, EXIT_FAILED, EXIT_USAGE, EXIT_MISMATCH, EXIT_BUSY = 0, 1, 2, 3, 4

SSH_HOST = "slacklogger-wsl"  # 07PC（本番の WSL）
KEY_DIR = "~/.local/share/slacklogger-backup-key"
RECIPIENT_FILE = KEY_DIR + "/recipient.pub"
IDENTITY_FILE = KEY_DIR + "/slacklogger-backup.agekey"
OUT_ROOT = "~"
DIR_PREFIX = "slacklogger-backup-"
STATE_DIRNAME = "slacklogger-ops"
STATUS_NAME = "k22-backup-status.json"
LOCK_NAME = "k22-backup.lock"
REMOTE_PROGRAM = "k22_encrypted_dump_remote.py"
KEEP_DAILY, KEEP_WEEKLY = 7, 4
MIN_FREE_MIB = 2048  # 書き出し先の空き
MIN_SHM_MIB = 4096  # 復元に使う /dev/shm の空き（11-22 の復元で 1.6 GB）
DUMP_TIMEOUT_S = 1800
STALE_PARTIAL_S = 86400
MIN_DUMP_BYTES = 1024
SCRATCH_PREFIX = "k22-verify-"
SCRATCH_PORT = 55611  # TCP は開かない。ソケットのファイル名に使うだけ
STATUS_SCHEMA = "k22-backup-status/1"

SET_NAME_RE = r"k22-(\d{8}T\d{6}Z)"
DUMP_RE = re.compile(r"^" + SET_NAME_RE + r"\.pgdump\.age$")
MANAGED_RE = re.compile(r"^" + SET_NAME_RE + r"\.(pgdump\.age|pgdump\.age\.sha256|counts\.txt)(\.partial)?$")
DIR_RE = re.compile(r"^" + re.escape(DIR_PREFIX) + r"(\d{8})$")
RECIPIENT_RE = re.compile(r"^age1[a-z0-9]{58}$")
TDE_RE = re.compile(r"EXTENSION - pg_tde|COMMENT - EXTENSION pg_tde|ACL public FUNCTION pg_tde")


class Failure(Exception):
    """phase は失敗した段階の区分、detail は件数・区分だけの短い説明。"""

    def __init__(self, phase: str, detail: str = "", code: int = EXIT_FAILED):
        super().__init__(phase)
        self.phase, self.detail, self.code = phase, detail, code


def utc_stamp(epoch: float) -> str:
    return dt.datetime.fromtimestamp(epoch, dt.timezone.utc).strftime("%Y%m%dT%H%M%SZ")


def utc_iso(epoch: float) -> str:
    return dt.datetime.fromtimestamp(epoch, dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def sanitize(text: str) -> str:
    """外部コマンドの出力を、識別子と数字を伏せた短い 1 行にする（件数と区分だけを残す）。"""
    text = re.sub(r'"[^"]*"', '"<id>"', text)
    text = re.sub(r"'[^']*'", "'<id>'", text)
    text = re.sub(r"[0-9]+", "N", text)
    return text.strip()[:130]


def summarize_lines(lines, limit: int = 8) -> list[str]:
    seen: dict[str, int] = {}
    for line in lines:
        s = sanitize(line)
        if s:
            seen[s] = seen.get(s, 0) + 1
    ordered = sorted(seen.items(), key=lambda kv: -kv[1])[:limit]
    return ["%d x %s" % (n, s) for s, n in ordered]


def expand(path: str) -> Path:
    return Path(os.path.expanduser(path))


def state_dir(environ) -> Path:
    base = environ.get("XDG_STATE_HOME") or os.path.join(os.path.expanduser("~"), ".local", "state")
    return Path(base) / STATE_DIRNAME


class Ctx:
    def __init__(self, args, environ, now: Callable[[], float]):
        self.args = args
        self.environ = environ
        self.now = now
        self.status_path = Path(args.status_file) if getattr(args, "status_file", None) else state_dir(environ) / STATUS_NAME
        self.lock_path = Path(args.lock_file) if getattr(args, "lock_file", None) else state_dir(environ) / LOCK_NAME
        self.out_root = expand(getattr(args, "out_root", OUT_ROOT))

    def which(self, name: str) -> Optional[str]:
        return shutil.which(name, path=self.environ.get("PATH", os.defpath))


def say(msg: str) -> None:
    print(msg, flush=True)


# ---------------------------------------------------------------- 状態ファイル・排他

def load_status(path: Path) -> dict:
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and data.get("schema") == STATUS_SCHEMA:
            return data
    except (OSError, ValueError):
        pass
    return {"schema": STATUS_SCHEMA}


def save_status(path: Path, data: dict) -> None:
    path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    tmp = path.with_name(path.name + ".tmp")
    fd = os.open(str(tmp), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        json.dump(data, fh, ensure_ascii=False, indent=2, sort_keys=True)
        fh.write("\n")
        fh.flush()
        os.fsync(fh.fileno())
    os.replace(str(tmp), str(path))


def update_status(ctx: Ctx, section: str, **fields) -> None:
    data = load_status(ctx.status_path)
    block = dict(data.get(section) or {})
    block.update(fields)
    data[section] = block
    save_status(ctx.status_path, data)


class Lock:
    """dump・verify・prune の同時実行を防ぐ（保持の整理が、復元中のダンプを消さないように）。"""

    def __init__(self, path: Path):
        self.path = path
        self.fh = None

    def acquire(self) -> bool:
        self.path.parent.mkdir(parents=True, exist_ok=True)
        fd = os.open(str(self.path), os.O_RDWR | os.O_CREAT, 0o600)
        fh = os.fdopen(fd, "r+")
        try:
            fcntl.flock(fh.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
        except OSError:
            fh.close()
            return False
        self.fh = fh
        return True

    def release(self) -> None:
        if self.fh is not None:
            self.fh.close()
            self.fh = None


# ---------------------------------------------------------------- ダンプ

def read_recipients(path: Path) -> int:
    """宛先ファイルの形だけを確かめる（値は出さない）。age1... の行が 1 つ以上要る。"""
    try:
        lines = [ln.strip() for ln in path.read_text(encoding="utf-8").splitlines()]
    except OSError:
        raise Failure("recipient_unreadable", code=EXIT_USAGE)
    rec = [ln for ln in lines if ln and not ln.startswith("#")]
    if not rec or any(not RECIPIENT_RE.match(ln) for ln in rec):
        raise Failure("recipient_invalid", code=EXIT_USAGE)
    return len(rec)


def parse_remote_stderr(lines: list[str]) -> dict:
    info: dict = {"counts": {}, "other": []}
    for line in lines:
        head, _, rest = line.partition("|")
        if head == "CNT":
            name, _, n = rest.rpartition("|")
            if name and n.isdigit():
                info["counts"][name] = int(n)
                continue
        elif head in ("SNAPTIME", "VERSION", "IDLE_TX_TIMEOUT", "STMT_TIMEOUT", "TXN_READ_ONLY"):
            info[head] = rest
            continue
        elif head in ("DBBYTES", "COUNT_TABLES", "DUMP_RC", "PSQL_RC"):
            if rest.lstrip("-").isdigit():
                info[head] = int(rest)
                continue
        elif head == "TIME":
            phase, _, t = rest.partition("|")
            try:
                info.setdefault("time", {})[phase] = float(t)
                continue
            except ValueError:
                pass
        info["other"].append(line)
    return info


def check_remote(info: dict, rc_ssh: int, rc_age: int) -> None:
    if rc_ssh != 0:
        raise Failure("remote_failed", "ssh_rc=%d dump_rc=%s psql_rc=%s" % (rc_ssh, info.get("DUMP_RC"), info.get("PSQL_RC")))
    if rc_age != 0:
        raise Failure("encrypt_failed", "age_rc=%d" % rc_age)
    if info.get("TXN_READ_ONLY") != "on":
        raise Failure("snapshot_not_read_only")
    if info.get("DUMP_RC") != 0 or info.get("PSQL_RC") != 0:
        raise Failure("remote_failed", "dump_rc=%s psql_rc=%s" % (info.get("DUMP_RC"), info.get("PSQL_RC")))
    counts = info["counts"]
    if not counts or info.get("COUNT_TABLES") != len(counts):
        raise Failure("counts_incomplete", "tables=%d reported=%s" % (len(counts), info.get("COUNT_TABLES")))


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with open(path, "rb") as fh:
        for chunk in iter(lambda: fh.read(1 << 20), b""):
            h.update(chunk)
    return h.hexdigest()


def write_text_0600(path: Path, text: str) -> None:
    fd = os.open(str(path), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as fh:
        fh.write(text)
        fh.flush()
        os.fsync(fh.fileno())


def fsync_dir(path: Path) -> None:
    fd = os.open(str(path), os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def run_dump(ctx: Ctx) -> dict:
    args = ctx.args
    ssh, age = ctx.which("ssh"), ctx.which("age")
    if not ssh:
        raise Failure("ssh_missing", code=EXIT_USAGE)
    if not age:
        raise Failure("age_missing", "nix profile install nixpkgs#age などで PATH に入れる", code=EXIT_USAGE)
    recipient = expand(args.recipient)
    read_recipients(recipient)
    remote = Path(args.remote_program) if args.remote_program else Path(__file__).with_name(REMOTE_PROGRAM)
    if not remote.is_file():
        raise Failure("remote_program_missing", code=EXIT_USAGE)

    now = ctx.now()
    ts = utc_stamp(now)
    day = time.strftime("%Y%m%d", time.localtime(now))
    out_dir = ctx.out_root / (DIR_PREFIX + day)
    ctx.out_root.mkdir(parents=True, exist_ok=True)
    free_mib = shutil.disk_usage(ctx.out_root).free // (1 << 20)
    if free_mib < args.min_free_mib:
        raise Failure("disk_space", "free_mib=%d need=%d" % (free_mib, args.min_free_mib), code=EXIT_USAGE)
    out_dir.mkdir(mode=0o700, exist_ok=True)
    os.chmod(out_dir, 0o700)

    name = "k22-%s.pgdump.age" % ts
    final = out_dir / name
    partial = out_dir / (name + ".partial")
    if final.exists() or partial.exists():
        raise Failure("name_exists", name, code=EXIT_USAGE)

    ssh_cmd = [ssh, "-o", "BatchMode=yes", "-o", "ConnectTimeout=20", "-o", "ServerAliveInterval=15",
               "-o", "ServerAliveCountMax=8", args.ssh_host, "python3 -I -"]
    age_cmd = [age, "-R", str(recipient), "-o", str(partial)]
    started = time.monotonic()
    stderr_lines: list[str] = []
    try:
        with open(remote, "rb") as program:
            p_ssh = subprocess.Popen(ssh_cmd, stdin=program, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=ctx.environ)
            p_age = subprocess.Popen(age_cmd, stdin=p_ssh.stdout, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, env=ctx.environ)
            p_ssh.stdout.close()

            def drain():
                for raw in p_ssh.stderr:
                    stderr_lines.append(raw.decode("utf-8", "replace").rstrip("\n"))

            t = threading.Thread(target=drain, daemon=True)
            t.start()
            try:
                _, age_err = p_age.communicate(timeout=args.timeout_s)
                rc_age = p_age.returncode
                rc_ssh = p_ssh.wait(timeout=60)
            except subprocess.TimeoutExpired:
                for p in (p_ssh, p_age):
                    p.kill()
                    p.wait()
                raise Failure("timeout", "timeout_s=%d" % args.timeout_s)
            finally:
                t.join(timeout=10)
                p_ssh.stderr.close()
    except Failure:
        partial.unlink(missing_ok=True)
        raise
    except OSError as exc:
        partial.unlink(missing_ok=True)
        raise Failure("spawn_failed", type(exc).__name__)

    info = parse_remote_stderr(stderr_lines)
    try:
        check_remote(info, rc_ssh, rc_age)
        size = partial.stat().st_size if partial.exists() else 0
        if size < MIN_DUMP_BYTES:
            raise Failure("dump_too_small", "bytes=%d" % size)
    except Failure as exc:
        partial.unlink(missing_ok=True)
        others = summarize_lines(info["other"] + [ln for ln in age_err.decode("utf-8", "replace").splitlines()])
        if others:
            exc.detail = (exc.detail + " " if exc.detail else "") + "stderr=[" + "; ".join(others) + "]"
        raise

    digest = sha256_file(partial)
    counts = info["counts"]
    header = [
        "# 表ごとの行数（表名と件数だけ）。取得は 1 つの REPEATABLE READ READ ONLY のスナップショットで、pg_dump --snapshot と同じ時点。",
        "# snapshot_utc=%s server=%s" % (info.get("SNAPTIME", "unknown"), info.get("VERSION", "unknown")),
        "# dump=%s sha256=%s" % (name, digest),
    ]
    body = ["%s\t%d" % (k, counts[k]) for k in sorted(counts)]
    counts_path = out_dir / ("k22-%s.counts.txt" % ts)
    sha_path = out_dir / (name + ".sha256")
    try:
        counts_tmp = counts_path.with_name(counts_path.name + ".partial")
        sha_tmp = sha_path.with_name(sha_path.name + ".partial")
        write_text_0600(counts_tmp, "\n".join(header + body) + "\n")
        write_text_0600(sha_tmp, "%s  %s\n" % (digest, name))
        os.replace(str(counts_tmp), str(counts_path))
        os.replace(str(sha_tmp), str(sha_path))
        os.chmod(partial, 0o600)
        os.replace(str(partial), str(final))  # 診断が見る名前は最後に確定させる
        fsync_dir(out_dir)
    except OSError as exc:
        for p in (partial, counts_path, sha_path):
            p.unlink(missing_ok=True)
        raise Failure("finalize_failed", type(exc).__name__)

    times = info.get("time", {})
    return {
        "file": name, "bytes": final.stat().st_size, "sha256_prefix": digest[:12],
        "tables": len(counts), "rows": sum(counts.values()), "snapshot_utc": info.get("SNAPTIME"),
        "server_version": info.get("VERSION"), "idle_tx_timeout": info.get("IDLE_TX_TIMEOUT"),
        "seconds": round(time.monotonic() - started, 1),
        "dump_seconds": round(times.get("dump_done", 0) - times.get("counts_done", 0), 1) if times else None,
        "other_stderr_lines": len(info["other"]),
    }


# ---------------------------------------------------------------- 保持

def scan_sets(out_root: Path) -> tuple[list[dict], int, list[Path]]:
    """管理対象のダンプの組を返す。(組の一覧, 管理対象外のディレクトリ数, 管理対象のディレクトリの一覧)。

    管理対象は、名前が slacklogger-backup-<日付> で、中身が全部 k22-<UTC>.(pgdump.age|…sha256|counts.txt)（.partial 可）の
    ディレクトリだけ。ほかのファイル（identity.txt や別の形のダンプ）が 1 つでもあれば、そのディレクトリには触れない。
    """
    sets: dict[str, dict] = {}
    managed_dirs: list[Path] = []
    unmanaged = 0
    if not out_root.is_dir():
        return [], 0, []
    for entry in sorted(os.scandir(out_root), key=lambda e: e.name):
        m = DIR_RE.match(entry.name)
        if not m or entry.is_symlink() or not entry.is_dir(follow_symlinks=False):
            continue
        files = list(os.scandir(entry.path))
        if any(not MANAGED_RE.match(f.name) or f.is_symlink() or not f.is_file(follow_symlinks=False) for f in files):
            unmanaged += 1
            continue
        try:
            day = dt.datetime.strptime(m.group(1), "%Y%m%d").date()
        except ValueError:
            unmanaged += 1
            continue
        managed_dirs.append(Path(entry.path))
        for f in files:
            fm = MANAGED_RE.match(f.name)
            s = sets.setdefault(fm.group(1), {"ts": fm.group(1), "day": day, "dir": Path(entry.path), "files": []})
            s["files"].append(Path(f.path))
    return sorted(sets.values(), key=lambda s: s["ts"]), unmanaged, managed_dirs


def select_keep(complete: list[tuple], keep_daily: int, keep_weekly: int) -> set:
    """(日付, ts) の一覧から、残す ts を選ぶ。日次: 直近 keep_daily 日、各日の最新 1 本。
    週次: 日次より古いもののうち、直近 keep_weekly 週（ISO 週）、各週の最新 1 本。"""
    ordered = sorted(complete, key=lambda s: s[1], reverse=True)
    newest_per_day: dict = {}
    for day, ts in ordered:
        newest_per_day.setdefault(day, ts)
    daily_days = sorted(newest_per_day, reverse=True)[:keep_daily]
    keep = {newest_per_day[d] for d in daily_days}
    boundary = daily_days[-1] if daily_days else None
    newest_per_week: dict = {}
    for day, ts in ordered:
        if boundary is not None and day >= boundary:
            continue
        newest_per_week.setdefault(day.isocalendar()[:2], ts)
    for wk in sorted(newest_per_week, reverse=True)[:keep_weekly]:
        keep.add(newest_per_week[wk])
    return keep


def prune(ctx: Ctx, dry_run: bool = False) -> dict:
    sets, unmanaged, managed_dirs = scan_sets(ctx.out_root)
    complete = [s for s in sets if any(DUMP_RE.match(f.name) for f in s["files"])]
    keep = select_keep([(s["day"], s["ts"]) for s in complete], ctx.args.keep_daily, ctx.args.keep_weekly)
    now = ctx.now()
    removed_sets = removed_files = 0
    names: list[str] = []
    for s in sets:
        is_complete = s in complete
        if is_complete and s["ts"] in keep:
            continue
        if not is_complete:
            # ダンプ本体が無い部品（失敗の残り）は、1 日置いてから消す
            if any(now - f.stat().st_mtime < STALE_PARTIAL_S for f in s["files"] if f.exists()):
                continue
        removed_sets += 1
        for f in s["files"]:
            names.append(f.name)
            if not dry_run:
                f.unlink(missing_ok=True)
                removed_files += 1
    if not dry_run:
        for d in managed_dirs:
            try:
                d.rmdir()  # 空になったディレクトリだけ消える
            except OSError:
                pass
    return {"kept": len(keep), "removed_sets": removed_sets, "removed_files": removed_files,
            "unmanaged_dirs": unmanaged, "would_remove": names if dry_run else None}


# ---------------------------------------------------------------- 復元の照合

def read_counts(path: Path) -> dict:
    out: dict[str, int] = {}
    for line in path.read_text(encoding="utf-8").splitlines():
        if not line.strip() or line.startswith("#"):
            continue
        name, _, n = line.partition("\t")
        if not n.isdigit():
            raise Failure("counts_unreadable", code=EXIT_FAILED)
        out[name] = int(n)
    if not out:
        raise Failure("counts_empty")
    return out


def newest_dump(out_root: Path) -> Optional[Path]:
    sets, _, _ = scan_sets(out_root)
    done = [s for s in sets if any(DUMP_RE.match(f.name) for f in s["files"])]
    if not done:
        return None
    best = done[-1]
    return next(f for f in best["files"] if DUMP_RE.match(f.name))


def cleanup_stale_scratch(scratch_root: Path, pg_ctl: str, environ) -> int:
    removed = 0
    if not scratch_root.is_dir():
        return 0
    for entry in os.scandir(scratch_root):
        if not entry.name.startswith(SCRATCH_PREFIX) or entry.is_symlink() or not entry.is_dir(follow_symlinks=False):
            continue
        if entry.stat(follow_symlinks=False).st_uid != os.getuid():
            continue
        data = os.path.join(entry.path, "data")
        if os.path.exists(os.path.join(data, "postmaster.pid")):
            subprocess.run([pg_ctl, "-D", data, "-m", "immediate", "stop"], env=environ,
                           stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=60)
        shutil.rmtree(entry.path, ignore_errors=True)
        removed += 1
    return removed


def filter_toc(toc: str) -> tuple[str, int]:
    out, excluded = [], 0
    for line in toc.splitlines():
        if line and not line.startswith(";") and TDE_RE.search(line):
            out.append(";" + line)
            excluded += 1
        else:
            out.append(line)
    return "\n".join(out) + "\n", excluded


def decrypt_pipe(age: str, identity: Path, dump: Path, consumer_cmd: list[str], environ, *, stdout=None, stderr=None,
                 timeout: int = 1800):
    """age -d の出力をそのまま consumer に渡す（平文のダンプはディスクに置かない）。
    戻り値は (age の終了コード, consumer の終了コード, consumer の標準出力)。"""
    p_age = subprocess.Popen([age, "-d", "-i", str(identity), str(dump)], stdout=subprocess.PIPE,
                             stderr=subprocess.DEVNULL, env=environ)
    p_c = subprocess.Popen(consumer_cmd, stdin=p_age.stdout, stdout=stdout, stderr=stderr, env=environ)
    p_age.stdout.close()
    try:
        out, _ = p_c.communicate(timeout=timeout)
    except subprocess.TimeoutExpired:
        p_c.kill()
        p_age.kill()
        p_c.communicate()
        raise Failure("restore_timeout", "timeout_s=%d" % timeout)
    p_age.wait(timeout=60)
    return p_age.returncode, p_c.returncode, out


def run_verify(ctx: Ctx) -> dict:
    args = ctx.args
    tools = {n: ctx.which(n) for n in ("age", "initdb", "pg_ctl", "pg_restore", "psql", "createdb")}
    missing = [n for n, p in tools.items() if not p]
    if missing:
        raise Failure("tool_missing", ",".join(missing), code=EXIT_USAGE)
    identity = expand(args.identity)
    if not identity.is_file():
        raise Failure("identity_missing", code=EXIT_USAGE)
    dump = Path(args.file) if args.file else newest_dump(ctx.out_root)
    if dump is None or not dump.is_file():
        raise Failure("dump_missing", code=EXIT_USAGE)
    base = dump.name[: -len(".pgdump.age")]
    counts_path = dump.with_name(base + ".counts.txt")
    sha_path = dump.with_name(dump.name + ".sha256")
    if not counts_path.is_file() or not sha_path.is_file():
        raise Failure("manifest_missing", code=EXIT_USAGE)
    scratch_root = Path(args.scratch_root)
    shm_free = shutil.disk_usage(scratch_root).free // (1 << 20)
    if shm_free < args.min_shm_mib:
        raise Failure("scratch_space", "free_mib=%d need=%d" % (shm_free, args.min_shm_mib), code=EXIT_USAGE)

    started = time.monotonic()
    result: dict = {"file": dump.name}
    expected_sha = sha_path.read_text(encoding="utf-8").split()[0]
    if sha256_file(dump) != expected_sha:
        raise Failure("sha256_mismatch", dump.name)
    expected = read_counts(counts_path)
    result.update(tables_expected=len(expected), rows_expected=sum(expected.values()))

    stale = cleanup_stale_scratch(scratch_root, tools["pg_ctl"], ctx.environ)
    if stale:
        result["stale_scratch_removed"] = stale
    scratch = Path(tempfile.mkdtemp(prefix=SCRATCH_PREFIX, dir=str(scratch_root)))
    data = scratch / "data"
    started_pg = False
    try:
        r = subprocess.run([tools["initdb"], "-D", str(data), "-U", "postgres", "--auth=trust", "-E", "UTF8",
                            "--locale=C.UTF-8", "--no-sync"], capture_output=True, text=True, env=ctx.environ)
        if r.returncode != 0:
            raise Failure("initdb_failed", "rc=%d" % r.returncode)
        with open(data / "postgresql.conf", "a", encoding="utf-8") as fh:
            fh.write("\n".join([
                "listen_addresses = ''", "unix_socket_directories = '%s'" % scratch, "port = %d" % SCRATCH_PORT,
                "fsync = off", "synchronous_commit = off", "full_page_writes = off", "wal_level = minimal",
                "max_wal_senders = 0", "shared_buffers = 256MB", "maintenance_work_mem = 256MB",
                "max_wal_size = 1GB", "checkpoint_timeout = 30min", "autovacuum = off",
                "log_min_messages = warning", ""]))
        r = subprocess.run([tools["pg_ctl"], "-D", str(data), "-l", str(scratch / "server.log"), "-w", "-t", "60", "start"],
                           capture_output=True, text=True, env=ctx.environ)
        if r.returncode != 0:
            raise Failure("scratch_start_failed", "rc=%d" % r.returncode)
        started_pg = True
        conn = ["-h", str(scratch), "-p", str(SCRATCH_PORT), "-U", "postgres"]
        r = subprocess.run([tools["createdb"], *conn, "restore_check"], capture_output=True, text=True, env=ctx.environ)
        if r.returncode != 0:
            raise Failure("createdb_failed", "rc=%d" % r.returncode)

        rc_age, rc_pr, toc = decrypt_pipe(tools["age"], identity, dump, [tools["pg_restore"], "-l"], ctx.environ,
                                          stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
        if rc_pr != 0 or not toc:
            raise Failure("toc_failed", "age_rc=%d pg_restore_rc=%d" % (rc_age, rc_pr))
        toc_edit, excluded = filter_toc(toc.decode("utf-8", "replace"))
        result["excluded_toc_entries"] = excluded
        (scratch / "toc.edit").write_text(toc_edit, encoding="utf-8")

        errf = scratch / "restore.err"
        t0 = time.monotonic()
        with open(errf, "wb") as err_fh:
            rc_age, rc_pr, _ = decrypt_pipe(
                tools["age"], identity, dump,
                [tools["pg_restore"], *conn, "-d", "restore_check", "--no-owner", "--no-privileges",
                 "--no-table-access-method", "-L", str(scratch / "toc.edit")],
                ctx.environ, stdout=subprocess.DEVNULL, stderr=err_fh)
        result["restore_seconds"] = round(time.monotonic() - t0, 1)
        err_lines = errf.read_text(encoding="utf-8", errors="replace").splitlines()
        errors = [ln for ln in err_lines if ln.startswith("pg_restore: error")]
        result.update(restore_errors=len(errors), restore_warnings=sum(1 for ln in err_lines if "warning" in ln),
                      age_rc=rc_age, pg_restore_rc=rc_pr)
        if errors:
            result["restore_error_summary"] = summarize_lines(errors)

        sql_head = [tools["psql"], *conn, "-d", "restore_check", "-X", "-q", "-A", "-t", "-v", "ON_ERROR_STOP=1"]
        r = subprocess.run(sql_head, input=(
            "SELECT 'TBL|' || n.nspname || '.' || c.relname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace "
            "WHERE c.relkind IN ('r', 'p') AND n.nspname !~ '^(pg_|information_schema)' ORDER BY 1;"),
            capture_output=True, text=True, env=ctx.environ)
        if r.returncode != 0:
            raise Failure("restored_tables_unreadable", "rc=%d" % r.returncode)
        have = [ln[4:] for ln in r.stdout.splitlines() if ln.startswith("TBL|")]
        got: dict[str, int] = {}
        if have:
            parts = []
            for name in have:
                nsp, _, rel = name.partition(".")
                parts.append("SELECT 'CNT|%s|' || count(*) FROM \"%s\".\"%s\"" % (
                    name.replace("'", "''"), nsp.replace('"', '""'), rel.replace('"', '""')))
            r = subprocess.run(sql_head, input=" UNION ALL ".join(parts) + " ORDER BY 1;", capture_output=True, text=True,
                               env=ctx.environ)
            if r.returncode != 0:
                raise Failure("restored_counts_unreadable", "rc=%d" % r.returncode)
            for ln in r.stdout.splitlines():
                if ln.startswith("CNT|"):
                    _, nm, n = ln.split("|", 2)
                    got[nm] = int(n)
        mismatched = sorted(k for k in expected if got.get(k) != expected[k])
        result.update(
            tables_restored=len(have), rows_restored=sum(got.values()),
            missing_tables=len(set(expected) - set(have)), extra_tables=len(set(have) - set(expected)),
            mismatched_tables=len(mismatched), mismatched_names=mismatched[:10])
    finally:
        if started_pg:
            r = subprocess.run([tools["pg_ctl"], "-D", str(data), "-m", "fast", "-w", "-t", "60", "stop"],
                               capture_output=True, env=ctx.environ)
            if r.returncode != 0:
                subprocess.run([tools["pg_ctl"], "-D", str(data), "-m", "immediate", "stop"], capture_output=True,
                               env=ctx.environ)
        shutil.rmtree(scratch, ignore_errors=True)
        result["scratch_removed"] = not scratch.exists()
    result["seconds"] = round(time.monotonic() - started, 1)
    return result


# ---------------------------------------------------------------- サブコマンド

def cmd_dump(ctx: Ctx) -> int:
    started = ctx.now()
    try:
        res = run_dump(ctx)
    except Failure as exc:
        if exc.code == EXIT_USAGE:
            say("result=not_started phase=%s %s" % (exc.phase, exc.detail))
            return exc.code
        update_status(ctx, "dump", last_attempt_utc=utc_iso(started), result="failed",
                      failure={"phase": exc.phase, "detail": exc.detail})
        say("result=failed phase=%s %s" % (exc.phase, exc.detail))
        return exc.code
    update_status(ctx, "dump", last_attempt_utc=utc_iso(started), result="ok", failure=None,
                  last_success_utc=utc_iso(ctx.now()), **res)
    say("result=ok file=%(file)s bytes=%(bytes)d tables=%(tables)d rows=%(rows)d seconds=%(seconds)s" % res)
    if not ctx.args.no_prune:
        p = prune(ctx)
        update_status(ctx, "prune", utc=utc_iso(ctx.now()), kept=p["kept"], removed_sets=p["removed_sets"],
                      unmanaged_dirs=p["unmanaged_dirs"])
        say("prune kept=%d removed_sets=%d unmanaged_dirs=%d" % (p["kept"], p["removed_sets"], p["unmanaged_dirs"]))
    return EXIT_OK


def cmd_verify(ctx: Ctx) -> int:
    started = ctx.now()
    try:
        res = run_verify(ctx)
    except Failure as exc:
        if exc.code == EXIT_USAGE:
            say("result=not_started phase=%s %s" % (exc.phase, exc.detail))
            return exc.code
        update_status(ctx, "verify", last_attempt_utc=utc_iso(started), result="failed",
                      failure={"phase": exc.phase, "detail": exc.detail})
        say("result=failed phase=%s %s" % (exc.phase, exc.detail))
        return exc.code
    ok = (res["mismatched_tables"] == 0 and res["missing_tables"] == 0 and res["extra_tables"] == 0
          and res["restore_errors"] == 0 and res["age_rc"] == 0 and res["pg_restore_rc"] == 0
          and res["tables_restored"] == res["tables_expected"] and res["scratch_removed"])
    verdict = "match" if ok else "mismatch"
    block = dict(res, last_attempt_utc=utc_iso(started), result=verdict, failure=None)
    if ok:
        block["last_match_utc"] = utc_iso(ctx.now())
    update_status(ctx, "verify", **block)
    say("result=%s file=%s tables=%d/%d rows=%d/%d mismatched=%d restore_errors=%d seconds=%s" % (
        verdict, res["file"], res["tables_restored"], res["tables_expected"], res["rows_restored"],
        res["rows_expected"], res["mismatched_tables"], res["restore_errors"], res["seconds"]))
    if not ok:
        for name in res.get("mismatched_names", []):
            say("mismatched_table=%s" % name)
        for line in res.get("restore_error_summary", []):
            say("restore_error=%s" % line)
    return EXIT_OK if ok else EXIT_MISMATCH


def cmd_prune(ctx: Ctx) -> int:
    p = prune(ctx, dry_run=ctx.args.dry_run)
    say("prune kept=%d removed_sets=%d unmanaged_dirs=%d dry_run=%s" % (
        p["kept"], p["removed_sets"], p["unmanaged_dirs"], ctx.args.dry_run))
    for name in p["would_remove"] or []:
        say("would_remove=%s" % name)
    return EXIT_OK


def build_parser() -> argparse.ArgumentParser:
    ap = argparse.ArgumentParser(description="本番 DB の暗号化ダンプと復元の照合（NixOS で実行）")
    sub = ap.add_subparsers(dest="cmd", required=True)

    def common(p):
        p.add_argument("--out-root", default=OUT_ROOT, help="slacklogger-backup-<日付>/ を置く場所（既定 ~）")
        p.add_argument("--status-file", default=None)
        p.add_argument("--lock-file", default=None)

    d = sub.add_parser("dump", help="暗号化ダンプを 1 本取り、保持を整理する")
    common(d)
    d.add_argument("--ssh-host", default=SSH_HOST)
    d.add_argument("--recipient", default=RECIPIENT_FILE)
    d.add_argument("--remote-program", default=None)
    d.add_argument("--keep-daily", type=int, default=KEEP_DAILY)
    d.add_argument("--keep-weekly", type=int, default=KEEP_WEEKLY)
    d.add_argument("--min-free-mib", type=int, default=MIN_FREE_MIB)
    d.add_argument("--timeout-s", type=int, default=DUMP_TIMEOUT_S)
    d.add_argument("--no-prune", action="store_true")

    v = sub.add_parser("verify", help="最新のダンプを使い捨ての PostgreSQL 17 へ復元し、行数を照合する")
    common(v)
    v.add_argument("--file", default=None, help="照合するダンプ（既定は最新）")
    v.add_argument("--identity", default=IDENTITY_FILE)
    v.add_argument("--scratch-root", default="/dev/shm")
    v.add_argument("--min-shm-mib", type=int, default=MIN_SHM_MIB)

    r = sub.add_parser("prune", help="保持の整理だけを行う")
    common(r)
    r.add_argument("--keep-daily", type=int, default=KEEP_DAILY)
    r.add_argument("--keep-weekly", type=int, default=KEEP_WEEKLY)
    r.add_argument("--dry-run", action="store_true")
    return ap


def main(argv=None, *, environ=None, now: Callable[[], float] = time.time) -> int:
    args = build_parser().parse_args(argv)
    environ = dict(os.environ if environ is None else environ)
    old_umask = os.umask(0o077)
    try:
        ctx = Ctx(args, environ, now)
        lock = Lock(ctx.lock_path)
        if not lock.acquire():
            say("result=busy（別の dump・verify・prune が動いている）")
            return EXIT_BUSY
        try:
            return {"dump": cmd_dump, "verify": cmd_verify, "prune": cmd_prune}[args.cmd](ctx)
        finally:
            lock.release()
    finally:
        os.umask(old_umask)


if __name__ == "__main__":
    sys.exit(main())
