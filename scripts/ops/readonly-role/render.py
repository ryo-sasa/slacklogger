#!/usr/bin/env python3
"""読み取り専用のロール slacklogger_readonly の SQL を標準出力に書く。DB には接続しない。

  render.py apply    作成、または columns.json に合わせた付け直し。最後に check.sql を通す（superuser）
  render.py check    権限の検査だけ（読み取りのトランザクション。どのロールでも流せる）
  render.py remove   戻し。ロールを消し、外した PUBLIC の権限を付け直す（superuser）

apply と remove は、psql に -v apply=1 を付けたときだけ COMMIT する。付けなければ ROLLBACK する。
手順は docs/ops/readonly-db-role.md。
"""
from __future__ import annotations

import argparse
import json
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
DEFAULT_DATABASE = "slacklogger_k22"
_IDENT = re.compile(r"[a-z_][a-z0-9_]{0,62}")
_JSON_TAG = "$columns$"


def load_columns() -> dict:
    spec = json.loads((HERE / "columns.json").read_text(encoding="utf-8"))
    names: list[str] = list(spec["hidden_tables"])
    for key in ("readable", "optional_readable", "hidden_columns"):
        for table, columns in spec[key].items():
            names.append(table)
            names.extend(columns)
    if any(not _IDENT.fullmatch(name) for name in names):
        raise SystemExit("columns.json に識別子でない名前がある")
    return spec


def render(mode: str, database: str = DEFAULT_DATABASE) -> str:
    if mode not in ("apply", "check", "remove"):
        raise ValueError(mode)
    if not _IDENT.fullmatch(database):
        raise ValueError("database")
    spec = load_columns()
    payload = json.dumps({k: spec[k] for k in ("readable", "optional_readable")}, separators=(",", ":"))
    parts = [
        "-- scripts/ops/readonly-role/render.py %s の出力" % mode,
        "\\set ON_ERROR_STOP on",
        "BEGIN READ ONLY;" if mode == "check" else "BEGIN;",
        "SET LOCAL lock_timeout = '5s';",
        "SET LOCAL statement_timeout = '60s';",
        "SELECT set_config('slacklogger.readonly_database', '%s', true) AS a,\n"
        "       set_config('slacklogger.readonly_columns', %s%s%s, true) IS NOT NULL AS b \\gset readonly_"
        % (database, _JSON_TAG, payload, _JSON_TAG),
    ]
    if mode == "remove":
        parts.append((HERE / "remove.sql").read_text(encoding="utf-8").rstrip())
    else:
        if mode == "apply":
            parts.append((HERE / "apply.sql").read_text(encoding="utf-8").rstrip())
        parts.append((HERE / "check.sql").read_text(encoding="utf-8").rstrip())
    if mode == "check":
        parts.append("ROLLBACK;")
    else:
        parts += [
            "\\if :{?apply}",
            "COMMIT;",
            "\\echo 'readonly role %s: committed'" % mode,
            "\\else",
            "ROLLBACK;",
            "\\echo 'readonly role %s: rolled back (check only)'" % mode,
            "\\endif",
        ]
    return "\n".join(parts) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="slacklogger_readonly の SQL を出力する")
    parser.add_argument("mode", choices=["apply", "check", "remove"])
    parser.add_argument("--database", default=DEFAULT_DATABASE, help="接続先のデータベース名（既定: %(default)s）")
    args = parser.parse_args(argv)
    sys.stdout.write(render(args.mode, args.database))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
