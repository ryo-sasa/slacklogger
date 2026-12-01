#!/usr/bin/env python3
"""SlackLogger 診断の定期実行と通知（NixOS の user timer から起動する）。

slacklogger_health.py --json を実行し、前回の状態（状態ファイル）と比べて、新しく悪化したものだけを
hermes send 経由で既存の Matrix の部屋（hermes の DM）へ送る。SlackLogger 側の状態は変えない（読み取りのみ）。

通知の規則:
- 警告（WARN）・失敗（FAIL）の新規発生、または悪化（WARN→FAIL）: 通知する。
- 同じ状態が続く間の再通知:
  - WARN は、時間では繰り返さない。件数・区分が変わったとき（SIGNATURE_FACTS の件数、または数字を除いた文言）だけ
    「変化」として通知する。blocked が常に残る項目（collector.lanes など）が 6 時間ごとに出続けるのを避けるため。
  - FAIL は、6時間ごとに「継続中」として再通知する（直す必要がある状態）。
  - 続いている WARN は、毎日の定時の通知（下）の件数で分かる。
- 警告・失敗から正常（OK）に戻ったら「復旧」を通知する。FAIL→WARN のような改善は通知しない。
- 毎日 朝 9 時台（JST）の最初の実行で、全体の区分と FAIL・WARN・不明の件数だけの「定時」を 1 回送る。通知の仕組みが
  止まったときに、この通知が来ないことで気づくため。診断を実行できなかったときも送る（理由の区分つき）。
- 収集許可（admission）の残り時間は段階（72時間以内 / 24時間以内 / 6時間以内 / 期限切れ）で見て、
  段階が進んだときだけ通知する。段階が戻ったとき（更新後）は「解消」を通知する。
- 診断そのものが使えない回（ssh 接続不可、実行の失敗、全項目が不明など）が2回続いたら「診断不能」を通知する。
  使える回に戻ったら「診断が復旧」を通知する。
- 1回の実行の通知は最大1件にまとめる。送信に失敗したら状態を保存せず、次の実行で同じ判定から再試行する。

通知本文は件数・区分・時刻だけにする。チャンネル名、ID、UUID、メッセージ本文、秘密、URL は含めない
（送る前に取り除く）。宛先の ID は実行時に channel_directory から読むだけで、表示・記録しない。
状態とログは ~/.local/state/slacklogger-ops/ に置く（ディレクトリ 0700、ファイル 0600）。

使い方:
  python3 -B scripts/ops/slacklogger_notify.py                 # 診断を実行して判定し、必要なら送る
  python3 -B scripts/ops/slacklogger_notify.py --dry-run       # 送らず、保存もせず、判定と本文だけ表示する
  python3 -B scripts/ops/slacklogger_notify.py --input FILE --dry-run   # 保存済みの診断 JSON で判定する
  python3 -B scripts/ops/slacklogger_notify.py --test-send     # 固定文言を1回だけ送る（状態は変えない）
"""
from __future__ import annotations

import argparse
import datetime as _dt
import fcntl
import json
import os
import re
import subprocess
import sys
import time
from dataclasses import dataclass, field
from typing import Any, Callable, Optional

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)

import slacklogger_health as H  # noqa: E402  （閾値を診断と揃えるため。読み取りのみ）
from slacklogger_ops_common import FAIL, OK, UNKNOWN, WARN  # noqa: E402

HOME = os.path.expanduser("~")
STATE_DIR_DEFAULT = os.path.join(HOME, ".local", "state", "slacklogger-ops")
HERMES_DEFAULT = os.path.join(HOME, ".nix-profile", "bin", "hermes")
CHANNEL_DIRECTORY_DEFAULT = os.path.join(HOME, ".hermes", "channel_directory.json")
HEALTH_PATH = os.path.join(HERE, "slacklogger_health.py")
STATE_FILE = "state.json"
LOCK_FILE = "notify.lock"
LOG_FILE = "notify.log"
STATE_VERSION = 1
LOG_MAX_BYTES = 512 * 1024
REPEAT_S = 6 * 3600.0
HEARTBEAT_HOUR = 9   # 定時の通知を送る時（JST）。その時台の最初の実行で 1 日 1 回
UNAVAILABLE_THRESHOLD = 2
HEALTH_TIMEOUT_S = 900
SEND_TIMEOUT_S = 120
TEST_TEXT = "SlackLogger診断の通知テスト（件数のみ）"
JST = _dt.timezone(_dt.timedelta(hours=9))

LEVEL_RANK = {OK: 0, UNKNOWN: 1, WARN: 2, FAIL: 3}
STAGE_RANK = {"ok": 0, "72h": 1, "24h": 2, "6h": 3, "expired": 4}
EVENT_LABEL = {
    "new": "新規", "worse": "悪化", "repeat": "継続中", "changed": "変化", "recover": "復旧",
    "stage_up": "段階が進んだ", "stage_clear": "解消",
    "unavail": "診断不能", "unavail_repeat": "診断不能（継続中）", "avail_back": "診断が復旧",
    "heartbeat": "定時",
}
UNAVAIL_REASON = {
    "win_unreachable": "Windows 機（slacklogger-win）に接続できない",
    "all_unknown": "全項目が不明",
    "timeout": "診断の実行が時間切れ",
    "exit": "診断の終了コードが想定外",
    "parse": "診断の出力を読めない",
    "shape": "診断の出力の形が想定外",
    "spawn": "診断を起動できない",
    "input": "診断の入力ファイルを読めない",
}
STAGE_TEXT = {
    "ok": "残り %s 時間（72時間超に戻った。更新された可能性）",
    "72h": "残り %s 時間（72時間以内。次回の更新を計画）",
    "24h": "残り %s 時間（24時間以内。本日中に更新）",
    "6h": "残り %s 時間（6時間以内。直ちに更新の承認を依頼）",
    "expired": "期限切れ（収集が blocked になる恐れ。残り %s 時間）",
}

# 本文に入れてはいけないもの（送る前に必ず取り除く）。H.redact の後に適用する。
_SCRUB = [
    (re.compile(r"[A-Za-z][A-Za-z0-9+.-]*://\S+"), "<URL>"),
    (re.compile(r"\bxox[abprs]-\S+"), "<トークン>"),
    (re.compile(r"(?i)(password|passwd|token|secret|key|database_url|api[_-]?key)\s*[=:]\s*\S+"), "<秘密>"),
    (re.compile(r"-----BEGIN [A-Z ]+-----.*?-----END [A-Z ]+-----", re.DOTALL), "<秘密>"),
    (re.compile(r"[!$@#][^\s:]+:\S+"), "<ID>"),
    (re.compile(r"\b[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}\b"), "<UUID>"),
    (re.compile(r"\b(?=[A-Z0-9]*\d)[CDGUWTF][A-Z0-9]{8,}\b"), "<ID>"),
    (re.compile(r"[A-Za-z0-9_\-]{32,}"), "<長い文字列>"),
]


def scrub(text: Any) -> str:
    out = H.redact(str(text))
    for pattern, repl in _SCRUB:
        out = pattern.sub(repl, out)
    return out


def sanitize(text: Any, limit: int = 200) -> str:
    out = " ".join(scrub(text).split())
    return out if len(out) <= limit else out[: limit - 1] + "…"


def fmt_time(epoch: float) -> str:
    return _dt.datetime.fromtimestamp(epoch, JST).strftime("%Y-%m-%d %H:%M JST")


# ---------------------------------------------------------------------------
# 診断の結果を読む（純粋関数）
# ---------------------------------------------------------------------------


@dataclass
class Run:
    usable: bool
    reason: str = ""
    checks: list = field(default_factory=list)


def parse_health(stdout: bytes, returncode: Optional[int]) -> Run:
    """診断の標準出力（JSON）を読む。returncode が None のときは終了コードを見ない（入力ファイル用）。"""
    if returncode is not None and returncode not in (0, 1, 2):
        return Run(False, "exit")
    try:
        doc = json.loads(stdout.decode("utf-8", "replace"))
    except ValueError:
        return Run(False, "parse")
    checks = doc.get("checks") if isinstance(doc, dict) else None
    if not isinstance(checks, list) or not checks:
        return Run(False, "shape")
    if any(isinstance(c, dict) and c.get("key") == "win.ssh" and c.get("level") == UNKNOWN for c in checks):
        return Run(False, "win_unreachable", checks)
    if all(isinstance(c, dict) and c.get("level") == UNKNOWN for c in checks):
        return Run(False, "all_unknown", checks)
    return Run(True, "", checks)


@dataclass
class Obs:
    key: str
    kind: str      # "level"（OK/UNKNOWN/WARN/FAIL）または "stage"（収集許可の段階）
    rank: int
    label: str     # level のときは区分名、stage のときは段階名
    title: str
    text: str
    sig: Optional[str] = None   # 同じ区分のまま続くとき、これが変わったら「変化」として通知する


# WARN が続く間、件数が変わったかどうかを見る診断の事実（facts）。blocked のように、常に残る項目の件数を持つ。
# ここに無い項目は、数字を除いた文言（区分）だけを比べる。時刻・経過・残りのように毎回変わる値は入れない
# （入れると診断のたびに通知される）。
SIGNATURE_FACTS: dict[str, tuple[str, ...]] = {
    "collector.lanes": ("observation_blocked", "backfill_blocked"),
    "collector.observation": ("observation_blocked", "reasons"),
    "collector.lag": ("over_7d", "over_30d"),
}
_NUMBER_RE = re.compile(r"\d+(?:\.\d+)?")


def make_signature(key: str, facts: dict, text: str) -> str:
    """区分のまま続く状態の同一性。件数（SIGNATURE_FACTS）と、数字を除いた文言。"""
    counts = [facts.get(name) for name in SIGNATURE_FACTS.get(key, ())]
    return json.dumps([counts, _NUMBER_RE.sub("#", text)], ensure_ascii=False, sort_keys=True)


def admission_stage(facts: dict, warn_hours: tuple[float, float, float] = H.ADMISSION_WARN_HOURS) -> Optional[str]:
    """収集許可の段階。読めないときは None（前回の状態を保持する）。"""
    rows = facts.get("rows")
    expired = facts.get("expired")
    remaining = facts.get("remaining_h")
    if not isinstance(rows, int) or rows <= 0 or not isinstance(expired, int):
        return None
    if expired > 0:
        return "expired"
    if not isinstance(remaining, (int, float)):
        return None
    if remaining <= 0:
        return "expired"
    w72, w24, w6 = warn_hours
    if remaining <= w6:
        return "6h"
    if remaining <= w24:
        return "24h"
    if remaining <= w72:
        return "72h"
    return "ok"


def admission_rows(facts: dict) -> Optional[tuple[str, str]]:
    """収集許可の行数と公開条件（件数だけ）。読めないときは None。"""
    rows = facts.get("rows")
    flags = facts.get("flags_true")
    if not isinstance(rows, int) or not isinstance(flags, int):
        return None
    if rows == 0:
        return FAIL, "収集許可の行が 0 件"
    if flags != rows:
        return FAIL, "公開条件が偽の行が %d 件（収集対象外）" % (rows - flags)
    return OK, "行 %d 件、公開条件は全件 true" % rows


def stage_text(stage: str, remaining: Any) -> str:
    shown = "%.1f" % remaining if isinstance(remaining, (int, float)) and not isinstance(remaining, bool) else "不明"
    return STAGE_TEXT[stage] % shown


def observations(checks: list, warn_hours: tuple[float, float, float] = H.ADMISSION_WARN_HOURS) -> dict[str, Obs]:
    out: dict[str, Obs] = {}
    for c in checks:
        if not isinstance(c, dict):
            continue
        key = str(c.get("key") or "")
        if not key:
            continue
        level = c.get("level")
        title = str(c.get("title") or key)
        facts = c.get("facts") if isinstance(c.get("facts"), dict) else {}
        if key == "db.admission":
            stage = admission_stage(facts, warn_hours)
            if stage is not None:
                out["db.admission.stage"] = Obs(
                    "db.admission.stage", "stage", STAGE_RANK[stage], stage,
                    "収集許可（admission）の残り時間", stage_text(stage, facts.get("remaining_h")))
            rows = admission_rows(facts)
            if rows is not None:
                lvl, text = rows
                out["db.admission.rows"] = Obs(
                    "db.admission.rows", "level", LEVEL_RANK[lvl], lvl,
                    "収集許可（admission）の行と公開条件", text)
            continue
        if level not in LEVEL_RANK:
            continue
        text = sanitize(c.get("message") or "")
        out[key] = Obs(key, "level", LEVEL_RANK[level], level, title, text, make_signature(key, facts, text))
    return out


# ---------------------------------------------------------------------------
# 状態の遷移（純粋関数。テストで境界を確認する）
# ---------------------------------------------------------------------------


def is_bad(kind: str, rank: int) -> bool:
    return rank >= 2 if kind == "level" else rank >= 1


def _item(kind: str, rank: int, notified: bool, last: Optional[float], sig: Optional[str] = None) -> dict:
    item = {"kind": kind, "rank": rank, "notified": notified, "last_notified": last}
    if sig is not None:
        item["sig"] = sig
    return item


def _event(kind: str, obs: Obs) -> dict:
    return {"kind": kind, "key": obs.key, "title": obs.title, "label": obs.label, "text": obs.text}


def step_item(prev: Optional[dict], obs: Obs, now: float, repeat_s: float = REPEAT_S) -> tuple[dict, Optional[dict]]:
    """1項目の判定。戻り値は (新しい状態, 通知イベントまたは None)。"""
    prev = prev or {"rank": 0, "notified": False, "last_notified": None}
    prev_rank = int(prev.get("rank", 0))
    prev_bad = is_bad(obs.kind, prev_rank)
    prev_notified = bool(prev.get("notified"))
    prev_last = prev.get("last_notified")

    if obs.kind == "level" and obs.label == UNKNOWN:
        # 判定できなかった。悪化中の状態は保持し、回復とは扱わない。
        if prev_bad:
            return dict(prev), None
        return _item(obs.kind, obs.rank, False, None), None

    if not is_bad(obs.kind, obs.rank):
        event = _event("stage_clear" if obs.kind == "stage" else "recover", obs) if (prev_bad and prev_notified) else None
        return _item(obs.kind, obs.rank, False, None), event

    if not prev_bad or obs.rank > prev_rank:
        if obs.kind == "stage":
            kind = "stage_up"
        else:
            kind = "worse" if prev_bad else "new"
        return _item(obs.kind, obs.rank, True, now, obs.sig), _event(kind, obs)

    if obs.rank < prev_rank:
        # 改善したが、まだ警告・失敗。通知しない。
        return _item(obs.kind, obs.rank, prev_notified, prev_last, obs.sig), None

    # 同じ区分のまま続いている。段階の表示（収集許可）は段階が進んだときだけ通知する。
    if obs.kind == "level":
        prev_sig = prev.get("sig")
        if obs.sig is not None and prev_sig is not None and obs.sig != prev_sig:
            return _item(obs.kind, obs.rank, True, now, obs.sig), _event("changed", obs)   # 件数・区分が変わった
        if obs.rank >= LEVEL_RANK[FAIL] and prev_last is not None and now - float(prev_last) >= repeat_s:
            return _item(obs.kind, obs.rank, True, now, obs.sig), _event("repeat", obs)   # FAIL は繰り返す
    # 以前の状態ファイルに sig が無いときは、通知せずに今回の値を採る。
    return _item(obs.kind, obs.rank, prev_notified, prev_last, obs.sig), None


def step_unavailable(prev: dict, usable: bool, reason: str, now: float,
                     repeat_s: float = REPEAT_S) -> tuple[dict, Optional[dict]]:
    """診断そのものが使えない回の判定（連続 UNAVAILABLE_THRESHOLD 回で通知）。"""
    count = int(prev.get("count", 0))
    notified = bool(prev.get("notified"))
    last = prev.get("last_notified")
    if usable:
        event = {"kind": "avail_back", "text": "診断が使える状態に戻った"} if notified else None
        return {"count": 0, "notified": False, "last_notified": None, "reason": ""}, event
    count += 1
    base = {"count": count, "reason": reason}
    if count < UNAVAILABLE_THRESHOLD:
        return dict(base, notified=False, last_notified=None), None
    text = "%s（連続 %d 回）" % (UNAVAIL_REASON.get(reason, "診断を実行できない"), count)
    if not notified:
        return dict(base, notified=True, last_notified=now), {"kind": "unavail", "text": text}
    if last is not None and now - float(last) >= repeat_s:
        return dict(base, notified=True, last_notified=now), {"kind": "unavail_repeat", "text": text}
    return dict(base, notified=notified, last_notified=last), None


def heartbeat_text(run: Run) -> str:
    """定時の通知の本文。全体の区分と件数だけ（項目名・メッセージは含めない）。"""
    if not run.usable:
        return "診断を実行できなかった（%s）" % UNAVAIL_REASON.get(run.reason, "理由は区分なし")
    levels = [c.get("level") for c in run.checks if isinstance(c, dict)]
    fail, warn, unknown = levels.count(FAIL), levels.count(WARN), levels.count(UNKNOWN)
    overall = "FAIL あり" if fail else "WARN あり" if warn else "不明あり" if unknown else "全て OK"
    return "全体: %s（FAIL %d 件、WARN %d 件、不明 %d 件、全 %d 項目）" % (overall, fail, warn, unknown, len(levels))


def heartbeat_due(state: dict, now: float, hour: Optional[int]) -> bool:
    """朝 9 時台（JST）の最初の実行で、その日にまだ送っていなければ True。hour が None なら送らない。"""
    if hour is None or hour < 0:
        return False
    when = _dt.datetime.fromtimestamp(now, JST)
    if when.hour != hour:
        return False
    sent = (state.get("heartbeat") or {}).get("date")
    return sent != when.strftime("%Y-%m-%d")


def advance(state: dict, run: Run, now: float, repeat_s: float = REPEAT_S,
            warn_hours: tuple[float, float, float] = H.ADMISSION_WARN_HOURS,
            heartbeat_hour: Optional[int] = HEARTBEAT_HOUR) -> tuple[dict, list[dict]]:
    """前回の状態と今回の診断から、新しい状態と通知イベントを求める（保存はしない）。
    定時の通知（heartbeat）は、送れたときだけ状態（保存は呼び出し側）に日付が残る。送信に失敗すれば保存されず、
    次の実行（15 分後。同じ 9 時台）で再試行される。"""
    events: list[dict] = []
    unav, ev = step_unavailable(state.get("unavailable") or {}, run.usable, run.reason, now, repeat_s)
    if ev:
        events.append(ev)
    items = dict(state.get("items") or {})
    if run.usable:
        observed = observations(run.checks, warn_hours)
        for key in sorted(observed):
            new_item, ev = step_item(items.get(key), observed[key], now, repeat_s)
            items[key] = new_item
            if ev:
                events.append(ev)
    heartbeat = dict(state.get("heartbeat") or {})
    if heartbeat_due(state, now, heartbeat_hour):
        events.append({"kind": "heartbeat", "text": heartbeat_text(run)})
        heartbeat = {"date": _dt.datetime.fromtimestamp(now, JST).strftime("%Y-%m-%d")}
    new_state = {
        "version": STATE_VERSION,
        "items": items,
        "unavailable": unav,
        "last_run": {"at": int(now), "usable": run.usable, "reason": run.reason},
    }
    if heartbeat:
        new_state["heartbeat"] = heartbeat
    return new_state, events


def event_line(ev: dict) -> str:
    kind = ev["kind"]
    if kind in ("unavail", "unavail_repeat", "avail_back", "heartbeat"):
        return "[%s] %s" % (EVENT_LABEL[kind], ev["text"])
    if kind == "stage_up":
        return "[%s: %s] %s: %s" % (EVENT_LABEL[kind], ev["label"], ev["title"], ev["text"])
    if kind == "stage_clear":
        return "[%s] %s: %s" % (EVENT_LABEL[kind], ev["title"], ev["text"])
    if kind == "recover":
        return "[%s] %s: 現在 %s" % (EVENT_LABEL[kind], ev["title"], ev["label"])
    return "[%s %s] %s: %s" % (EVENT_LABEL[kind], ev["label"], ev["title"], ev["text"])


def render_body(events: list[dict], now: float) -> str:
    lines = ["SlackLogger 診断の通知（件数・区分のみ）", "判定時刻: %s" % fmt_time(now)]
    lines += ["- " + event_line(ev) for ev in events]
    lines.append("詳細: NixOS で scripts/ops/slacklogger_health.py を実行（読み取りのみ）")
    return scrub("\n".join(lines))


# ---------------------------------------------------------------------------
# 送信（hermes send。テストでは差し替える）
# ---------------------------------------------------------------------------


@dataclass
class SendResult:
    ok: bool
    category: str


def resolve_matrix_target(directory_path: str) -> Optional[str]:
    """既存の Matrix の宛先を channel_directory から1件だけ決める。ID は返すだけで表示しない。"""
    try:
        with open(directory_path, encoding="utf-8") as f:
            doc = json.load(f)
    except (OSError, ValueError):
        return None
    entries = ((doc.get("platforms") or {}).get("matrix") or []) if isinstance(doc, dict) else []
    ids = [e for e in entries if isinstance(e, dict) and isinstance(e.get("id"), str) and e.get("id")]
    if len(ids) == 1:
        chosen = ids
    else:
        chosen = [e for e in ids if e.get("type") == "dm"]
    if len(chosen) != 1:
        return None
    return "matrix:" + chosen[0]["id"]


class HermesSender:
    """hermes send --json で既存の宛先へ送る。結果は成否の区分だけを返す（送信先や応答の中身は返さない）。"""

    def __init__(self, hermes: str, target: str, timeout: float = SEND_TIMEOUT_S) -> None:
        self.hermes = hermes
        self.target = target
        self.timeout = timeout

    def __call__(self, text: str) -> SendResult:
        cmd = [self.hermes, "send", "--to", self.target, "--json"]
        try:
            cp = subprocess.run(cmd, input=text.encode("utf-8"), capture_output=True,
                                timeout=self.timeout, check=False)
        except subprocess.TimeoutExpired:
            return SendResult(False, "timeout")
        except OSError:
            return SendResult(False, "spawn")
        if cp.returncode != 0:
            return SendResult(False, "rc=%d" % cp.returncode)
        try:
            payload = json.loads(cp.stdout.decode("utf-8", "replace"))
        except ValueError:
            return SendResult(False, "parse")
        if isinstance(payload, dict) and payload.get("success") and not payload.get("error"):
            return SendResult(True, "ok")
        return SendResult(False, "rejected")


# ---------------------------------------------------------------------------
# 状態・ログ・ロック（ファイル操作）
# ---------------------------------------------------------------------------


def load_state(state_dir: str, quarantine: bool = True) -> dict:
    """状態を読む。壊れていたら .bad に退避して空から始める（quarantine=False のときは退避しない）。"""
    path = os.path.join(state_dir, STATE_FILE)
    try:
        with open(path, encoding="utf-8") as f:
            data = json.load(f)
    except FileNotFoundError:
        return {}
    except (OSError, ValueError):
        if quarantine:
            try:
                os.replace(path, path + ".bad")
            except OSError:
                pass
        return {}
    return data if isinstance(data, dict) and data.get("version") == STATE_VERSION else {}


def save_state(state_dir: str, state: dict) -> None:
    path = os.path.join(state_dir, STATE_FILE)
    tmp = path + ".tmp"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(fd, "w", encoding="utf-8") as f:
        json.dump(state, f, ensure_ascii=False, indent=2, sort_keys=True)
        f.write("\n")
    os.replace(tmp, path)


def write_log(state_dir: str, now: float, line: str) -> None:
    path = os.path.join(state_dir, LOG_FILE)
    try:
        if os.path.exists(path) and os.path.getsize(path) > LOG_MAX_BYTES:
            os.replace(path, path + ".1")
        fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
        with os.fdopen(fd, "a", encoding="utf-8") as f:
            f.write("%s %s\n" % (fmt_time(now), line))
    except OSError:
        pass


def try_lock(state_dir: str) -> Optional[int]:
    fd = os.open(os.path.join(state_dir, LOCK_FILE), os.O_RDWR | os.O_CREAT, 0o600)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except OSError:
        os.close(fd)
        return None
    return fd


def run_health_live(python: str, health_path: str, timeout: float) -> Run:
    try:
        cp = subprocess.run([python, "-B", health_path, "--json"], capture_output=True,
                            timeout=timeout, stdin=subprocess.DEVNULL, check=False)
    except subprocess.TimeoutExpired:
        return Run(False, "timeout")
    except OSError:
        return Run(False, "spawn")
    return parse_health(cp.stdout, cp.returncode)


def run_health_input(path: str) -> Run:
    try:
        with open(path, "rb") as f:
            data = f.read()
    except OSError:
        return Run(False, "input")
    return parse_health(data, None)


def summary_line(run: Run, events: list[dict]) -> str:
    kinds = ",".join("%s:%s" % (ev["kind"], ev.get("key", "-")) for ev in events) or "-"
    return "usable=%s reason=%s events=%d %s" % ("yes" if run.usable else "no", run.reason or "-", len(events), kinds)


# ---------------------------------------------------------------------------
# 実行
# ---------------------------------------------------------------------------


def _test_send(args: argparse.Namespace, sender: Optional[Callable[[str], SendResult]]) -> int:
    send_fn = sender
    if send_fn is None:
        target = resolve_matrix_target(os.path.expanduser(args.channel_directory))
        if target is None:
            print("テスト送信: 中止（既存の Matrix の宛先を1件に決められない）")
            return 1
        send_fn = HermesSender(os.path.expanduser(args.hermes), target)
    result = send_fn(TEST_TEXT)
    print("テスト送信: %s" % ("成功" if result.ok else "失敗（%s）" % result.category))
    return 0 if result.ok else 1


def main(argv: Optional[list[str]] = None, *, clock: Callable[[], float] = time.time,
         health_runner: Optional[Callable[[], Run]] = None,
         sender: Optional[Callable[[str], SendResult]] = None) -> int:
    ap = argparse.ArgumentParser(description="SlackLogger 診断の判定と通知（読み取り専用の診断を使う）")
    ap.add_argument("--state-dir", default=STATE_DIR_DEFAULT)
    ap.add_argument("--health", default=HEALTH_PATH, help="診断スクリプトのパス")
    ap.add_argument("--python", default=sys.executable, help="診断を実行する Python")
    ap.add_argument("--hermes", default=HERMES_DEFAULT, help="hermes の実行ファイル")
    ap.add_argument("--channel-directory", default=CHANNEL_DIRECTORY_DEFAULT)
    ap.add_argument("--input", default=None, help="診断 JSON をファイルから読む（確認・テスト用）")
    ap.add_argument("--repeat-hours", type=float, default=REPEAT_S / 3600.0,
                    help="FAIL が続くときの再通知の間隔（時間）。WARN は件数・区分が変わったときだけ通知する")
    ap.add_argument("--heartbeat-hour", type=int, default=HEARTBEAT_HOUR,
                    help="定時の通知を送る時（JST、0〜23。その時台の最初の実行で 1 日 1 回。-1 で送らない。既定: %d）"
                    % HEARTBEAT_HOUR)
    ap.add_argument("--dry-run", action="store_true", help="送らず、状態も保存しない")
    ap.add_argument("--test-send", action="store_true", help="固定文言を1回だけ送る（状態は変えない）")
    args = ap.parse_args(argv)
    now = clock()

    if args.test_send:
        return _test_send(args, sender)

    state_dir = os.path.expanduser(args.state_dir)
    repeat_s = args.repeat_hours * 3600.0
    if health_runner is None:
        if args.input:
            health_runner = lambda: run_health_input(args.input)  # noqa: E731
        else:
            health_runner = lambda: run_health_live(args.python, args.health, HEALTH_TIMEOUT_S)  # noqa: E731

    lock_fd: Optional[int] = None
    if not args.dry_run:
        os.makedirs(state_dir, mode=0o700, exist_ok=True)
        os.chmod(state_dir, 0o700)
        lock_fd = try_lock(state_dir)
        if lock_fd is None:
            print("slacklogger-notify: 前回の実行がまだ動いているため、今回は見送る")
            return 0
    try:
        run = health_runner()
        state = load_state(state_dir, quarantine=not args.dry_run)
        new_state, events = advance(state, run, now, repeat_s, heartbeat_hour=args.heartbeat_hour)
        summary = summary_line(run, events)

        if args.dry_run:
            print(render_body(events, now) if events else "通知なし（判定のみ）")
            print("判定: " + summary)
            return 0

        if not events:
            save_state(state_dir, new_state)
            write_log(state_dir, now, summary + " send=none")
            print("slacklogger-notify: " + summary)
            return 0

        body = render_body(events, now)
        if sender is None:
            target = resolve_matrix_target(os.path.expanduser(args.channel_directory))
            if target is None:
                write_log(state_dir, now, summary + " send=no_target")
                print("slacklogger-notify: 送信先を決められない（状態は保存しない）")
                return 1
            send_fn: Callable[[str], SendResult] = HermesSender(os.path.expanduser(args.hermes), target)
        else:
            send_fn = sender
        result = send_fn(body)
        if not result.ok:
            write_log(state_dir, now, summary + " send=fail(%s)" % result.category)
            print("slacklogger-notify: 送信に失敗（%s）。状態は保存せず、次回に再試行する" % result.category)
            return 1
        save_state(state_dir, new_state)
        write_log(state_dir, now, summary + " send=ok")
        print("slacklogger-notify: " + summary + " send=ok")
        return 0
    finally:
        if lock_fd is not None:
            os.close(lock_fd)


if __name__ == "__main__":
    sys.exit(main())
