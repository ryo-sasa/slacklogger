"""make_link_list.py with synthetic records."""

import contextlib
import importlib.util
import io
import json
from pathlib import Path
import stat
import tempfile
import unittest

PATH = Path(__file__).resolve().parents[1] / "encrypted" / "make_link_list.py"
SPEC = importlib.util.spec_from_file_location("make_link_list", PATH)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


def lines(*values):
    return "".join(json.dumps(value) + "\n" for value in values)


def stored(file_id, origin, digest="a" * 64, size=3):
    return {"type": "object", "slack_file_id": file_id, "origin": origin,
            "content_sha256": digest, "content_bytes": size}


def record(file_id, digest, name, result="ok"):
    return {"file_id": file_id, "result": result, "sha256": digest,
            "original_name": name, "declared_mime": "text/plain"}


class LinkListTests(unittest.TestCase):
    def setUp(self):
        self.directory = tempfile.TemporaryDirectory()
        self.addCleanup(self.directory.cleanup)
        self.source = Path(self.directory.name)
        (self.source / "input").mkdir()
        self.import_list = self.source / "import.jsonl"
        self.out = self.source / "link.jsonl"

    def write(self, objects, manifest, skipped, current=1):
        self.import_list.write_text(lines(
            {"schema": "slacklogger-attachment-import/1", "ok_file_ids": current}, *objects))
        (self.source / "manifest.jsonl").write_text(lines(*manifest))
        (self.source / "input" / "worklist.skipped.jsonl").write_text(lines(*skipped))

    def run_tool(self):
        stdout, stderr = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(stdout), contextlib.redirect_stderr(stderr):
            code = MODULE.main(["--import-list", str(self.import_list),
                                "--source", str(self.source), "--out", str(self.out)])
        return code, stdout.getvalue(), stderr.getvalue()

    def test_names_come_from_the_record_of_the_stored_bytes(self):
        self.write(
            [stored("FSAVED", "fetched", "b" * 64, 7), stored("FSAVED", "superseded"),
             stored("FQUARANTINE", "quarantine")],
            [record("FSAVED", "a" * 64, "synthetic-old.txt"),
             record("FSAVED", "b" * 64, "synthetic-new.txt"),
             record("FSAVED", "a" * 64, "synthetic-later.txt", "failed")],
            [{"file_id": "FHIDDEN", "reason": "hidden_no_url"},
             {"file_id": "FHIDDEN", "reason": "hidden_no_url"},
             {"file_id": "FSAVED", "reason": "hidden_no_url"},
             {"file_id": "FQUARANTINE", "reason": "hidden_no_url"},
             {"file_id": "FDELETED", "reason": "tombstone"}])
        code, output, _ = self.run_tool()
        self.assertEqual(code, 0)
        self.assertEqual(output, "link-list: files=1 free_plan_hidden=1 quarantined=1 result=pass\n")
        self.assertEqual(stat.S_IMODE(self.out.stat().st_mode), 0o600)
        self.assertEqual([json.loads(line) for line in self.out.read_text().splitlines()], [
            {"schema": "slacklogger-attachment-link/1", "files": 1, "labels": 2},
            {"type": "file", "slack_file_id": "FSAVED", "name": "synthetic-new.txt",
             "mime_type": "text/plain", "size_bytes": 7},
            {"type": "label", "slack_file_id": "FHIDDEN", "availability": "free_plan_hidden"},
            {"type": "label", "slack_file_id": "FQUARANTINE", "availability": "quarantined"},
        ])

    def test_a_stored_version_without_its_record_stops_the_list(self):
        self.write([stored("FSAVED", "fetched", "b" * 64)],
                   [record("FSAVED", "a" * 64, "synthetic.txt")], [])
        code, output, error = self.run_tool()
        self.assertEqual((code, output, error), (1, "", "link-list: error=record_missing\n"))
        self.assertFalse(self.out.exists())

    def test_an_existing_output_is_not_replaced(self):
        self.write([stored("FSAVED", "fetched")], [record("FSAVED", "a" * 64, "s.txt")], [])
        self.out.write_text("kept")
        code, _, error = self.run_tool()
        self.assertEqual((code, error), (2, "link-list: error=output_exists\n"))
        self.assertEqual(self.out.read_text(), "kept")


if __name__ == "__main__":
    unittest.main()
