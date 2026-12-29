#!/usr/bin/env python3
"""Unit tests for scripts/ci/generate_release_manifest.py."""

from __future__ import annotations

import hashlib
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.path.insert(0, str(Path(__file__).resolve().parent))
import generate_release_manifest as grm  # noqa: E402


class GenerateReleaseManifestTests(unittest.TestCase):
    def _populate_full_staging_dir(self, root: Path) -> dict[str, bytes]:
        payloads: dict[str, bytes] = {
            "openplaten-windows-x86_64.zip": b"PK\x03\x04windows-bundle-bytes",
            "openplaten-linux-x86_64.tar.gz": b"\x1f\x8blinux-desktop-bundle",
            "openplaten-headless-linux-x86_64.tar.gz": b"\x1f\x8blinux-headless-bundle",
            "openplaten-macos-aarch64.tar.gz": b"\x1f\x8bmacos-arm64-bundle",
            "openplaten-fw-lcd5b-1024x600-app.bin": b"\xe9lcd5b-app-binary-payload",
            "openplaten-fw-lcd5b-1024x600-full.zip": b"PK\x03\x04lcd5b-full-bundle",
            "openplaten-fw-lcd5-800x480-app.bin": b"\xe9lcd5-app-binary-payload",
            "openplaten-fw-lcd5-800x480-full.zip": b"PK\x03\x04lcd5-full-bundle",
            "openplaten-fw-lcd7b-1024x600-app.bin": b"\xe9lcd7b-app-binary-payload",
            "openplaten-fw-lcd7b-1024x600-full.zip": b"PK\x03\x04lcd7b-full-bundle",
        }
        for name, data in payloads.items():
            (root / name).write_bytes(data)
        return payloads

    def test_generates_exact_manifest_schema_and_sha256sums(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            staging = Path(tmp)
            payloads = self._populate_full_staging_dir(staging)

            exit_code = grm.main(
                [
                    "--artifacts-dir",
                    str(staging),
                    "--tag",
                    "v0.2.0",
                    "--published-at",
                    "2026-12-26T00:00:00Z",
                ]
            )
            self.assertEqual(exit_code, 0)

            manifest_path = staging / "release-manifest.json"
            checksums_path = staging / "SHA256SUMS.txt"
            self.assertTrue(manifest_path.is_file())
            self.assertTrue(checksums_path.is_file())

            manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
            self.assertEqual(
                list(manifest.keys()),
                ["schema_version", "tag", "version", "published_at", "desktop", "firmware"],
            )
            self.assertEqual(manifest["schema_version"], 1)
            self.assertEqual(manifest["tag"], "v0.2.0")
            self.assertEqual(manifest["version"], "0.2.0")
            self.assertEqual(manifest["published_at"], "2026-12-26T00:00:00Z")

            expected_desktop = {
                "windows-x86_64": "openplaten-windows-x86_64.zip",
                "linux-x86_64": "openplaten-linux-x86_64.tar.gz",
                "macos-aarch64": "openplaten-macos-aarch64.tar.gz",
            }
            self.assertEqual(set(manifest["desktop"].keys()), set(expected_desktop.keys()))
            for target, asset in expected_desktop.items():
                entry = manifest["desktop"][target]
                self.assertEqual(
                    entry,
                    {
                        "asset": asset,
                        "sha256": hashlib.sha256(payloads[asset]).hexdigest(),
                        "size_bytes": len(payloads[asset]),
                    },
                )

            self.assertEqual(
                manifest["firmware"],
                {
                    "waveshare-lcd5b-1024x600": {
                        "version": "0.2.0",
                        "board": "waveshare_lcd5b_1024x600",
                        "app_asset": "openplaten-fw-lcd5b-1024x600-app.bin",
                        "app_offset": "0x20000",
                        "app_sha256": hashlib.sha256(
                            payloads["openplaten-fw-lcd5b-1024x600-app.bin"]
                        ).hexdigest(),
                        "full_asset": "openplaten-fw-lcd5b-1024x600-full.zip",
                        "full_sha256": hashlib.sha256(
                            payloads["openplaten-fw-lcd5b-1024x600-full.zip"]
                        ).hexdigest(),
                    },
                    "waveshare-lcd5-800x480": {
                        "version": "0.2.0",
                        "board": "waveshare_lcd5_r12",
                        "app_asset": "openplaten-fw-lcd5-800x480-app.bin",
                        "app_offset": "0x20000",
                        "app_sha256": hashlib.sha256(
                            payloads["openplaten-fw-lcd5-800x480-app.bin"]
                        ).hexdigest(),
                        "full_asset": "openplaten-fw-lcd5-800x480-full.zip",
                        "full_sha256": hashlib.sha256(
                            payloads["openplaten-fw-lcd5-800x480-full.zip"]
                        ).hexdigest(),
                    },
                    "waveshare-lcd7b-1024x600": {
                        "version": "0.2.0",
                        "board": "waveshare_lcd7b_1024x600",
                        "app_asset": "openplaten-fw-lcd7b-1024x600-app.bin",
                        "app_offset": "0x20000",
                        "app_sha256": hashlib.sha256(
                            payloads["openplaten-fw-lcd7b-1024x600-app.bin"]
                        ).hexdigest(),
                        "full_asset": "openplaten-fw-lcd7b-1024x600-full.zip",
                        "full_sha256": hashlib.sha256(
                            payloads["openplaten-fw-lcd7b-1024x600-full.zip"]
                        ).hexdigest(),
                    },
                },
            )

            # Verify SHA256SUMS.txt formatting, deterministic sort order, and completeness.
            raw_sums = checksums_path.read_text(encoding="utf-8")
            self.assertTrue(raw_sums.endswith("\n"))
            lines = raw_sums.splitlines()

            expected_files = sorted([*payloads.keys(), "release-manifest.json"])
            self.assertEqual(len(lines), len(expected_files))

            parsed_names: list[str] = []
            for line in lines:
                digest, sep, filename = line.partition("  ")
                self.assertEqual(sep, "  ")
                self.assertEqual(len(digest), 64)
                self.assertEqual(digest, digest.lower())
                expected_digest = hashlib.sha256(
                    (staging / filename).read_bytes()
                ).hexdigest()
                self.assertEqual(digest, expected_digest)
                parsed_names.append(filename)

            self.assertEqual(parsed_names, expected_files)
            self.assertNotIn("SHA256SUMS.txt", parsed_names)
            self.assertIn("openplaten-headless-linux-x86_64.tar.gz", parsed_names)

    def test_deterministic_output_across_repeated_runs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            staging = Path(tmp)
            self._populate_full_staging_dir(staging)

            grm.generate_release_files(
                staging, "v1.2.3-rc.1", published_at="2026-12-26T12:34:56Z"
            )
            first_manifest = (staging / "release-manifest.json").read_bytes()
            first_sums = (staging / "SHA256SUMS.txt").read_bytes()

            grm.generate_release_files(
                staging, "v1.2.3-rc.1", published_at="2026-12-26T12:34:56Z"
            )
            second_manifest = (staging / "release-manifest.json").read_bytes()
            second_sums = (staging / "SHA256SUMS.txt").read_bytes()

            self.assertEqual(first_manifest, second_manifest)
            self.assertEqual(first_sums, second_sums)

    def test_fails_when_required_artifact_is_missing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            staging = Path(tmp)
            self._populate_full_staging_dir(staging)
            (staging / "openplaten-fw-lcd5-800x480-app.bin").unlink()

            with self.assertRaises(FileNotFoundError) as ctx:
                grm.build_manifest(staging, "v0.2.0", published_at="2026-12-26T00:00:00Z")
            self.assertIn("openplaten-fw-lcd5-800x480-app.bin", str(ctx.exception))

    def test_allow_partial_skips_missing_artifacts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            staging = Path(tmp)
            (staging / "openplaten-linux-x86_64.tar.gz").write_bytes(b"linux-only")

            manifest = grm.build_manifest(
                staging,
                "v0.3.0",
                published_at="2026-12-26T00:00:00Z",
                allow_partial=True,
            )
            self.assertEqual(list(manifest["desktop"].keys()), ["linux-x86_64"])
            self.assertEqual(manifest["firmware"], {})

    def test_rejects_invalid_tag_format(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            staging = Path(tmp)
            self._populate_full_staging_dir(staging)

            for bad_tag in ("", "latest", "v1.2", "v0.2.0; rm -rf /"):
                with self.subTest(bad_tag=bad_tag):
                    with self.assertRaises(ValueError):
                        grm.build_manifest(staging, bad_tag)

    def test_ignores_hidden_files_in_sha256sums(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            staging = Path(tmp)
            self._populate_full_staging_dir(staging)
            (staging / ".DS_Store").write_bytes(b"ignored")

            grm.generate_release_files(
                staging, "v0.2.0", published_at="2026-12-26T00:00:00Z"
            )
            sums_text = (staging / "SHA256SUMS.txt").read_text(encoding="utf-8")
            self.assertNotIn(".DS_Store", sums_text)


if __name__ == "__main__":
    unittest.main()
