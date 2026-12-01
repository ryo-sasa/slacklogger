"""Age-encrypted, bounded attachment-object bundles for D0 recovery.

The tar inventory and all DB-derived object metadata are streamed through the
standard age CLI. No plaintext bundle or decrypted object is written to disk.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import selectors
import stat
import subprocess
import tarfile
import tempfile
import threading
import time
import uuid
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, BinaryIO


BUNDLE_SCHEMA = "slacklogger-object-bundle-v1"
SNAPSHOT_SCHEMA = "slacklogger-object-snapshot-v1"
MAX_OBJECTS = 10_000
MAX_SNAPSHOT_ROWS = 100_000
MAX_SNAPSHOT_BYTES = 64 * 1024 * 1024
MAX_BUNDLE_MANIFEST_BYTES = 64 * 1024 * 1024
MAX_OBJECT_CIPHERTEXT_BYTES = 2 * 1024 * 1024
MAX_OBJECT_PLAINTEXT_BYTES = 1024 * 1024
MAX_TOTAL_OBJECT_CIPHERTEXT_BYTES = 256 * 1024 * 1024
MAX_BUNDLE_BYTES = 384 * 1024 * 1024
COPY_CHUNK_BYTES = 64 * 1024
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")


class BundleError(Exception):
    """A static, non-sensitive object-bundle failure."""

    def __init__(self, code: str) -> None:
        super().__init__(code)
        self.code = code


def _fail(code: str) -> BundleError:
    return BundleError(code)


@dataclass(frozen=True)
class BundleResult:
    size: int
    sha256: str
    snapshot_sha256: str
    inventory_sha256: str
    identity: tuple[int, int]


@dataclass
class StagedBundle:
    root: Path
    repository: Path
    stage_path: Path
    snapshot: dict[str, Any]
    object_count: int
    created_files: dict[Path, tuple[int, int]] = field(default_factory=dict)
    created_dirs: dict[Path, tuple[int, int]] = field(default_factory=dict)
    published_files: dict[Path, tuple[int, int]] = field(default_factory=dict)
    published_dirs: dict[Path, tuple[int, int]] = field(default_factory=dict)


def _identity(path: Path) -> tuple[int, int] | None:
    try:
        info = path.lstat()
    except OSError:
        return None
    if stat.S_ISLNK(info.st_mode):
        return None
    return info.st_dev, info.st_ino


def _remove_owned_file(path: Path, identity: tuple[int, int]) -> None:
    try:
        info = path.lstat()
        if (
            stat.S_ISREG(info.st_mode)
            and not stat.S_ISLNK(info.st_mode)
            and (info.st_dev, info.st_ino) == identity
        ):
            path.unlink()
    except OSError:
        pass


def _remove_owned_dir(path: Path, identity: tuple[int, int]) -> None:
    try:
        info = path.lstat()
        if (
            stat.S_ISDIR(info.st_mode)
            and not stat.S_ISLNK(info.st_mode)
            and (info.st_dev, info.st_ino) == identity
        ):
            path.rmdir()
    except OSError:
        pass


def cleanup_stage(stage: StagedBundle) -> None:
    """Remove only files and directories created by this staging operation."""

    for path, identity in reversed(list(stage.published_files.items())):
        _remove_owned_file(path, identity)
    for path, identity in reversed(list(stage.published_dirs.items())):
        _remove_owned_dir(path, identity)
    for path, identity in reversed(list(stage.created_files.items())):
        _remove_owned_file(path, identity)
    for path, identity in reversed(list(stage.created_dirs.items())):
        _remove_owned_dir(path, identity)


def _canonical_uuid(value: Any) -> str:
    if not isinstance(value, str):
        raise _fail("object_snapshot_invalid")
    try:
        parsed = uuid.UUID(value)
    except (ValueError, AttributeError) as exc:
        raise _fail("object_snapshot_invalid") from exc
    canonical = str(parsed)
    if value != canonical:
        raise _fail("object_snapshot_invalid")
    return canonical


def _rows(value: Any, keys: tuple[str, ...]) -> list[dict[str, Any]]:
    if not isinstance(value, list) or len(value) > MAX_SNAPSHOT_ROWS:
        raise _fail("object_snapshot_invalid")
    output: list[dict[str, Any]] = []
    for row in value:
        if not isinstance(row, dict) or set(row) != set(keys):
            raise _fail("object_snapshot_invalid")
        output.append({key: row[key] for key in keys})
    return output


def validate_snapshot(value: Any) -> dict[str, Any]:
    """Validate and deterministically normalize the database object snapshot."""

    if not isinstance(value, dict) or set(value) != {
        "schema",
        "files",
        "allocations",
        "retirements",
        "registry",
    }:
        raise _fail("object_snapshot_invalid")
    if value.get("schema") != SNAPSHOT_SCHEMA:
        raise _fail("object_snapshot_invalid")

    files = _rows(
        value["files"],
        ("file_id", "workspace_id", "object_ref", "size_bytes", "checksum_sha256"),
    )
    allocations = _rows(
        value["allocations"], ("workspace_id", "object_ref", "owner_file_id")
    )
    retirements = _rows(
        value["retirements"],
        ("id", "file_id", "workspace_id", "object_ref", "state"),
    )
    registry = _rows(value["registry"], ("workspace_id", "object_ref"))
    if len(files) > MAX_OBJECTS:
        raise _fail("object_snapshot_too_large")

    seen_files: set[tuple[str, str]] = set()
    normalized_files: list[dict[str, Any]] = []
    for row in files:
        file_id = _canonical_uuid(row["file_id"])
        workspace_id = _canonical_uuid(row["workspace_id"])
        object_ref = _canonical_uuid(row["object_ref"])
        size = row["size_bytes"]
        checksum = row["checksum_sha256"]
        if (
            isinstance(size, bool)
            or not isinstance(size, int)
            or size < 0
            or size > MAX_OBJECT_PLAINTEXT_BYTES
            or not isinstance(checksum, str)
            or not SHA256_RE.fullmatch(checksum)
        ):
            raise _fail("object_snapshot_invalid")
        pair = (workspace_id, object_ref)
        if pair in seen_files:
            raise _fail("object_snapshot_invalid")
        seen_files.add(pair)
        normalized_files.append(
            {
                "file_id": file_id,
                "workspace_id": workspace_id,
                "object_ref": object_ref,
                "size_bytes": size,
                "checksum_sha256": checksum,
            }
        )

    normalized_allocations: list[dict[str, Any]] = []
    allocation_owners: dict[tuple[str, str], str] = {}
    for row in allocations:
        workspace_id = _canonical_uuid(row["workspace_id"])
        object_ref = _canonical_uuid(row["object_ref"])
        owner_file_id = _canonical_uuid(row["owner_file_id"])
        pair = (workspace_id, object_ref)
        if pair in allocation_owners:
            raise _fail("object_snapshot_invalid")
        allocation_owners[pair] = owner_file_id
        normalized_allocations.append(
            {
                "workspace_id": workspace_id,
                "object_ref": object_ref,
                "owner_file_id": owner_file_id,
            }
        )

    normalized_retirements: list[dict[str, Any]] = []
    retirement_ids: set[str] = set()
    retirement_pairs: set[tuple[str, str]] = set()
    for row in retirements:
        retirement_id = _canonical_uuid(row["id"])
        file_id = _canonical_uuid(row["file_id"])
        workspace_id = _canonical_uuid(row["workspace_id"])
        object_ref = _canonical_uuid(row["object_ref"])
        state = row["state"]
        pair = (workspace_id, object_ref)
        if (
            retirement_id in retirement_ids
            or pair in retirement_pairs
            or state != "pending"
            or allocation_owners.get(pair) != file_id
        ):
            raise _fail("object_snapshot_invalid")
        retirement_ids.add(retirement_id)
        retirement_pairs.add(pair)
        normalized_retirements.append(
            {
                "id": retirement_id,
                "file_id": file_id,
                "workspace_id": workspace_id,
                "object_ref": object_ref,
                "state": state,
            }
        )

    normalized_registry: list[dict[str, Any]] = []
    registry_pairs: set[tuple[str, str]] = set()
    for row in registry:
        workspace_id = _canonical_uuid(row["workspace_id"])
        object_ref = _canonical_uuid(row["object_ref"])
        pair = (workspace_id, object_ref)
        if pair in registry_pairs or pair not in allocation_owners:
            raise _fail("object_snapshot_invalid")
        registry_pairs.add(pair)
        normalized_registry.append(
            {"workspace_id": workspace_id, "object_ref": object_ref}
        )

    for row in normalized_files:
        pair = (row["workspace_id"], row["object_ref"])
        if (
            allocation_owners.get(pair) != row["file_id"]
            or pair in registry_pairs
            or pair in retirement_pairs
        ):
            raise _fail("object_snapshot_invalid")
    if any(
        (row["workspace_id"], row["object_ref"]) not in registry_pairs
        for row in normalized_retirements
    ):
        raise _fail("object_snapshot_invalid")

    normalized_allocations.sort(key=lambda row: (row["workspace_id"], row["object_ref"]))
    normalized_files.sort(key=lambda row: (row["workspace_id"], row["object_ref"]))
    normalized_retirements.sort(key=lambda row: (row["workspace_id"], row["object_ref"], row["id"]))
    normalized_registry.sort(key=lambda row: (row["workspace_id"], row["object_ref"]))
    normalized = {
        "schema": SNAPSHOT_SCHEMA,
        "files": normalized_files,
        "allocations": normalized_allocations,
        "retirements": normalized_retirements,
        "registry": normalized_registry,
    }
    encoded = canonical_json(normalized)
    if len(encoded) > MAX_SNAPSHOT_BYTES:
        raise _fail("object_snapshot_too_large")
    return normalized


def canonical_json(value: Any) -> bytes:
    return json.dumps(
        value, ensure_ascii=True, sort_keys=True, separators=(",", ":")
    ).encode("ascii")


def snapshot_sha256(snapshot: dict[str, Any]) -> str:
    return hashlib.sha256(canonical_json(validate_snapshot(snapshot))).hexdigest()


def validate_root(root: Path, repository: Path, *, require_empty: bool = False) -> Path:
    if not root.is_absolute() or any(part in (".", "..") for part in root.parts):
        raise _fail("object_root_invalid")
    try:
        resolved = root.resolve(strict=True)
        resolved.relative_to(repository.resolve(strict=True))
    except ValueError:
        pass
    except (OSError, RuntimeError) as exc:
        raise _fail("object_root_invalid") from exc
    else:
        raise _fail("object_root_invalid")
    try:
        metadata = root.lstat()
    except OSError as exc:
        raise _fail("object_root_invalid") from exc
    if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISDIR(metadata.st_mode):
        raise _fail("object_root_invalid")
    if os.name == "posix" and stat.S_IMODE(metadata.st_mode) != 0o700:
        raise _fail("object_root_permissions")
    if require_empty:
        try:
            with os.scandir(root) as entries:
                if next(entries, None) is not None:
                    raise _fail("object_restore_target_not_empty")
        except BundleError:
            raise
        except OSError as exc:
            raise _fail("object_root_invalid") from exc
    return root


def _open_regular(path: Path, *, expected_identity: tuple[int, int] | None = None) -> tuple[BinaryIO, os.stat_result]:
    try:
        metadata = path.lstat()
    except OSError as exc:
        raise _fail("object_file_unavailable") from exc
    if stat.S_ISLNK(metadata.st_mode) or not stat.S_ISREG(metadata.st_mode):
        raise _fail("object_file_invalid")
    if os.name == "posix" and stat.S_IMODE(metadata.st_mode) & 0o077:
        raise _fail("object_file_permissions")
    if expected_identity is not None and (metadata.st_dev, metadata.st_ino) != expected_identity:
        raise _fail("object_file_changed")
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0)
    try:
        descriptor = os.open(path, flags)
        opened = os.fstat(descriptor)
        if (
            not stat.S_ISREG(opened.st_mode)
            or (opened.st_dev, opened.st_ino) != (metadata.st_dev, metadata.st_ino)
            or (expected_identity is not None and (opened.st_dev, opened.st_ino) != expected_identity)
        ):
            os.close(descriptor)
            raise _fail("object_file_changed")
        return os.fdopen(descriptor, "rb"), opened
    except BundleError:
        raise
    except OSError as exc:
        raise _fail("object_file_unavailable") from exc


def _hash_source(path: Path) -> tuple[int, str, tuple[int, int]]:
    stream, metadata = _open_regular(path)
    identity = (metadata.st_dev, metadata.st_ino)
    if metadata.st_size <= 0 or metadata.st_size > MAX_OBJECT_CIPHERTEXT_BYTES:
        stream.close()
        raise _fail("object_file_size_invalid")
    digest = hashlib.sha256()
    size = 0
    try:
        with stream:
            while True:
                chunk = stream.read(COPY_CHUNK_BYTES)
                if not chunk:
                    break
                size += len(chunk)
                if size > MAX_OBJECT_CIPHERTEXT_BYTES:
                    raise _fail("object_file_size_invalid")
                digest.update(chunk)
    except BundleError:
        raise
    except OSError as exc:
        raise _fail("object_file_unavailable") from exc
    if size != metadata.st_size:
        raise _fail("object_file_changed")
    return size, digest.hexdigest(), identity


def _tar_info(name: str, size: int) -> tarfile.TarInfo:
    info = tarfile.TarInfo(name)
    info.size = size
    info.mode = 0o600
    info.mtime = 0
    info.uid = 0
    info.gid = 0
    info.uname = ""
    info.gname = ""
    info.type = tarfile.REGTYPE
    return info


def _write_tar_bytes(archive: tarfile.TarFile, name: str, data: bytes) -> None:
    import io

    archive.addfile(_tar_info(name, len(data)), io.BytesIO(data))


class _VerifyingReader:
    def __init__(self, stream: BinaryIO, expected_size: int, expected_sha256: str) -> None:
        self.stream = stream
        self.expected_size = expected_size
        self.expected_sha256 = expected_sha256
        self.size = 0
        self.digest = hashlib.sha256()

    def read(self, amount: int = -1) -> bytes:
        remaining = self.expected_size - self.size
        if remaining <= 0:
            return b""
        chunk = self.stream.read(min(amount if amount >= 0 else COPY_CHUNK_BYTES, remaining))
        self.size += len(chunk)
        self.digest.update(chunk)
        return chunk

    def verify(self) -> None:
        if self.size != self.expected_size or self.digest.hexdigest() != self.expected_sha256:
            raise _fail("object_file_changed")


def build_bundle(
    partial_path: Path,
    object_root: Path,
    raw_snapshot: Any,
    repository: Path,
    *,
    recipient: str,
    age_binary: str,
    timeout: int,
) -> BundleResult:
    """Stream a tar inventory and ciphertext objects through standard age."""

    snapshot = validate_snapshot(raw_snapshot)
    source_root = validate_root(object_root, repository)
    snapshot_hash = hashlib.sha256(canonical_json(snapshot)).hexdigest()
    descriptors: list[dict[str, Any]] = []
    source_info: dict[tuple[str, str], tuple[Path, int, str, tuple[int, int]]] = {}
    inventory: list[dict[str, Any]] = []
    total_ciphertext = 0
    for row in snapshot["files"]:
        workspace_id = row["workspace_id"]
        object_ref = row["object_ref"]
        source_path = source_root / workspace_id / f"{object_ref}.age"
        try:
            workspace_metadata = (source_root / workspace_id).lstat()
        except OSError as exc:
            raise _fail("object_file_unavailable") from exc
        if stat.S_ISLNK(workspace_metadata.st_mode) or not stat.S_ISDIR(workspace_metadata.st_mode):
            raise _fail("object_file_invalid")
        if os.name == "posix" and stat.S_IMODE(workspace_metadata.st_mode) != 0o700:
            raise _fail("object_file_permissions")
        encrypted_bytes, encrypted_sha, identity = _hash_source(source_path)
        total_ciphertext += encrypted_bytes
        if total_ciphertext > MAX_TOTAL_OBJECT_CIPHERTEXT_BYTES:
            raise _fail("object_bundle_too_large")
        descriptor = {
            "workspace_id": workspace_id,
            "object_ref": object_ref,
            "file_id": row["file_id"],
            "plaintext_bytes": row["size_bytes"],
            "plaintext_sha256": row["checksum_sha256"],
            "encrypted_bytes": encrypted_bytes,
            "encrypted_sha256": encrypted_sha,
            "path": f"objects/{workspace_id}/{object_ref}.age",
        }
        descriptors.append(descriptor)
        inventory.append(
            {
                "workspace_id": workspace_id,
                "object_ref": object_ref,
                "encrypted_bytes": encrypted_bytes,
                "encrypted_sha256": encrypted_sha,
            }
        )
        source_info[(workspace_id, object_ref)] = (
            source_path,
            encrypted_bytes,
            encrypted_sha,
            identity,
        )

    bundle_manifest = {
        "schema": BUNDLE_SCHEMA,
        "snapshot": snapshot,
        "snapshot_sha256": snapshot_hash,
        "object_count": len(descriptors),
        "objects": descriptors,
    }
    manifest_bytes = json.dumps(
        bundle_manifest, ensure_ascii=True, sort_keys=True, indent=2
    ).encode("ascii") + b"\n"
    if len(manifest_bytes) > MAX_BUNDLE_MANIFEST_BYTES:
        raise _fail("object_bundle_too_large")

    inventory_hash = hashlib.sha256(canonical_json(inventory)).hexdigest()
    descriptor_fd: int | None = None
    created_identity: tuple[int, int] | None = None
    age: subprocess.Popen[bytes] | None = None
    writer: threading.Thread | None = None
    writer_errors: list[BaseException] = []
    try:
        descriptor_fd = os.open(
            partial_path,
            os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0),
            0o600,
        )
        metadata = os.fstat(descriptor_fd)
        created_identity = (metadata.st_dev, metadata.st_ino)
        age = subprocess.Popen(
            [age_binary, "--encrypt", "--recipient", recipient],
            stdin=subprocess.PIPE,
            stdout=descriptor_fd,
            stderr=subprocess.DEVNULL,
            env={"PATH": os.environ.get("PATH", ""), "LC_ALL": "C"},
        )
        os.close(descriptor_fd)
        descriptor_fd = None
        assert age.stdin is not None

        def write_tar_stream() -> None:
            try:
                with tarfile.open(fileobj=age.stdin, mode="w|") as archive:
                    _write_tar_bytes(archive, "manifest.json", manifest_bytes)
                    for descriptor in descriptors:
                        key = (descriptor["workspace_id"], descriptor["object_ref"])
                        path, size, digest, identity = source_info[key]
                        source, _metadata = _open_regular(path, expected_identity=identity)
                        try:
                            reader = _VerifyingReader(source, size, digest)
                            archive.addfile(_tar_info(descriptor["path"], size), reader)
                            reader.verify()
                        finally:
                            source.close()
            except BaseException as exc:
                writer_errors.append(exc)
            finally:
                try:
                    age.stdin.close()
                except OSError:
                    pass

        writer = threading.Thread(
            target=write_tar_stream, name="object-tar-age-pump", daemon=True
        )
        writer.start()
        try:
            age_code = age.wait(timeout=timeout)
        except subprocess.TimeoutExpired as exc:
            _terminate(age)
            writer.join(timeout=10)
            raise _fail("object_bundle_timeout") from exc
        writer.join(timeout=10)
        if writer.is_alive():
            _terminate(age)
            writer.join(timeout=10)
            raise _fail("object_bundle_timeout")
        if writer_errors:
            error = writer_errors[0]
            if isinstance(error, BundleError):
                raise error
            raise _fail("object_bundle_write_failed") from error
        if age_code != 0:
            raise _fail("object_bundle_write_failed")

        completed, completed_metadata = _open_regular(
            partial_path, expected_identity=created_identity
        )
        size = completed_metadata.st_size
        if size <= 0 or size > MAX_BUNDLE_BYTES:
            completed.close()
            raise _fail("object_bundle_too_large")
        digest = hashlib.sha256()
        actual_size = 0
        with completed as stream:
            os.fsync(stream.fileno())
            for chunk in iter(lambda: stream.read(COPY_CHUNK_BYTES), b""):
                actual_size += len(chunk)
                if actual_size > MAX_BUNDLE_BYTES:
                    raise _fail("object_bundle_too_large")
                digest.update(chunk)
        if actual_size != size:
            raise _fail("object_bundle_write_failed")
        return BundleResult(
            size,
            digest.hexdigest(),
            snapshot_hash,
            inventory_hash,
            created_identity,
        )
    except BundleError:
        if age is not None:
            _terminate(age)
        if writer is not None and writer.is_alive():
            writer.join(timeout=10)
        if descriptor_fd is not None:
            try:
                os.close(descriptor_fd)
            except OSError:
                pass
        if created_identity is not None:
            _remove_owned_file(partial_path, created_identity)
        raise
    except (OSError, tarfile.TarError, ValueError) as exc:
        if age is not None:
            _terminate(age)
        if writer is not None and writer.is_alive():
            writer.join(timeout=10)
        if descriptor_fd is not None:
            try:
                os.close(descriptor_fd)
            except OSError:
                pass
        if created_identity is not None:
            _remove_owned_file(partial_path, created_identity)
        raise _fail("object_bundle_write_failed") from exc


def verify_source_inventory(
    object_root: Path,
    raw_snapshot: Any,
    expected_inventory_sha256: str,
    repository: Path,
) -> None:
    """Require the source age-object inventory to remain byte-identical."""

    snapshot = validate_snapshot(raw_snapshot)
    source_root = validate_root(object_root, repository)
    inventory: list[dict[str, Any]] = []
    for row in snapshot["files"]:
        workspace_id = row["workspace_id"]
        object_ref = row["object_ref"]
        workspace_path = source_root / workspace_id
        try:
            workspace_metadata = workspace_path.lstat()
        except OSError as exc:
            raise _fail("object_inventory_changed") from exc
        if stat.S_ISLNK(workspace_metadata.st_mode) or not stat.S_ISDIR(workspace_metadata.st_mode):
            raise _fail("object_inventory_changed")
        if os.name == "posix" and stat.S_IMODE(workspace_metadata.st_mode) != 0o700:
            raise _fail("object_inventory_changed")
        try:
            size, digest, _identity = _hash_source(
                workspace_path / f"{object_ref}.age"
            )
        except BundleError as exc:
            raise _fail("object_inventory_changed") from exc
        inventory.append(
            {
                "workspace_id": workspace_id,
                "object_ref": object_ref,
                "encrypted_bytes": size,
                "encrypted_sha256": digest,
            }
        )
    actual = hashlib.sha256(canonical_json(inventory)).hexdigest()
    if actual != expected_inventory_sha256:
        raise _fail("object_inventory_changed")


def verify_bundle_file(path: Path, *, expected_size: int, expected_sha256: str) -> None:
    """Verify bundle file type, bound, byte count, and SHA-256."""

    stream, metadata = _open_regular(path)
    if metadata.st_size <= 0 or metadata.st_size > MAX_BUNDLE_BYTES or metadata.st_size != expected_size:
        stream.close()
        raise _fail("object_bundle_mismatch")
    digest = hashlib.sha256()
    size = 0
    try:
        with stream:
            while True:
                chunk = stream.read(COPY_CHUNK_BYTES)
                if not chunk:
                    break
                size += len(chunk)
                if size > MAX_BUNDLE_BYTES:
                    raise _fail("object_bundle_too_large")
                digest.update(chunk)
    except BundleError:
        raise
    except OSError as exc:
        raise _fail("object_bundle_unavailable") from exc
    if size != expected_size or digest.hexdigest() != expected_sha256:
        raise _fail("object_bundle_mismatch")


def _parse_bundle_manifest(raw: bytes) -> tuple[dict[str, Any], list[dict[str, Any]]]:
    try:
        value = json.loads(raw.decode("ascii"))
    except (UnicodeDecodeError, json.JSONDecodeError, RecursionError) as exc:
        raise _fail("object_bundle_invalid") from exc
    if not isinstance(value, dict) or set(value) != {
        "schema",
        "snapshot",
        "snapshot_sha256",
        "object_count",
        "objects",
    }:
        raise _fail("object_bundle_invalid")
    if value.get("schema") != BUNDLE_SCHEMA:
        raise _fail("object_bundle_invalid")
    snapshot = validate_snapshot(value.get("snapshot"))
    digest = hashlib.sha256(canonical_json(snapshot)).hexdigest()
    if value.get("snapshot_sha256") != digest:
        raise _fail("object_bundle_invalid")
    raw_objects = value.get("objects")
    if (
        not isinstance(raw_objects, list)
        or len(raw_objects) > MAX_OBJECTS
        or isinstance(value.get("object_count"), bool)
        or value.get("object_count") != len(raw_objects)
    ):
        raise _fail("object_bundle_invalid")

    files = {(row["workspace_id"], row["object_ref"]): row for row in snapshot["files"]}
    seen: set[tuple[str, str]] = set()
    objects: list[dict[str, Any]] = []
    total_bytes = 0
    expected_keys = {
        "workspace_id",
        "object_ref",
        "file_id",
        "plaintext_bytes",
        "plaintext_sha256",
        "encrypted_bytes",
        "encrypted_sha256",
        "path",
    }
    for row in raw_objects:
        if not isinstance(row, dict) or set(row) != expected_keys:
            raise _fail("object_bundle_invalid")
        workspace_id = _canonical_uuid(row["workspace_id"])
        object_ref = _canonical_uuid(row["object_ref"])
        file_id = _canonical_uuid(row["file_id"])
        pair = (workspace_id, object_ref)
        expected_file = files.get(pair)
        encrypted_bytes = row["encrypted_bytes"]
        plaintext_bytes = row["plaintext_bytes"]
        if (
            pair in seen
            or expected_file is None
            or expected_file["file_id"] != file_id
            or expected_file["size_bytes"] != plaintext_bytes
            or expected_file["checksum_sha256"] != row["plaintext_sha256"]
            or isinstance(encrypted_bytes, bool)
            or not isinstance(encrypted_bytes, int)
            or encrypted_bytes <= 0
            or encrypted_bytes > MAX_OBJECT_CIPHERTEXT_BYTES
            or isinstance(plaintext_bytes, bool)
            or not isinstance(plaintext_bytes, int)
            or plaintext_bytes < 0
            or plaintext_bytes > MAX_OBJECT_PLAINTEXT_BYTES
            or not isinstance(row["encrypted_sha256"], str)
            or not SHA256_RE.fullmatch(row["encrypted_sha256"])
            or not isinstance(row["plaintext_sha256"], str)
            or not SHA256_RE.fullmatch(row["plaintext_sha256"])
            or row["path"] != f"objects/{workspace_id}/{object_ref}.age"
        ):
            raise _fail("object_bundle_invalid")
        seen.add(pair)
        total_bytes += encrypted_bytes
        if total_bytes > MAX_TOTAL_OBJECT_CIPHERTEXT_BYTES:
            raise _fail("object_bundle_too_large")
        objects.append(dict(row))
    if seen != set(files):
        raise _fail("object_bundle_invalid")
    objects.sort(key=lambda row: (row["workspace_id"], row["object_ref"]))
    return snapshot, objects


def _terminate(process: subprocess.Popen[bytes]) -> None:
    try:
        if process.poll() is None:
            process.kill()
        process.wait(timeout=5)
    except (OSError, subprocess.SubprocessError):
        pass


def _verify_plaintext(
    object_path: Path,
    descriptor: dict[str, Any],
    identity_path: Path,
    *,
    age_binary: str,
    timeout: int,
) -> None:
    source, _metadata = _open_regular(object_path)
    process: subprocess.Popen[bytes] | None = None
    try:
        process = subprocess.Popen(
            [age_binary, "--decrypt", "--identity", str(identity_path)],
            stdin=source,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            env={"PATH": os.environ.get("PATH", ""), "LC_ALL": "C"},
        )
        source.close()
        assert process.stdout is not None
        selector = selectors.DefaultSelector()
        selector.register(process.stdout, selectors.EVENT_READ)
        deadline = time.monotonic() + timeout
        digest = hashlib.sha256()
        size = 0
        try:
            while True:
                remaining = deadline - time.monotonic()
                if remaining <= 0:
                    raise _fail("object_authentication_failed")
                events = selector.select(remaining)
                if not events:
                    raise _fail("object_authentication_failed")
                chunk = os.read(process.stdout.fileno(), COPY_CHUNK_BYTES)
                if not chunk:
                    break
                size += len(chunk)
                if size > MAX_OBJECT_PLAINTEXT_BYTES:
                    raise _fail("object_plaintext_mismatch")
                digest.update(chunk)
        finally:
            selector.close()
        remaining = max(0.0, deadline - time.monotonic())
        try:
            code = process.wait(timeout=remaining)
        except subprocess.TimeoutExpired as exc:
            raise _fail("object_authentication_failed") from exc
        if code != 0:
            raise _fail("object_authentication_failed")
        if size != descriptor["plaintext_bytes"] or digest.hexdigest() != descriptor["plaintext_sha256"]:
            raise _fail("object_plaintext_mismatch")
    except BundleError:
        if process is not None:
            _terminate(process)
        raise
    except (OSError, subprocess.SubprocessError) as exc:
        if process is not None:
            _terminate(process)
        raise _fail("object_authentication_failed") from exc
    finally:
        if process is not None and process.poll() is None:
            _terminate(process)
        try:
            source.close()
        except OSError:
            pass
        if process is not None and process.stdout is not None:
            try:
                process.stdout.close()
            except OSError:
                pass


def _read_member_manifest(archive: tarfile.TarFile) -> bytes:
    member = archive.firstmember
    if (
        member is None
        or member.name != "manifest.json"
        or not member.isreg()
        or member.size <= 0
        or member.size > MAX_BUNDLE_MANIFEST_BYTES
    ):
        raise _fail("object_bundle_invalid")
    stream = archive.extractfile(member)
    if stream is None:
        raise _fail("object_bundle_invalid")
    try:
        data = stream.read(MAX_BUNDLE_MANIFEST_BYTES + 1)
    except (OSError, tarfile.TarError) as exc:
        raise _fail("object_bundle_invalid") from exc
    finally:
        stream.close()
    if len(data) != member.size or len(data) > MAX_BUNDLE_MANIFEST_BYTES:
        raise _fail("object_bundle_invalid")
    return data


def _make_stage(root: Path, repository: Path) -> StagedBundle:
    try:
        stage_path = Path(tempfile.mkdtemp(prefix=".slacklogger-objects-restore-", dir=root))
        if os.name == "posix":
            os.chmod(stage_path, 0o700)
        info = stage_path.lstat()
    except OSError as exc:
        raise _fail("object_restore_failed") from exc
    stage = StagedBundle(root, repository, stage_path, {}, 0)
    stage.created_dirs[stage_path] = (info.st_dev, info.st_ino)
    objects_dir = stage_path / "objects"
    try:
        objects_dir.mkdir(mode=0o700)
        info = objects_dir.lstat()
        stage.created_dirs[objects_dir] = (info.st_dev, info.st_ino)
    except OSError as exc:
        cleanup_stage(stage)
        raise _fail("object_restore_failed") from exc
    return stage


def _write_member(
    archive: tarfile.TarFile,
    member: tarfile.TarInfo,
    descriptor: dict[str, Any],
    stage: StagedBundle,
) -> Path:
    expected_name = descriptor["path"]
    if not member.isreg() or member.name != expected_name or member.size != descriptor["encrypted_bytes"]:
        raise _fail("object_bundle_invalid")
    workspace_id = descriptor["workspace_id"]
    workspace_dir = stage.stage_path / "objects" / workspace_id
    if not workspace_dir.exists():
        try:
            workspace_dir.mkdir(mode=0o700)
            info = workspace_dir.lstat()
            stage.created_dirs[workspace_dir] = (info.st_dev, info.st_ino)
        except OSError as exc:
            raise _fail("object_restore_failed") from exc
    elif workspace_dir.is_symlink() or not workspace_dir.is_dir():
        raise _fail("object_restore_failed")
    destination = workspace_dir / f"{descriptor['object_ref']}.age"
    source = archive.extractfile(member)
    if source is None:
        raise _fail("object_bundle_invalid")
    descriptor_fd: int | None = None
    created_identity: tuple[int, int] | None = None
    try:
        descriptor_fd = os.open(
            destination,
            os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0),
            0o600,
        )
        info = os.fstat(descriptor_fd)
        created_identity = (info.st_dev, info.st_ino)
        digest = hashlib.sha256()
        size = 0
        with os.fdopen(descriptor_fd, "wb") as output:
            descriptor_fd = None
            while True:
                chunk = source.read(COPY_CHUNK_BYTES)
                if not chunk:
                    break
                size += len(chunk)
                if size > descriptor["encrypted_bytes"] or size > MAX_OBJECT_CIPHERTEXT_BYTES:
                    raise _fail("object_bundle_invalid")
                digest.update(chunk)
                output.write(chunk)
            output.flush()
            os.fsync(output.fileno())
        if size != descriptor["encrypted_bytes"] or digest.hexdigest() != descriptor["encrypted_sha256"]:
            raise _fail("object_bundle_mismatch")
        stage.created_files[destination] = created_identity
        return destination
    except BundleError:
        if descriptor_fd is not None:
            try:
                os.close(descriptor_fd)
            except OSError:
                pass
        if created_identity is not None:
            _remove_owned_file(destination, created_identity)
        raise
    except (OSError, tarfile.TarError) as exc:
        if descriptor_fd is not None:
            try:
                os.close(descriptor_fd)
            except OSError:
                pass
        if created_identity is not None:
            _remove_owned_file(destination, created_identity)
        raise _fail("object_restore_failed") from exc
    finally:
        source.close()


def verify_and_stage(
    bundle_path: Path,
    object_root: Path,
    repository: Path,
    *,
    expected_size: int,
    expected_sha256: str,
    archive_identity_path: Path,
    object_identity_path: Path,
    age_binary: str,
    timeout: int,
) -> StagedBundle:
    """Authenticate the age envelope before parsing/staging its encrypted tar."""

    root = validate_root(object_root, repository, require_empty=True)
    source, metadata = _open_regular(bundle_path)
    if (
        metadata.st_size <= 0
        or metadata.st_size > MAX_BUNDLE_BYTES
        or metadata.st_size != expected_size
    ):
        source.close()
        raise _fail("object_bundle_mismatch")
    stage: StagedBundle | None = None
    authenticate: subprocess.Popen[bytes] | None = None
    decrypt: subprocess.Popen[bytes] | None = None
    completed = False
    try:
        digest_check = hashlib.sha256()
        checked_size = 0
        while True:
            chunk = source.read(COPY_CHUNK_BYTES)
            if not chunk:
                break
            checked_size += len(chunk)
            if checked_size > MAX_BUNDLE_BYTES:
                raise _fail("object_bundle_too_large")
            digest_check.update(chunk)
        if checked_size != expected_size or digest_check.hexdigest() != expected_sha256:
            raise _fail("object_bundle_mismatch")
        source.seek(0)
        try:
            authenticate = subprocess.Popen(
                [age_binary, "--decrypt", "--identity", str(archive_identity_path)],
                stdin=source,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                env={"PATH": os.environ.get("PATH", ""), "LC_ALL": "C"},
            )
        except OSError as exc:
            raise _fail("object_bundle_authentication_failed") from exc
        try:
            code = authenticate.wait(timeout=timeout)
        except subprocess.TimeoutExpired as exc:
            _terminate(authenticate)
            raise _fail("object_bundle_timeout") from exc
        if code != 0:
            raise _fail("object_bundle_authentication_failed")
        source.seek(0)

        try:
            decrypt = subprocess.Popen(
                [age_binary, "--decrypt", "--identity", str(archive_identity_path)],
                stdin=source,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                env={"PATH": os.environ.get("PATH", ""), "LC_ALL": "C"},
            )
        except OSError as exc:
            raise _fail("object_bundle_authentication_failed") from exc
        source.close()
        assert decrypt.stdout is not None
        with tarfile.open(fileobj=decrypt.stdout, mode="r|") as archive:
            manifest_bytes = _read_member_manifest(archive)
            snapshot, descriptors = _parse_bundle_manifest(manifest_bytes)
            stage = _make_stage(root, repository)
            stage.snapshot = snapshot
            stage.object_count = len(descriptors)
            expected = {row["path"]: row for row in descriptors}
            seen: set[str] = set()
            skipped_initial_manifest = False
            for member in archive:
                if member.name == "manifest.json":
                    if skipped_initial_manifest:
                        raise _fail("object_bundle_invalid")
                    skipped_initial_manifest = True
                    continue
                descriptor = expected.get(member.name)
                if descriptor is None or member.name in seen:
                    raise _fail("object_bundle_invalid")
                seen.add(member.name)
                staged_path = _write_member(archive, member, descriptor, stage)
                _verify_plaintext(
                    staged_path,
                    descriptor,
                    object_identity_path,
                    age_binary=age_binary,
                    timeout=timeout,
                )
            if seen != set(expected):
                raise _fail("object_bundle_missing")

        # Drain any end-of-archive padding through a bounded buffer and require
        # the second age process to finish successfully as well.
        assert decrypt.stdout is not None
        while decrypt.stdout.read(COPY_CHUNK_BYTES):
            pass
        try:
            code = decrypt.wait(timeout=timeout)
        except subprocess.TimeoutExpired as exc:
            raise _fail("object_bundle_timeout") from exc
        if code != 0:
            raise _fail("object_bundle_authentication_failed")
        completed = True
        assert stage is not None
        return stage
    except BundleError:
        if decrypt is not None:
            _terminate(decrypt)
        raise
    except (OSError, tarfile.TarError, EOFError, ValueError) as exc:
        if decrypt is not None:
            _terminate(decrypt)
        raise _fail("object_bundle_invalid") from exc
    finally:
        if authenticate is not None and authenticate.poll() is None:
            _terminate(authenticate)
        if decrypt is not None and decrypt.poll() is None:
            _terminate(decrypt)
        if stage is not None and not completed:
            cleanup_stage(stage)
        try:
            source.close()
        except OSError:
            pass
        if decrypt is not None and decrypt.stdout is not None:
            try:
                decrypt.stdout.close()
            except OSError:
                pass


def publish_stage(stage: StagedBundle) -> None:
    """No-overwrite publish staged age objects into an empty quarantine root."""

    try:
        validate_root(stage.root, stage.repository, require_empty=False)
        object_tree = stage.stage_path / "objects"
        workspaces = sorted(
            path for path in object_tree.iterdir() if path.is_dir() and not path.is_symlink()
        )
        for workspace in workspaces:
            destination_dir = stage.root / workspace.name
            if os.path.lexists(destination_dir):
                raise _fail("object_restore_target_not_empty")
            os.mkdir(destination_dir, 0o700)
            info = destination_dir.lstat()
            stage.published_dirs[destination_dir] = (info.st_dev, info.st_ino)
            for source in sorted(workspace.iterdir()):
                target = destination_dir / source.name
                if os.path.lexists(target):
                    raise _fail("object_restore_target_not_empty")
                os.link(source, target)
                stage.published_files[target] = stage.created_files[source]
            directory_fd = os.open(destination_dir, os.O_RDONLY)
            try:
                os.fsync(directory_fd)
            finally:
                os.close(directory_fd)
        root_fd = os.open(stage.root, os.O_RDONLY)
        try:
            os.fsync(root_fd)
        finally:
            os.close(root_fd)
        # Staged names are owned by this operation; final hard links remain.
        for path, identity in reversed(list(stage.created_files.items())):
            _remove_owned_file(path, identity)
        for path, identity in reversed(list(stage.created_dirs.items())):
            _remove_owned_dir(path, identity)
        if os.path.lexists(stage.stage_path):
            cleanup_stage(stage)
            raise _fail("object_restore_failed")
        stage.created_files.clear()
        stage.created_dirs.clear()
    except BundleError:
        cleanup_stage(stage)
        raise
    except OSError as exc:
        cleanup_stage(stage)
        raise _fail("object_restore_failed") from exc


class _BoundedReader:
    """Count bytes pulled from an age process while parsing its tar stream."""

    def __init__(self, stream: BinaryIO, limit: int) -> None:
        self.stream = stream
        self.limit = limit
        self.bytes_read = 0

    def read(self, amount: int = -1) -> bytes:
        remaining = self.limit - self.bytes_read
        if remaining < 0:
            raise _fail("object_bundle_too_large")
        requested = amount if amount >= 0 else COPY_CHUNK_BYTES
        chunk = self.stream.read(min(requested, remaining + 1))
        self.bytes_read += len(chunk)
        if self.bytes_read > self.limit:
            raise _fail("object_bundle_too_large")
        return chunk


def _verify_exact_root_inventory(
    root: Path, descriptors: list[dict[str, Any]]
) -> None:
    expected: dict[str, dict[str, dict[str, Any]]] = {}
    for descriptor in descriptors:
        expected.setdefault(descriptor["workspace_id"], {})[
            f"{descriptor['object_ref']}.age"
        ] = descriptor

    try:
        with os.scandir(root) as entries:
            actual_workspaces = {entry.name for entry in entries}
    except OSError as exc:
        raise _fail("object_inventory_changed") from exc
    if actual_workspaces != set(expected):
        raise _fail("object_inventory_changed")

    for workspace_id, expected_files in expected.items():
        workspace = root / workspace_id
        try:
            metadata = workspace.lstat()
        except OSError as exc:
            raise _fail("object_inventory_changed") from exc
        if (
            stat.S_ISLNK(metadata.st_mode)
            or not stat.S_ISDIR(metadata.st_mode)
            or (os.name == "posix" and stat.S_IMODE(metadata.st_mode) != 0o700)
        ):
            raise _fail("object_inventory_changed")
        try:
            with os.scandir(workspace) as entries:
                actual_files = {entry.name for entry in entries}
        except OSError as exc:
            raise _fail("object_inventory_changed") from exc
        if actual_files != set(expected_files):
            raise _fail("object_inventory_changed")

        for name, descriptor in expected_files.items():
            try:
                size, digest, _identity = _hash_source(workspace / name)
            except BundleError as exc:
                raise _fail("object_inventory_changed") from exc
            if (
                size != descriptor["encrypted_bytes"]
                or digest != descriptor["encrypted_sha256"]
            ):
                raise _fail("object_inventory_changed")


def verify_restored_bundle(
    bundle_path: Path,
    object_root: Path,
    repository: Path,
    expected_snapshot: Any,
    *,
    expected_size: int,
    expected_sha256: str,
    archive_identity_path: Path,
    object_identity_path: Path,
    age_binary: str,
    timeout: int,
) -> int:
    """Re-verify a restored object tree before a guarded synthetic review.

    The encrypted bundle must match the database snapshot and exact existing
    object-root inventory. Every encrypted object is authenticated with its
    separate identity and its bounded plaintext digest is checked in memory;
    no plaintext or extracted bundle is written to disk.
    """

    root = validate_root(object_root, repository, require_empty=False)
    snapshot_expected = validate_snapshot(expected_snapshot)
    if (
        isinstance(expected_size, bool)
        or not isinstance(expected_size, int)
        or expected_size <= 0
        or expected_size > MAX_BUNDLE_BYTES
        or not isinstance(expected_sha256, str)
        or not SHA256_RE.fullmatch(expected_sha256)
    ):
        raise _fail("object_bundle_mismatch")

    source, metadata = _open_regular(bundle_path)
    if (
        metadata.st_size <= 0
        or metadata.st_size > MAX_BUNDLE_BYTES
        or metadata.st_size != expected_size
    ):
        source.close()
        raise _fail("object_bundle_mismatch")

    authenticate: subprocess.Popen[bytes] | None = None
    decrypt: subprocess.Popen[bytes] | None = None
    try:
        digest = hashlib.sha256()
        size = 0
        while True:
            chunk = source.read(COPY_CHUNK_BYTES)
            if not chunk:
                break
            size += len(chunk)
            if size > MAX_BUNDLE_BYTES:
                raise _fail("object_bundle_too_large")
            digest.update(chunk)
        if size != expected_size or digest.hexdigest() != expected_sha256:
            raise _fail("object_bundle_mismatch")

        source.seek(0)
        try:
            authenticate = subprocess.Popen(
                [age_binary, "--decrypt", "--identity", str(archive_identity_path)],
                stdin=source,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                env={"PATH": os.environ.get("PATH", ""), "LC_ALL": "C"},
            )
        except OSError as exc:
            raise _fail("object_bundle_authentication_failed") from exc
        try:
            auth_code = authenticate.wait(timeout=timeout)
        except subprocess.TimeoutExpired as exc:
            _terminate(authenticate)
            raise _fail("object_bundle_timeout") from exc
        if auth_code != 0:
            raise _fail("object_bundle_authentication_failed")

        source.seek(0)
        try:
            decrypt = subprocess.Popen(
                [age_binary, "--decrypt", "--identity", str(archive_identity_path)],
                stdin=source,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                env={"PATH": os.environ.get("PATH", ""), "LC_ALL": "C"},
            )
        except OSError as exc:
            raise _fail("object_bundle_authentication_failed") from exc
        source.close()
        assert decrypt.stdout is not None
        bounded = _BoundedReader(decrypt.stdout, MAX_BUNDLE_BYTES)
        with tarfile.open(fileobj=bounded, mode="r|") as archive:
            manifest_bytes = _read_member_manifest(archive)
            snapshot, descriptors = _parse_bundle_manifest(manifest_bytes)
            if snapshot != snapshot_expected:
                raise _fail("object_snapshot_mismatch")
            _verify_exact_root_inventory(root, descriptors)

            expected = {row["path"]: row for row in descriptors}
            seen: set[str] = set()
            skipped_initial_manifest = False
            for member in archive:
                if member.name == "manifest.json":
                    if skipped_initial_manifest:
                        raise _fail("object_bundle_invalid")
                    skipped_initial_manifest = True
                    continue
                descriptor = expected.get(member.name)
                if descriptor is None or member.name in seen:
                    raise _fail("object_bundle_invalid")
                if (
                    not member.isreg()
                    or member.size != descriptor["encrypted_bytes"]
                ):
                    raise _fail("object_bundle_invalid")
                member_stream = archive.extractfile(member)
                if member_stream is None:
                    raise _fail("object_bundle_invalid")
                member_digest = hashlib.sha256()
                member_size = 0
                try:
                    while True:
                        chunk = member_stream.read(COPY_CHUNK_BYTES)
                        if not chunk:
                            break
                        member_size += len(chunk)
                        if member_size > descriptor["encrypted_bytes"]:
                            raise _fail("object_bundle_invalid")
                        member_digest.update(chunk)
                except (OSError, tarfile.TarError) as exc:
                    raise _fail("object_bundle_invalid") from exc
                finally:
                    member_stream.close()
                if (
                    member_size != descriptor["encrypted_bytes"]
                    or member_digest.hexdigest() != descriptor["encrypted_sha256"]
                ):
                    raise _fail("object_bundle_mismatch")

                object_path = (
                    root
                    / descriptor["workspace_id"]
                    / f"{descriptor['object_ref']}.age"
                )
                _verify_plaintext(
                    object_path,
                    descriptor,
                    object_identity_path,
                    age_binary=age_binary,
                    timeout=timeout,
                )
                seen.add(member.name)
            if seen != set(expected):
                raise _fail("object_bundle_missing")

        assert decrypt.stdout is not None
        while decrypt.stdout.read(COPY_CHUNK_BYTES):
            pass
        try:
            decrypt_code = decrypt.wait(timeout=timeout)
        except subprocess.TimeoutExpired as exc:
            raise _fail("object_bundle_timeout") from exc
        if decrypt_code != 0:
            raise _fail("object_bundle_authentication_failed")
        _verify_exact_root_inventory(root, descriptors)
        return len(descriptors)
    except BundleError:
        if decrypt is not None:
            _terminate(decrypt)
        raise
    except (OSError, tarfile.TarError, EOFError, ValueError) as exc:
        if decrypt is not None:
            _terminate(decrypt)
        raise _fail("object_bundle_invalid") from exc
    finally:
        if authenticate is not None and authenticate.poll() is None:
            _terminate(authenticate)
        if decrypt is not None and decrypt.poll() is None:
            _terminate(decrypt)
        try:
            source.close()
        except OSError:
            pass
        if decrypt is not None and decrypt.stdout is not None:
            try:
                decrypt.stdout.close()
            except OSError:
                pass
