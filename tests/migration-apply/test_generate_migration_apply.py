"""Offline tests for scripts/generate_migration_apply.py."""

import contextlib
import hashlib
import importlib.util
import io
from pathlib import Path
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "generate_migration_apply", ROOT / "scripts" / "generate_migration_apply.py"
)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)

MIGRATION = ROOT / "migrations" / "0024_attachment_storage.sql"


class GenerateMigrationApplyTest(unittest.TestCase):
    def test_records_the_sqlx_checksum_and_rolls_back_by_default(self):
        text = MODULE.render(MIGRATION)
        checksum = hashlib.sha384(MIGRATION.read_bytes()).hexdigest()
        self.assertIn(
            f"VALUES (24, 'attachment storage', true, '\\x{checksum}'::bytea, 0);", text
        )
        self.assertIn("IS DISTINCT FROM 23", text)
        self.assertIn("SET LOCAL lock_timeout = '5s';", text)
        self.assertIn("a.amname IS DISTINCT FROM 'tde_heap'", text)
        self.assertIn(MIGRATION.read_text().rstrip(), text)
        tail = text[text.index("\\if :{?apply}"):]
        self.assertLess(tail.index("COMMIT;"), tail.index("\\else"))
        self.assertLess(tail.index("\\else"), tail.index("ROLLBACK;"))
        self.assertEqual(text.count("\nBEGIN;\n"), 1)
        self.assertEqual(text.count("\nCOMMIT;\n"), 1)

    def test_refuses_names_and_bodies_it_cannot_wrap(self):
        with tempfile.TemporaryDirectory() as directory:
            for name, body, code in [
                ("notes.sql", "SELECT 1;\n", "migration_name_invalid"),
                ("0024_x.sql", "SELECT 1;\nCOMMIT;\n", "migration_controls_transaction"),
                ("0024_y.sql", "\\i other.sql\n", "migration_controls_transaction"),
            ]:
                path = Path(directory) / name
                path.write_text(body)
                with self.assertRaisesRegex(MODULE.GenerateError, code):
                    MODULE.render(path)
        with self.assertRaisesRegex(MODULE.GenerateError, "access_method_invalid"):
            MODULE.render(MIGRATION, "x'; --")

    def test_never_overwrites_an_existing_output(self):
        with tempfile.TemporaryDirectory() as directory:
            output = Path(directory) / "apply.sql"
            arguments = [str(MIGRATION), "--output", str(output)]
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(MODULE.main(arguments), 0)
            first = output.read_bytes()
            with contextlib.redirect_stderr(io.StringIO()) as errors:
                self.assertEqual(MODULE.main(arguments), 2)
            self.assertEqual(errors.getvalue(), "error=output_exists\n")
            self.assertEqual(output.read_bytes(), first)


if __name__ == "__main__":
    unittest.main()
