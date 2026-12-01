"""エクスポートのリアクションの取り込み。合成データだけを使う。

DB の試験は TEST_DATABASE_URL（使い捨ての PostgreSQL の所有者。db_guard と同じ
127.0.0.1:55432 か 55433 の試験用 DB）があるときだけ流す。中身を消して移行し直す。
"""
import io
import json
import os
import re
import shutil
import subprocess
import sys
import unittest
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))
import generate_reaction_import as tool  # noqa: E402

CHANNEL = "C00SYNTH01"
OTHER = "C00SYNTH02"


def reaction(name, *users, count=None):
    return {"name": name, "users": list(users), "count": len(users) if count is None else count}


def export_zip(days, channels=None):
    buffer = io.BytesIO()
    with zipfile.ZipFile(buffer, "w") as archive:
        archive.writestr("channels.json", json.dumps(channels or [
            {"id": CHANNEL, "name": "合成の部屋"}, {"id": OTHER, "name": "synthetic-two"}]))
        for name, records in days.items():
            archive.writestr(name, json.dumps(records))
    return buffer.getvalue()


def sample():
    return export_zip({
        "合成の部屋/2024-04-01.json": [
            {"ts": "1700000000.000001", "reactions": [reaction("+1", "U_SYN_A", "U_SYN_B")]},
            {"ts": "1700000000.000002", "reactions": [reaction('back\\slash"quote', "U_SYN_A")]},
            {"ts": "1700000000.000003"},
            {"ts": "1700000000.000004", "reactions": "broken"},
            {"ts": "1700000000.000005", "subtype": "tombstone", "reactions": [reaction("a", "U_SYN_A")]},
            {"ts": "1700000000.000006", "reactions": [reaction("eyes", "U_SYN_A")]},
        ],
        "synthetic-two/2024-04-02.json": [
            {"ts": "1700000000.000007", "reactions": [reaction("many", "U_SYN_A", count=70)]},
        ],
        "unlisted/2024-04-02.json": [
            {"ts": "1700000000.000008", "reactions": [reaction("a", "U_SYN_A")]},
        ],
    })


class ReadExport(unittest.TestCase):
    def test_reads_reactions_and_counts_what_it_skips(self):
        rows, counts = tool.read_export(sample())
        self.assertEqual(sorted(rows), [
            (CHANNEL, "1700000000.000001"), (CHANNEL, "1700000000.000002"),
            (CHANNEL, "1700000000.000006"), (OTHER, "1700000000.000007")])
        self.assertEqual(rows[(OTHER, "1700000000.000007")][0]["count"], 70)
        self.assertEqual(
            (counts["messages_with_reactions"], counts["skipped_unlisted_channel"],
             counts["skipped_deleted_parent"], counts["skipped_unreadable"], counts["rows"],
             counts["reaction_entries"]),
            (7, 1, 1, 1, 4, 4))

    def test_names_without_the_utf8_flag_are_read(self):
        # An ASCII name of the same length is written without the mark, then
        # replaced by the UTF-8 bytes, which is how Slack writes names.
        name = "合成の部屋".encode("utf-8")
        placeholder = b"x" * len(name)
        buffer = io.BytesIO()
        with zipfile.ZipFile(buffer, "w") as archive:
            archive.writestr("channels.json", json.dumps([{"id": CHANNEL, "name": "合成の部屋"}]))
            archive.writestr(placeholder.decode() + "/2024-04-01.json", json.dumps(
                [{"ts": "1700000000.000001", "reactions": [reaction("a", "U_SYN_A")]}]))
        data = buffer.getvalue().replace(placeholder, name)
        self.assertEqual(len(tool.read_export(data)[0]), 1)

    def test_failures_carry_no_content(self):
        for data, code in ((b"junk", "not_a_zip"),
                           (export_zip({}, channels=[{"id": "bad", "name": "x"}]),
                            "channel_list_invalid")):
            with self.assertRaises(tool.ImportFailure) as caught:
                tool.read_export(data)
            self.assertEqual(str(caught.exception), code)

    def test_the_script_prints_counts_only_in_summary_mode(self):
        result = subprocess.run(
            [sys.executable, "-I", "-B", str(ROOT / "scripts/generate_reaction_import.py"),
             "--export", "-", "--summary"], input=sample(), capture_output=True, check=True)
        self.assertEqual(result.stdout, b"")
        for line in result.stderr.decode().splitlines():
            self.assertRegex(line, r"^[a-z_]+=\d+$")


OWNER_URL = os.environ.get("TEST_DATABASE_URL", "")
GUARD = re.compile(
    r"^postgresql://slacklogger_owner@127\.0\.0\.1:(55432/slacklogger_test|55433/slacklogger_tde_test)$")


@unittest.skipUnless(GUARD.match(OWNER_URL) and shutil.which("psql"),
                     "no disposable synthetic PostgreSQL")
class ImportIntoPostgres(unittest.TestCase):
    def psql(self, sql, *args):
        result = subprocess.run(
            ["psql", OWNER_URL, "-X", "-q", "-A", "-t", "-v", "ON_ERROR_STOP=1", *args, "-f", "-"],
            input=sql.encode(), capture_output=True)
        self.assertEqual(result.returncode, 0, result.stderr.decode()[-500:])
        return result.stdout.decode().split()

    def test_inserts_only_where_nothing_is_stored(self):
        if self.psql("SELECT to_regclass('public.messages') IS NULL;") != ["t"]:
            self.skipTest("needs a fresh database")
        for migration in sorted((ROOT / "migrations").glob("*.sql")):
            self.psql("BEGIN;\n" + migration.read_text(encoding="utf-8") + "\nCOMMIT;")
        workspace = "11111111-1111-4111-8111-111111111111"
        channel = "22222222-2222-4222-8222-222222222222"
        self.psql(
            "INSERT INTO workspaces (id, slack_team_id, display_name, state)"
            f" VALUES ('{workspace}', 'T_SYN', 'synthetic', 'enabled');"
            "INSERT INTO channels (id, workspace_id, slack_channel_id, name, kind, collected)"
            f" VALUES ('{channel}', '{workspace}', '{CHANNEL}', 'synthetic', 'public', true);")
        for n, ts in enumerate(("1700000000.000001", "1700000000.000002", "1700000000.000006")):
            self.psql(
                "INSERT INTO messages (id, workspace_id, channel_id, source_team_id,"
                " source_channel_id, source_ts, source_ts_micros, author_slack_user_id, body_text,"
                " body_format, state, content_version, source_version_micros, content_hash, created_at)"
                f" VALUES ('33333333-3333-4333-8333-33333333333{n}', '{workspace}', '{channel}',"
                f" 'T_SYN', '{CHANNEL}', '{ts}', {int(ts.replace('.', ''))}, 'U_SYN_A', 'synthetic',"
                f" 'slack_mrkdwn', 'visible', '{ts}', {int(ts.replace('.', ''))},"
                " decode(repeat('00', 32), 'hex'), now());")
        # The collector already saw no reaction on the third message.
        self.psql("INSERT INTO message_reactions (message_id, reactions, source)"
                  " VALUES ('33333333-3333-4333-8333-333333333332', '[]', 'slack');")
        out = io.StringIO()
        tool.render(tool.read_export(sample())[0], out)
        sql = out.getvalue()
        count = "SELECT count(*) FROM message_reactions;"
        # export rows, channel not stored, message not stored, kept, imported, inserted
        self.assertEqual(self.psql(sql)[0], "4|1|0|1|0|2")
        self.assertEqual(self.psql(count), ["1"])
        self.assertEqual(self.psql(sql, "-v", "apply=1")[0], "4|1|0|1|0|2")
        self.assertEqual(self.psql(count), ["3"])
        self.assertEqual(self.psql(sql, "-v", "apply=1")[0], "4|1|0|1|2|0")
        stored = self.psql(
            "SELECT reactions -> 0 ->> 'name' FROM message_reactions r JOIN messages m"
            " ON m.id = r.message_id WHERE m.source_ts = '1700000000.000002';")
        self.assertEqual(stored, ['back\\slash"quote'])
        self.psql("DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname ="
                  " 'slacklogger_trial_web') THEN CREATE ROLE slacklogger_trial_web; END IF; END $$;")
        grant = (ROOT / "scripts/ops/owner-grants/reactions_web_grant.sql").read_text(encoding="utf-8")
        self.psql(grant, "-v", "apply=1")
        self.assertEqual(self.psql(
            "SELECT has_table_privilege('slacklogger_trial_web', 'message_reactions', 'SELECT');"), ["t"])


if __name__ == "__main__":
    unittest.main()
