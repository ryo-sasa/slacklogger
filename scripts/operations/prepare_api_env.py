#!/usr/bin/env python3
"""Build the minimal private environment consumed by the D0 API unit.

This helper intentionally parses only a small, line-oriented ``KEY='value'``
format.  It never sources or executes the input file.  The source is the
owner's broader development environment; the output contains only settings
needed by ``slacklogger-api-dev.service``.
"""

from __future__ import annotations

import argparse
import os
from pathlib import Path
import pwd
import re
import stat
import sys
import tempfile
from typing import Mapping


DEFAULT_SOURCE = Path("/srv/slacklogger/dev/config/development.env")
DEFAULT_DESTINATION = Path("/srv/slacklogger/dev/config/api.env")
API_KEYS = (
    "DATABASE_URL",
    "CURSOR_SIGNING_KEY",
    "SLACKLOGGER_MODE",
    "SLACKLOGGER_OBJECT_ROOT",
    "SLACKLOGGER_OBJECT_IDENTITY_FILE",
)
API_KEY_SET = frozenset(API_KEYS)
KEY_PATTERN = re.compile(r"^[A-Z][A-Z0-9_]*$")
MAX_SOURCE_BYTES = 64 * 1024


class PrepareError(Exception):
    """An error represented only by a stable, non-sensitive code."""

    def __init__(self, code: str):
        super().__init__(code)
        self.code = code


def parse_env_text(text: str) -> dict[str, str]:
    """Parse the restricted private ``.env`` syntax without shell semantics.

    Input values use single quotes as delimiters, with backslashes preserved
    literally.  This is intentionally narrower than shell parsing: an inner
    single quote is rejected instead of being interpreted as an escape.
    """

    if "\x00" in text or len(text.encode("utf-8")) > MAX_SOURCE_BYTES:
        raise PrepareError("invalid_source")
    values: dict[str, str] = {}
    for raw_line in text.splitlines():
        line = raw_line[:-1] if raw_line.endswith("\r") else raw_line
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        match = re.fullmatch(r"([A-Z][A-Z0-9_]*)='(.*)'", stripped)
        if match is None:
            raise PrepareError("invalid_syntax")
        key, encoded_value = match.groups()
        if not KEY_PATTERN.fullmatch(key):
            raise PrepareError("invalid_key")
        if key in values:
            raise PrepareError("duplicate_key")
        values[key] = decode_value(encoded_value)
    return values


def decode_value(encoded: str) -> str:
    """Validate a single-quoted source value while preserving backslashes."""

    if "'" in encoded:
        raise PrepareError("invalid_quote")
    if any(ord(character) < 0x20 for character in encoded):
        raise PrepareError("invalid_value")
    return encoded


def encode_value(value: str) -> str:
    if "\x00" in value or any(ord(character) < 0x20 for character in value):
        raise PrepareError("invalid_value")
    # systemd EnvironmentFile treats single-quoted contents literally.  Emit
    # double-quoted values, whose documented escapes preserve backslashes and
    # embedded double quotes.
    return value.replace("\\", "\\\\").replace('"', '\\"')


def select_api_values(values: Mapping[str, str]) -> dict[str, str]:
    """Validate API settings and return the strict output whitelist."""

    selected = {key: values[key] for key in API_KEYS if key in values}
    for key in ("DATABASE_URL", "CURSOR_SIGNING_KEY", "SLACKLOGGER_MODE"):
        if not selected.get(key):
            raise PrepareError("required_api_setting_missing")
    if selected["SLACKLOGGER_MODE"] != "d0":
        raise PrepareError("invalid_mode")

    root = selected.get("SLACKLOGGER_OBJECT_ROOT")
    identity = selected.get("SLACKLOGGER_OBJECT_IDENTITY_FILE")
    if (root is None) != (identity is None):
        raise PrepareError("object_settings_must_be_set_together")
    for value in (root, identity):
        if value is not None and not Path(value).is_absolute():
            raise PrepareError("object_path_must_be_absolute")
    return selected


def parse_source(path: Path) -> dict[str, str]:
    try:
        metadata = path.lstat()
        if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
            raise PrepareError("source_not_private")
        if stat.S_IMODE(metadata.st_mode) != 0o600:
            raise PrepareError("source_not_private")
        if metadata.st_size > MAX_SOURCE_BYTES:
            raise PrepareError("invalid_source")
        with path.open("rb") as source:
            raw = source.read(MAX_SOURCE_BYTES + 1)
        if len(raw) > MAX_SOURCE_BYTES:
            raise PrepareError("invalid_source")
    except PrepareError:
        raise
    except (OSError, UnicodeError):
        raise PrepareError("source_unavailable") from None
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError:
        raise PrepareError("invalid_source") from None
    return parse_env_text(text)


def serialize_env(values: Mapping[str, str]) -> bytes:
    lines = []
    for key in API_KEYS:
        if key in values:
            lines.append(f'{key}="{encode_value(values[key])}"')
    return ("\n".join(lines) + "\n").encode("utf-8")


def _slackdev_ids() -> tuple[int, int]:
    try:
        identity = pwd.getpwnam("slackdev")
    except KeyError:
        raise PrepareError("slackdev_owner_missing") from None
    return identity.pw_uid, identity.pw_gid


def validate_source_owner(path: Path, uid: int, gid: int) -> None:
    try:
        metadata = path.lstat()
    except OSError:
        raise PrepareError("source_unavailable") from None
    if (
        stat.S_ISLNK(metadata.st_mode)
        or not stat.S_ISREG(metadata.st_mode)
        or stat.S_IMODE(metadata.st_mode) != 0o600
        or metadata.st_uid != uid
        or metadata.st_gid != gid
    ):
        raise PrepareError("source_not_private")


def write_api_env(path: Path, content: bytes, uid: int, gid: int) -> None:
    """Atomically replace an API env file with mode 0600 and slackdev owner."""

    if not path.is_absolute():
        raise PrepareError("destination_must_be_absolute")
    parent = path.parent
    try:
        parent_metadata = parent.lstat()
        if (
            stat.S_ISLNK(parent_metadata.st_mode)
            or not stat.S_ISDIR(parent_metadata.st_mode)
            or stat.S_IMODE(parent_metadata.st_mode) != 0o700
            or parent_metadata.st_uid != uid
        ):
            raise PrepareError("destination_parent_invalid")
        descriptor: int | None = None
        temporary: Path | None = None
        try:
            descriptor, temporary_name = tempfile.mkstemp(
                prefix=f".{path.name}.", suffix=".tmp", dir=parent
            )
            temporary = Path(temporary_name)
            os.fchmod(descriptor, 0o600)
            os.fchown(descriptor, uid, gid)
            with os.fdopen(descriptor, "wb", closefd=True) as output:
                descriptor = None
                output.write(content)
                output.flush()
                os.fsync(output.fileno())
            os.replace(temporary, path)
            os.chmod(path, 0o600, follow_symlinks=False)
            os.chown(path, uid, gid, follow_symlinks=False)
            directory_fd = os.open(parent, os.O_RDONLY | getattr(os, "O_DIRECTORY", 0))
            try:
                os.fsync(directory_fd)
            finally:
                os.close(directory_fd)
        except PrepareError:
            raise
        except (OSError, ValueError):
            raise PrepareError("destination_write_failed") from None
        finally:
            if descriptor is not None:
                try:
                    os.close(descriptor)
                except OSError:
                    pass
            if temporary is not None:
                try:
                    temporary.unlink()
                except OSError:
                    pass
    except PrepareError:
        raise
    except (OSError, ValueError):
        raise PrepareError("destination_write_failed") from None


def prepare(source: Path, destination: Path) -> None:
    try:
        if source.resolve(strict=False) == destination.resolve(strict=False):
            raise PrepareError("source_destination_same")
    except PrepareError:
        raise
    except (OSError, RuntimeError):
        raise PrepareError("destination_invalid") from None
    uid, gid = _slackdev_ids()
    validate_source_owner(source, uid, gid)
    values = select_api_values(parse_source(source))
    write_api_env(destination, serialize_env(values), uid, gid)


def parse_args() -> argparse.Namespace:
    parser = argparse.ArgumentParser(description="Prepare the private D0 API environment.")
    parser.add_argument("--source", type=Path, default=DEFAULT_SOURCE)
    parser.add_argument("--destination", type=Path, default=DEFAULT_DESTINATION)
    return parser.parse_args()


def main() -> int:
    if os.geteuid() != 0:
        print("prepare_api_env: root_required", file=sys.stderr)
        return 1
    arguments = parse_args()
    try:
        prepare(arguments.source, arguments.destination)
    except PrepareError as error:
        print(f"prepare_api_env: {error.code}", file=sys.stderr)
        return 1
    print("Prepared private API environment.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
