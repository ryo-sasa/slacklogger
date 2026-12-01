from __future__ import annotations

import hashlib
import io
import json
import shutil
import sys
import tarfile
import tempfile
import unittest
from pathlib import Path


REPO_ROOT = Path(__file__).resolve().parents[2]
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from scripts.recovery import object_bundle as bundle  # noqa: E402


WORKSPACE_ID = "11111111-1111-4111-8111-111111111111"
FILE_ID = "33333333-3333-4333-8333-333333333333"
OBJECT_ID = "44444444-4444-4444-8444-444444444444"
RETIRED_FILE_ID = "55555555-5555-4555-8555-555555555555"
RETIRED_OBJECT_ID = "66666666-6666-4666-8666-666666666666"
RETIREMENT_ID = "77777777-7777-4777-8777-777777777777"


class ObjectBundleTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="slacklogger-object-bundle-test-"))
        self.repository = self.tmp / "repo"
        self.repository.mkdir()
        self.source_root = self.tmp / "source-objects"
        self.source_root.mkdir(mode=0o700)
        self.source_root.chmod(0o700)
        self.workspace = self.source_root / WORKSPACE_ID
        self.workspace.mkdir(mode=0o700)
        self.workspace.chmod(0o700)
        self.target_root = self.tmp / "restore-objects"
        self.target_root.mkdir(mode=0o700)
        self.target_root.chmod(0o700)
        self.identity = self.tmp / "synthetic.agekey"
        self.identity.write_text("synthetic-only-identity\n", encoding="ascii")
        self.identity.chmod(0o600)
        self.age = self.tmp / "age"
        self.age.write_text(
            "#!/usr/bin/env python3\n"
            "from pathlib import Path\n"
            "import sys\n"
            "raw = sys.stdin.buffer.read()\n"
            "header = b'age-encryption.org/v1\\n'\n"
            "if '--identity' in sys.argv and 'WRONG' in Path(sys.argv[sys.argv.index('--identity') + 1]).read_text(): raise SystemExit(9)\n"
            "if '--encrypt' in sys.argv:\n"
            "    sys.stdout.buffer.write(header + bytes(value ^ 165 for value in raw))\n"
            "elif '--decrypt' in sys.argv and raw.startswith(header):\n"
            "    if raw.endswith(b'FAKE-AGE-TAG-FAIL'): raise SystemExit(8)\n"
            "    sys.stdout.buffer.write(bytes(value ^ 165 for value in raw[len(header):]))\n"
            "else: raise SystemExit(3)\n",
            encoding="utf-8",
        )
        self.age.chmod(0o700)
        self.plaintext = b"synthetic object payload"
        self.snapshot = self._snapshot(self.plaintext)
        self.object_path = self.workspace / f"{OBJECT_ID}.age"
        self._write_ciphertext(self.object_path, self.plaintext)

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp)

    def _snapshot(self, active_plaintext: bytes) -> dict[str, object]:
        return {
            "schema": bundle.SNAPSHOT_SCHEMA,
            "files": [
                {
                    "file_id": FILE_ID,
                    "workspace_id": WORKSPACE_ID,
                    "object_ref": OBJECT_ID,
                    "size_bytes": len(active_plaintext),
                    "checksum_sha256": hashlib.sha256(active_plaintext).hexdigest(),
                }
            ],
            "allocations": [
                {
                    "workspace_id": WORKSPACE_ID,
                    "object_ref": OBJECT_ID,
                    "owner_file_id": FILE_ID,
                },
                {
                    "workspace_id": WORKSPACE_ID,
                    "object_ref": RETIRED_OBJECT_ID,
                    "owner_file_id": RETIRED_FILE_ID,
                },
            ],
            "retirements": [
                {
                    "id": RETIREMENT_ID,
                    "file_id": RETIRED_FILE_ID,
                    "workspace_id": WORKSPACE_ID,
                    "object_ref": RETIRED_OBJECT_ID,
                    "state": "pending",
                }
            ],
            "registry": [
                {"workspace_id": WORKSPACE_ID, "object_ref": RETIRED_OBJECT_ID}
            ],
        }

    @staticmethod
    def _write_ciphertext(path: Path, plaintext: bytes) -> None:
        path.write_bytes(
            b"age-encryption.org/v1\n" + bytes(value ^ 165 for value in plaintext)
        )
        path.chmod(0o600)

    def _build(self, *, output: Path | None = None) -> tuple[Path, bundle.BundleResult]:
        partial = output or (self.tmp / "bundle.tar.age.partial")
        result = bundle.build_bundle(
            partial,
            self.source_root,
            self.snapshot,
            self.repository,
            recipient="age1syntheticrecipient",
            age_binary=str(self.age),
            timeout=5,
        )
        return partial, result

    @staticmethod
    def _fake_decrypt(data: bytes) -> bytes:
        header = b"age-encryption.org/v1\n"
        if not data.startswith(header):
            raise AssertionError("test-only age mock input has an invalid header")
        return bytes(value ^ 165 for value in data[len(header):])

    @staticmethod
    def _fake_encrypt(data: bytes) -> bytes:
        return b"age-encryption.org/v1\n" + bytes(value ^ 165 for value in data)

    def _verify_and_stage(
        self,
        path: Path,
        result: bundle.BundleResult,
        *,
        target: Path | None = None,
    ) -> bundle.StagedBundle:
        return bundle.verify_and_stage(
            path,
            target or self.target_root,
            self.repository,
            expected_size=result.size,
            expected_sha256=result.sha256,
            archive_identity_path=self.identity,
            object_identity_path=self.identity,
            age_binary=str(self.age),
            timeout=5,
        )

    def _repack(
        self,
        source_path: Path,
        destination: Path,
        *,
        omit_object: bool = False,
        change_object_path: bool = False,
    ) -> None:
        plaintext_tar = io.BytesIO(self._fake_decrypt(source_path.read_bytes()))
        rebuilt_tar = io.BytesIO()
        with tarfile.open(fileobj=plaintext_tar, mode="r:") as source, tarfile.open(
            fileobj=rebuilt_tar, mode="w:"
        ) as output:
            for member in source:
                stream = source.extractfile(member)
                if member.name == "manifest.json":
                    assert stream is not None
                    manifest = json.loads(stream.read().decode("ascii"))
                    if change_object_path:
                        manifest["objects"][0]["path"] = "../../escape.age"
                    payload = json.dumps(manifest, sort_keys=True).encode("ascii")
                    info = tarfile.TarInfo(member.name)
                    info.size = len(payload)
                    info.mode = 0o600
                    output.addfile(info, __import__("io").BytesIO(payload))
                elif omit_object and member.name.startswith("objects/"):
                    if stream is not None:
                        stream.close()
                    continue
                else:
                    if stream is None:
                        raise AssertionError("test fixture tar member has no stream")
                    output.addfile(member, stream)
                    stream.close()
        destination.write_bytes(self._fake_encrypt(rebuilt_tar.getvalue()))
        destination.chmod(0o600)

    @staticmethod
    def _result_for_modified_bundle(path: Path, original: bundle.BundleResult) -> bundle.BundleResult:
        data = path.read_bytes()
        return bundle.BundleResult(
            size=len(data),
            sha256=hashlib.sha256(data).hexdigest(),
            snapshot_sha256=original.snapshot_sha256,
            inventory_sha256=original.inventory_sha256,
            identity=original.identity,
        )

    def test_bundle_captures_current_objects_and_fences_but_does_not_resurrect_retired_objects(self) -> None:
        path, result = self._build()
        stage = self._verify_and_stage(path, result)
        self.assertEqual(stage.snapshot["retirements"], bundle.validate_snapshot(self.snapshot)["retirements"])
        self.assertEqual(stage.object_count, 1)
        self.assertTrue((stage.stage_path / "objects" / WORKSPACE_ID / f"{OBJECT_ID}.age").is_file())
        self.assertFalse((stage.stage_path / "objects" / WORKSPACE_ID / f"{RETIRED_OBJECT_ID}.age").exists())
        self.assertEqual(list(self.target_root.iterdir()), [stage.stage_path])

        bundle.publish_stage(stage)
        restored = self.target_root / WORKSPACE_ID / f"{OBJECT_ID}.age"
        self.assertEqual(restored.read_bytes(), self.object_path.read_bytes())
        self.assertEqual(list(self.target_root.iterdir()), [self.target_root / WORKSPACE_ID])

    def test_db_derived_inventory_is_only_inside_the_age_envelope(self) -> None:
        path, _result = self._build()
        encrypted = path.read_bytes()
        plaintext_checksum = hashlib.sha256(self.plaintext).hexdigest().encode("ascii")
        for sensitive_value in (
            WORKSPACE_ID.encode("ascii"),
            FILE_ID.encode("ascii"),
            OBJECT_ID.encode("ascii"),
            plaintext_checksum,
            b"manifest.json",
        ):
            self.assertNotIn(sensitive_value, encrypted)

        decrypted_tar = io.BytesIO(self._fake_decrypt(encrypted))
        with tarfile.open(fileobj=decrypted_tar, mode="r:") as archive:
            manifest = json.loads(archive.extractfile("manifest.json").read().decode("ascii"))
        self.assertEqual(manifest["snapshot"]["files"][0]["file_id"], FILE_ID)
        self.assertEqual(manifest["snapshot"]["files"][0]["checksum_sha256"], plaintext_checksum.decode())

    def test_outer_age_authentication_precedes_any_staging(self) -> None:
        path, _result = self._build()
        wrong_identity = self.tmp / "wrong.agekey"
        wrong_identity.write_text("WRONG", encoding="ascii")
        wrong_identity.chmod(0o600)
        with self.assertRaisesRegex(bundle.BundleError, "object_bundle_authentication_failed"):
            bundle.verify_and_stage(
                path,
                self.target_root,
                self.repository,
                expected_size=path.stat().st_size,
                expected_sha256=hashlib.sha256(path.read_bytes()).hexdigest(),
                archive_identity_path=wrong_identity,
                object_identity_path=self.identity,
                age_binary=str(self.age),
                timeout=5,
            )
        self.assertEqual(list(self.target_root.iterdir()), [])

    def test_outer_age_tag_failure_is_rejected_before_tar_inspection(self) -> None:
        path = self.tmp / "bad-authentication.tar.age"
        path.write_bytes(b"age-encryption.org/v1\nFAKE-AGE-TAG-FAIL")
        path.chmod(0o600)
        data = path.read_bytes()
        with self.assertRaisesRegex(bundle.BundleError, "object_bundle_authentication_failed"):
            bundle.verify_and_stage(
                path,
                self.target_root,
                self.repository,
                expected_size=len(data),
                expected_sha256=hashlib.sha256(data).hexdigest(),
                archive_identity_path=self.identity,
                object_identity_path=self.identity,
                age_binary=str(self.age),
                timeout=5,
            )
        self.assertEqual(list(self.target_root.iterdir()), [])

    def test_source_inventory_recheck_detects_ciphertext_replacement(self) -> None:
        _path, result = self._build()
        self._write_ciphertext(self.object_path, b"different same-root object")
        with self.assertRaisesRegex(bundle.BundleError, "object_inventory_changed"):
            bundle.verify_source_inventory(
                self.source_root,
                self.snapshot,
                result.inventory_sha256,
                self.repository,
            )

    def test_age_encryption_failure_removes_only_its_owned_partial(self) -> None:
        self.age.write_text(
            "#!/usr/bin/env python3\n"
            "import sys\n"
            "if '--encrypt' in sys.argv: raise SystemExit(19)\n"
            "raise SystemExit(0)\n",
            encoding="utf-8",
        )
        self.age.chmod(0o700)
        partial = self.tmp / "failed.age.partial"
        unrelated = self.tmp / "preserve.partial"
        unrelated.write_bytes(b"keep")
        with self.assertRaises(bundle.BundleError):
            self._build(output=partial)
        self.assertFalse(partial.exists())
        self.assertEqual(unrelated.read_bytes(), b"keep")

    def test_valid_age_reencryption_with_different_plaintext_fails_database_checksum(self) -> None:
        self._write_ciphertext(self.object_path, b"different valid plaintext")
        path, result = self._build()
        with self.assertRaisesRegex(bundle.BundleError, "object_plaintext_mismatch"):
            self._verify_and_stage(path, result)
        self.assertEqual(list(self.target_root.iterdir()), [])
        self.assertFalse(any(".slacklogger-objects-restore-" in item.name for item in self.target_root.iterdir()))

    def test_missing_source_object_fails_before_creating_bundle_output(self) -> None:
        self.object_path.unlink()
        partial = self.tmp / "missing.tar.age.partial"
        with self.assertRaisesRegex(bundle.BundleError, "object_file_unavailable"):
            self._build(output=partial)
        self.assertFalse(partial.exists())

    def test_tampered_bundle_and_missing_tar_member_are_rejected(self) -> None:
        path, result = self._build()
        path.write_bytes(path.read_bytes() + b"tamper")
        with self.assertRaisesRegex(bundle.BundleError, "object_bundle_mismatch"):
            self._verify_and_stage(path, result)
        self.assertEqual(list(self.target_root.iterdir()), [])

        # Rebuild a clean bundle, then remove the required object member while
        # recalculating the outer integrity values as an attacker could.
        path.unlink()
        path, original = self._build()
        missing = self.tmp / "missing-member.tar.age"
        self._repack(path, missing, omit_object=True)
        modified = self._result_for_modified_bundle(missing, original)
        with self.assertRaisesRegex(bundle.BundleError, "object_bundle_missing"):
            self._verify_and_stage(missing, modified)
        self.assertEqual(list(self.target_root.iterdir()), [])

    def test_path_escape_symlinks_and_nonempty_restore_root_are_refused(self) -> None:
        path, original = self._build()
        escaped = self.tmp / "escaped.tar.age"
        self._repack(path, escaped, change_object_path=True)
        modified = self._result_for_modified_bundle(escaped, original)
        with self.assertRaisesRegex(bundle.BundleError, "object_bundle_invalid"):
            self._verify_and_stage(escaped, modified)

        symlink_root = self.tmp / "object-root-link"
        symlink_root.symlink_to(self.source_root, target_is_directory=True)
        with self.assertRaisesRegex(bundle.BundleError, "object_root_invalid"):
            bundle.build_bundle(
                self.tmp / "symlink.tar.age.partial",
                symlink_root,
                self.snapshot,
                self.repository,
                recipient="age1syntheticrecipient",
                age_binary=str(self.age),
                timeout=5,
            )

        other_root = self.tmp / "nonempty-target"
        other_root.mkdir(mode=0o700)
        other_root.chmod(0o700)
        (other_root / "unrelated").write_text("keep", encoding="ascii")
        with self.assertRaisesRegex(bundle.BundleError, "object_restore_target_not_empty"):
            self._verify_and_stage(path, original, target=other_root)
        self.assertEqual((other_root / "unrelated").read_text(encoding="ascii"), "keep")

    def test_workspace_symlink_is_rejected(self) -> None:
        moved_workspace = self.tmp / "original-workspace"
        self.workspace.rename(moved_workspace)
        external_workspace = self.tmp / "external-workspace"
        external_workspace.mkdir(mode=0o700)
        external_workspace.chmod(0o700)
        self._write_ciphertext(external_workspace / f"{OBJECT_ID}.age", self.plaintext)
        self.workspace.symlink_to(external_workspace, target_is_directory=True)
        with self.assertRaisesRegex(bundle.BundleError, "object_file_invalid"):
            self._build()

    def test_symlink_object_and_over_limit_ciphertext_are_refused_without_partial_cleanup_of_others(self) -> None:
        outside = self.tmp / "outside.age"
        self._write_ciphertext(outside, self.plaintext)
        self.object_path.unlink()
        self.object_path.symlink_to(outside)
        with self.assertRaisesRegex(bundle.BundleError, "object_file_invalid"):
            self._build()
        self.assertEqual(outside.read_bytes(), b"age-encryption.org/v1\n" + bytes(value ^ 165 for value in self.plaintext))

        self.object_path.unlink()
        self.object_path.write_bytes(b"x" * (bundle.MAX_OBJECT_CIPHERTEXT_BYTES + 1))
        self.object_path.chmod(0o600)
        with self.assertRaisesRegex(bundle.BundleError, "object_file_size_invalid"):
            self._build()

        self.object_path.unlink()
        self._write_ciphertext(self.object_path, self.plaintext)
        occupied = self.tmp / "occupied.tar.age.partial"
        occupied.write_bytes(b"leave-existing-file-alone")
        with self.assertRaises(bundle.BundleError):
            self._build(output=occupied)
        self.assertEqual(occupied.read_bytes(), b"leave-existing-file-alone")

    def test_snapshot_requires_matching_allocations_and_has_bounded_rows(self) -> None:
        invalid = self._snapshot(self.plaintext)
        invalid["allocations"] = []
        with self.assertRaisesRegex(bundle.BundleError, "object_snapshot_invalid"):
            bundle.validate_snapshot(invalid)

        oversized = self._snapshot(self.plaintext)
        oversized["files"] = [
            {
                **oversized["files"][0],
                "object_ref": f"00000000-0000-0000-0000-{index:012d}",
            }
            for index in range(bundle.MAX_OBJECTS + 1)
        ]
        with self.assertRaisesRegex(bundle.BundleError, "object_snapshot_too_large"):
            bundle.validate_snapshot(oversized)


if __name__ == "__main__":
    unittest.main()
