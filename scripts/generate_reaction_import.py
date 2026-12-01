#!/usr/bin/env python3
"""Slack の標準エクスポートのリアクションを取り込む所有者 SQL を作る（一回きり）。

エクスポートの ZIP を読み、リアクションの付いたメッセージを一時表に入れて、保存済みの
メッセージのうち message_reactions に行が無いものだけに追加する SQL を標準出力に書く。
収集が書いた行は上書きしない。DB には接続しない。件数は標準エラー出力に書く。

出力の SQL は確認だけで ROLLBACK する。psql に -v apply=1 を付けると COMMIT する。
SQL にはチャンネル ID、投稿の時刻、絵文字の名前、利用者 ID が入る。ファイルに保存せず、
パイプで所有者の psql に渡す:

  age -d -i <鍵> <export.zip.age> \\
    | python3 -I -B scripts/generate_reaction_import.py --export - \\
    | ssh <本番> '<owner-psql.sh> -q -f -'

--summary は SQL を書かずに件数だけを出す。
"""

import argparse
import collections
import io
import json
import re
import sys
import zipfile

MAX_ZIP_BYTES = 1 << 30
MAX_MEMBER_BYTES = 64 << 20
MAX_KINDS = 200
MAX_USERS = 1000
DAILY = re.compile(r"^([^/]+)/\d{4}-\d{2}-\d{2}\.json$")
TS = re.compile(r"^[1-9]\d{0,11}\.\d{6}$")
CHANNEL_ID = re.compile(r"^[CG][A-Z0-9]{2,63}$")
USER_ID = re.compile(r"^[A-Za-z0-9_]{1,64}$")


class ImportFailure(Exception):
    """固定の区分だけを持つ。エクスポートの中身を入れない。"""


def reactions_of(value):
    """収集の parser と同じ条件。読めなければ None。"""
    if not isinstance(value, list) or len(value) > MAX_KINDS:
        return None
    names = set()
    result = []
    for entry in value:
        if not isinstance(entry, dict):
            return None
        name, count, users = entry.get("name"), entry.get("count"), entry.get("users")
        if (not isinstance(name, str) or not 0 < len(name) <= 100 or name in names
                or any(c.isspace() or ord(c) < 32 or 127 <= ord(c) < 160 for c in name)):
            return None
        if type(count) is not int or not 0 < count < 1 << 31:
            return None
        if not isinstance(users, list) or any(
                not isinstance(u, str) or not USER_ID.match(u) for u in users):
            return None
        names.add(name)
        result.append({"name": name, "count": count, "users": users[:MAX_USERS]})
    return result


def member_names(archive):
    """Slack の ZIP は名前に UTF-8 の印を付けないので、読み直す。"""
    members = {}
    for info in archive.infolist():
        name = info.filename
        if not info.flag_bits & 0x800:
            try:
                name = name.encode("cp437").decode("utf-8")
            except (UnicodeEncodeError, UnicodeDecodeError):
                pass
        members[name] = info
    return members


def load_member(archive, info):
    if info.file_size > MAX_MEMBER_BYTES:
        raise ImportFailure("member_too_large")
    try:
        value = json.loads(archive.read(info))
    except (ValueError, zipfile.BadZipFile):
        raise ImportFailure("member_unreadable") from None
    if not isinstance(value, list):
        raise ImportFailure("member_not_a_list")
    return value


def read_export(data):
    """{(channel ID, ts): reactions} と件数を返す。"""
    try:
        archive = zipfile.ZipFile(io.BytesIO(data))
    except zipfile.BadZipFile:
        raise ImportFailure("not_a_zip") from None
    members = member_names(archive)
    if "channels.json" not in members:
        raise ImportFailure("channels_json_missing")
    channels = {}
    for listing in ("channels.json", "groups.json"):
        if listing not in members:
            continue
        for channel in load_member(archive, members[listing]):
            name, ident = channel.get("name"), channel.get("id")
            if not isinstance(name, str) or not isinstance(ident, str) or not CHANNEL_ID.match(ident):
                raise ImportFailure("channel_list_invalid")
            if channels.setdefault(name, ident) != ident:
                raise ImportFailure("channel_name_ambiguous")
    rows = {}
    counts = collections.Counter()
    for name in sorted(members):
        match = DAILY.match(name)
        if not match:
            continue
        counts["daily_files"] += 1
        for record in load_member(archive, members[name]):
            if not isinstance(record, dict) or not record.get("reactions"):
                continue
            counts["messages_with_reactions"] += 1
            channel = channels.get(match.group(1))
            if channel is None:
                counts["skipped_unlisted_channel"] += 1
                continue
            ts = record.get("ts")
            reactions = reactions_of(record["reactions"])
            if record.get("subtype") == "tombstone":
                counts["skipped_deleted_parent"] += 1
            elif not isinstance(ts, str) or not TS.match(ts) or reactions is None:
                counts["skipped_unreadable"] += 1
            else:
                if (channel, ts) in rows:
                    counts["repeated_message"] += 1
                rows[(channel, ts)] = reactions
    counts["rows"] = len(rows)
    counts["reaction_entries"] = sum(len(r) for r in rows.values())
    return rows, counts


def copy_field(value):
    return value.replace("\\", "\\\\").replace("\t", "\\t").replace("\n", "\\n").replace("\r", "\\r")


PREAMBLE = """-- scripts/generate_reaction_import.py の出力。保存しない。
-- 確認のみ（ROLLBACK）: psql "$OWNER_URL" -X -q -f -
-- 適用（COMMIT）:       psql "$OWNER_URL" -X -q -v apply=1 -f -
\\set ON_ERROR_STOP on
-- エラーに行の内容を出さない。
\\set VERBOSITY terse
\\set SHOW_CONTEXT never
BEGIN;
SET LOCAL lock_timeout = '5s';
SET LOCAL statement_timeout = '120s';
CREATE TEMP TABLE reaction_import (
    slack_channel_id text NOT NULL,
    ts text NOT NULL,
    reactions jsonb NOT NULL,
    PRIMARY KEY (slack_channel_id, ts)
) ON COMMIT DROP;
COPY reaction_import (slack_channel_id, ts, reactions) FROM stdin;
"""

APPLY = """\\.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM public.channels
               WHERE slack_channel_id IN (SELECT slack_channel_id FROM reaction_import)
               GROUP BY slack_channel_id HAVING count(*) > 1) THEN
        RAISE EXCEPTION 'a channel exists in more than one workspace';
    END IF;
END
$$;

CREATE TEMP TABLE reaction_match ON COMMIT DROP AS
SELECT i.reactions, c.id AS channel_id, m.id AS message_id, r.source AS existing
FROM reaction_import i
LEFT JOIN public.channels c ON c.slack_channel_id = i.slack_channel_id
LEFT JOIN public.messages m ON m.workspace_id = c.workspace_id AND m.channel_id = c.id
     AND m.source_ts = i.ts AND m.state <> 'deleted'
LEFT JOIN public.message_reactions r ON r.message_id = m.id;

WITH added AS (
    INSERT INTO public.message_reactions (message_id, reactions, source)
    SELECT message_id, reactions, 'export' FROM reaction_match
    WHERE message_id IS NOT NULL AND existing IS NULL
    ON CONFLICT (message_id) DO NOTHING
    RETURNING 1
)
SELECT count(*) AS export_rows,
    count(*) FILTER (WHERE channel_id IS NULL) AS channel_not_stored,
    count(*) FILTER (WHERE channel_id IS NOT NULL AND message_id IS NULL) AS message_not_stored,
    count(*) FILTER (WHERE existing = 'slack') AS kept_from_slack,
    count(*) FILTER (WHERE existing = 'export') AS already_imported,
    (SELECT count(*) FROM added) AS inserted
FROM reaction_match;

\\if :{?apply}
COMMIT;
\\echo 'reaction import: committed'
\\else
ROLLBACK;
\\echo 'reaction import: rolled back (check only)'
\\endif
"""


def render(rows, out):
    out.write(PREAMBLE)
    for (channel, ts), reactions in sorted(rows.items()):
        payload = json.dumps(reactions, ensure_ascii=True, separators=(",", ":"))
        out.write("%s\t%s\t%s\n" % (channel, ts, copy_field(payload)))
    out.write(APPLY)


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--export", required=True, help="エクスポートの ZIP。- は標準入力")
    parser.add_argument("--summary", action="store_true", help="件数だけを出す")
    args = parser.parse_args(argv)
    try:
        if args.export == "-":
            data = sys.stdin.buffer.read(MAX_ZIP_BYTES + 1)
        else:
            with open(args.export, "rb") as handle:
                data = handle.read(MAX_ZIP_BYTES + 1)
        if len(data) > MAX_ZIP_BYTES:
            raise ImportFailure("export_too_large")
        rows, counts = read_export(data)
        if not rows:
            raise ImportFailure("no_reactions")
    except ImportFailure as failure:
        print("error=%s" % failure, file=sys.stderr)
        return 2
    except Exception as error:  # 中身が入り得るので、種類の名前だけを出す。
        print("error=unexpected type=%s" % type(error).__name__, file=sys.stderr)
        return 2
    for key in ("daily_files", "messages_with_reactions", "rows", "reaction_entries",
                "skipped_unlisted_channel", "skipped_deleted_parent", "skipped_unreadable",
                "repeated_message"):
        print("%s=%d" % (key, counts[key]), file=sys.stderr)
    if not args.summary:
        render(rows, sys.stdout)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
