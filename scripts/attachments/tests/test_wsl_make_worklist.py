"""wsl_make_worklist.py の対象の選び方と、DB の失敗の扱い。psql と Slack は偽物で、接続しない。"""

import contextlib
import importlib.util
import io
import json
import sys
import tempfile
import types
import unittest
from pathlib import Path
from unittest import mock

SCRIPT = Path(__file__).resolve().parents[1] / "code" / "wsl_make_worklist.py"
ROW = {"file_id": "FSYNTHETIC1", "name": "synthetic.bin", "mime": None, "size": 1, "kind": "public",
       "channel": "CSYNTHETIC", "ts": "1795000000.000000", "thread": None, "user": "USYNTHETIC", "month": "2026-11"}


def load():
    spec = importlib.util.spec_from_file_location("wsl_make_worklist_under_test", SCRIPT)
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class Response:
    status = 200

    def read(self):
        return json.dumps({"ok": True, "file": {"url_private_download": "https://invalid.example/f"}}).encode()


class Connection:
    def __init__(self, *args, **kwargs):
        pass

    def request(self, *args, **kwargs):
        pass

    def getresponse(self):
        return Response()


class WorklistTests(unittest.TestCase):
    def run_main(self, answers, saved=None):
        """answers は psql の呼び出し順の (終了コード, 標準出力)。saved は取得済みの一覧の中身。
        (終了の値, SQL の一覧, 出力の行) を返す。"""
        module, queries = load(), []

        def psql(command, **kwargs):
            queries.append(command[-1])
            code, out = answers[len(queries) - 1]
            return types.SimpleNamespace(returncode=code, stdout=out, stderr="RAW_SYNTHETIC_ERROR")

        with tempfile.TemporaryDirectory() as directory:
            token = Path(directory) / "token"
            token.write_text("synthetic")
            output = Path(directory) / "out.jsonl"
            module.env = lambda name: str(token) if name == "SLACKLOGGER_SLACK_TOKEN_FILE" else "synthetic"
            module.subprocess = types.SimpleNamespace(run=psql)
            module.http = types.SimpleNamespace(client=types.SimpleNamespace(HTTPSConnection=Connection))
            argv = ["make_worklist.py", "--since", "2026-08-01", "--out", str(output), "--pace", "0"]
            if saved is not None:
                (Path(directory) / "saved.ids").write_text(saved)
                argv += ["--skip-ids", str(Path(directory) / "saved.ids")]
            printed = io.StringIO()
            status = 0
            with mock.patch.object(sys, "argv", argv), contextlib.redirect_stdout(printed):
                try:
                    module.main()
                except SystemExit as stop:
                    status = stop.code
            rows = [json.loads(line) for line in output.read_text().splitlines()] if output.exists() else None
        self.assertNotIn("RAW_SYNTHETIC_ERROR", printed.getvalue() + str(status))
        return status, queries, rows

    def test_without_the_detached_table_only_the_links_are_read(self):
        status, queries, rows = self.run_main([(0, "f\n"), (0, json.dumps(ROW) + "\n")])
        self.assertEqual(status, 0)
        self.assertIn("FROM files f JOIN message_files mf ON", queries[1])
        self.assertNotIn("message_detached_files", queries[1])
        self.assertEqual([row["file_id"] for row in rows], ["FSYNTHETIC1"])

    def test_with_the_detached_table_the_removed_attachments_are_listed_too(self):
        status, queries, _ = self.run_main([(0, "t\n"), (0, "")])
        self.assertEqual(status, 0)
        self.assertIn("SELECT message_id, file_id FROM message_files UNION "
                      "SELECT message_id, file_id FROM message_detached_files", queries[1])
        self.assertIn("BEGIN READ ONLY;", queries[1])

    def test_a_saved_attachment_is_listed_again_only_when_its_size_differs(self):
        rows = [dict(ROW, file_id=file_id, size=size) for file_id, size in (
            ("FSAME", 5), ("FCHANGED", 6), ("FNOSIZE", None), ("FIDONLY", 6), ("FUNSAVED", 6))]
        answer = "".join(json.dumps(row) + "\n" for row in rows)
        # 大きさを書かない行は、大きさを見ずに飛ばす。make_refetch_list.py と、直す前の日次の取得の形。
        status, _, listed = self.run_main([(0, "f\n"), (0, answer)],
                                          saved="FSAME 5\nFCHANGED 5\nFNOSIZE 5\nFIDONLY\n")
        self.assertEqual(status, 0)
        self.assertEqual([(row["file_id"], row["declared_size"]) for row in listed],
                         [("FCHANGED", 6), ("FUNSAVED", 6)])

    def test_a_failed_query_is_not_an_empty_list(self):
        for answers in ([(2, "")], [(0, "t\n"), (1, "")], [(0, "f\n"), (1, "")]):
            with self.subTest(answers=answers):
                status, _, rows = self.run_main(answers)
                self.assertEqual((status, rows), ("db_query_failed", None))


if __name__ == "__main__":
    unittest.main()
