#!/usr/bin/env python3
"""Offline tests for the restricted API environment projection."""

from __future__ import annotations

import importlib.util
import os
from pathlib import Path
import tempfile
import unittest


MODULE_PATH = Path(__file__).with_name("prepare_api_env.py")
SPEC = importlib.util.spec_from_file_location("prepare_api_env", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class PrepareApiEnvTests(unittest.TestCase):
    def test_whitelist_excludes_owner_test_urls_and_other_values(self) -> None:
        values = MODULE.parse_env_text(
            "\n".join(
                [
                    "DATABASE_URL='postgresql://app:app-secret@127.0.0.1/db'",
                    "MIGRATION_DATABASE_URL='postgresql://owner:owner-secret@127.0.0.1/db'",
                    "TEST_DATABASE_URL='postgresql://owner:test-secret@127.0.0.1/test'",
                    "TEST_APP_DATABASE_URL='postgresql://app:test-app-secret@127.0.0.1/test'",
                    "CURSOR_SIGNING_KEY='" + "ab" * 32 + "'",
                    "SLACKLOGGER_MODE='d0'",
                ]
            )
        )
        projected = MODULE.select_api_values(values)
        output = MODULE.serialize_env(projected).decode("utf-8")
        self.assertEqual(
            set(projected), {"DATABASE_URL", "CURSOR_SIGNING_KEY", "SLACKLOGGER_MODE"}
        )
        self.assertNotIn("MIGRATION_DATABASE_URL", output)
        self.assertNotIn("TEST_DATABASE_URL", output)
        self.assertNotIn("owner-secret", output)
        self.assertNotIn("test-secret", output)

    def test_serializer_emits_systemd_double_quoted_escaping(self) -> None:
        values = {
            "DATABASE_URL": "postgresql://app:a'b\\path@127.0.0.1/db",
            "CURSOR_SIGNING_KEY": "ab" * 32,
            "SLACKLOGGER_MODE": "d0",
            "SLACKLOGGER_OBJECT_ROOT": "/srv/slacklogger/dev/object root",
            "SLACKLOGGER_OBJECT_IDENTITY_FILE": "/srv/slacklogger/dev/object root/key",
        }
        values["DATABASE_URL"] += '"quoted"'
        encoded = MODULE.serialize_env(values).decode("utf-8")
        self.assertIn(
            'DATABASE_URL="postgresql://app:a\'b\\\\path@127.0.0.1/db\\"quoted\\""',
            encoded,
        )
        self.assertIn('SLACKLOGGER_MODE="d0"', encoded)
        self.assertNotIn("DATABASE_URL='", encoded)

    def test_input_backslashes_are_literal_and_inner_single_quotes_are_rejected(self) -> None:
        parsed = MODULE.parse_env_text(
            "DATABASE_URL='postgresql://app:a\\path@127.0.0.1/db'\n"
        )
        self.assertEqual(parsed["DATABASE_URL"], "postgresql://app:a\\path@127.0.0.1/db")
        with self.assertRaises(MODULE.PrepareError) as context:
            MODULE.parse_env_text("DATABASE_URL='postgresql://app:a\\'b@127.0.0.1/db'\n")
        self.assertEqual(context.exception.code, "invalid_quote")

    def test_partial_object_settings_are_rejected_without_redacting_values(self) -> None:
        values = {
            "DATABASE_URL": "postgresql://app:super-secret@127.0.0.1/db",
            "CURSOR_SIGNING_KEY": "cd" * 32,
            "SLACKLOGGER_MODE": "d0",
            "SLACKLOGGER_OBJECT_ROOT": "/srv/private/object-root",
        }
        with self.assertRaises(MODULE.PrepareError) as context:
            MODULE.select_api_values(values)
        self.assertEqual(context.exception.code, "object_settings_must_be_set_together")
        self.assertNotIn("super-secret", str(context.exception))
        self.assertNotIn("/srv/private", str(context.exception))

        values["SLACKLOGGER_OBJECT_IDENTITY_FILE"] = "/srv/private/object-key"
        values["SLACKLOGGER_OBJECT_ROOT"] = "relative/object-root"
        with self.assertRaises(MODULE.PrepareError) as context:
            MODULE.select_api_values(values)
        self.assertEqual(context.exception.code, "object_path_must_be_absolute")
        self.assertNotIn("relative/object-root", str(context.exception))

    def test_shell_expression_is_rejected_without_echoing_secret_text(self) -> None:
        with self.assertRaises(MODULE.PrepareError) as context:
            MODULE.parse_env_text("DATABASE_URL=$(cat /tmp/secret-value)\n")
        self.assertEqual(context.exception.code, "invalid_syntax")
        self.assertNotIn("secret-value", str(context.exception))

    def test_prepare_rejects_same_resolved_source_and_destination(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            source = Path(temporary) / "development.env"
            source.write_text("DATABASE_URL='synthetic'\n", encoding="utf-8")
            source.chmod(0o600)
            destination = Path(temporary) / "api.env"
            destination.symlink_to(source)
            with self.assertRaises(MODULE.PrepareError) as context:
                MODULE.prepare(source, destination)
            self.assertEqual(context.exception.code, "source_destination_same")
            self.assertEqual(source.read_text(encoding="utf-8"), "DATABASE_URL='synthetic'\n")
            self.assertNotIn(str(source), str(context.exception))

    def test_write_requires_private_owned_parent_and_keeps_static_errors(self) -> None:
        with tempfile.TemporaryDirectory() as temporary:
            parent = Path(temporary) / "api-config"
            parent.mkdir()
            destination = parent / "api.env"
            content = b'SLACKLOGGER_MODE="d0"\n'

            parent.chmod(0o755)
            with self.assertRaises(MODULE.PrepareError) as context:
                MODULE.write_api_env(destination, content, os.getuid(), os.getgid())
            self.assertEqual(context.exception.code, "destination_parent_invalid")
            self.assertNotIn(str(parent), str(context.exception))

            parent.chmod(0o700)
            with self.assertRaises(MODULE.PrepareError) as context:
                MODULE.write_api_env(destination, content, os.getuid() + 1, os.getgid())
            self.assertEqual(context.exception.code, "destination_parent_invalid")
            self.assertNotIn(str(parent), str(context.exception))

            MODULE.write_api_env(destination, content, os.getuid(), os.getgid())
            self.assertEqual(destination.read_bytes(), content)
            self.assertEqual(destination.stat().st_mode & 0o777, 0o600)
            self.assertEqual(destination.stat().st_uid, os.getuid())


if __name__ == "__main__":
    unittest.main()
