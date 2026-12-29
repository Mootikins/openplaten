#!/usr/bin/env python3
"""Generate OpenPlaten release-manifest.json and SHA256SUMS.txt for GitHub Releases.

This script inspects a staging directory containing built desktop and ESP32-S3
firmware release artifacts, computes deterministic SHA-256 digests and byte sizes,
writes ``release-manifest.json`` matching schema_version 1 (consumed by Platen's
in-app updater), and writes ``SHA256SUMS.txt`` in standard ``sha256sum`` format.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from datetime import datetime, timezone
import hashlib
import json
from pathlib import Path
import re
import sys
from typing import Any

SCHEMA_VERSION = 1
APP_FLASH_OFFSET = "0x20000"
CHUNK_SIZE = 65_536

TAG_RE = re.compile(r"^v?[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.+-]+)?$")


@dataclass(frozen=True)
class DesktopSpec:
    target: str
    asset: str


@dataclass(frozen=True)
class FirmwareSpec:
    profile: str
    board: str
    app_asset: str
    full_asset: str
    app_offset: str = APP_FLASH_OFFSET


DESKTOP_SPECS: tuple[DesktopSpec, ...] = (
    DesktopSpec(target="windows-x86_64", asset="openplaten-windows-x86_64.zip"),
    DesktopSpec(target="linux-x86_64", asset="openplaten-linux-x86_64.tar.gz"),
    DesktopSpec(target="macos-aarch64", asset="openplaten-macos-aarch64.tar.gz"),
)

FIRMWARE_SPECS: tuple[FirmwareSpec, ...] = (
    FirmwareSpec(
        profile="waveshare-lcd5b-1024x600",
        board="waveshare_lcd5b_1024x600",
        app_asset="openplaten-fw-lcd5b-1024x600-app.bin",
        full_asset="openplaten-fw-lcd5b-1024x600-full.zip",
    ),
    FirmwareSpec(
        profile="waveshare-lcd5-800x480",
        board="waveshare_lcd5_r12",
        app_asset="openplaten-fw-lcd5-800x480-app.bin",
        full_asset="openplaten-fw-lcd5-800x480-full.zip",
    ),
    FirmwareSpec(
        profile="waveshare-lcd7b-1024x600",
        board="waveshare_lcd7b_1024x600",
        app_asset="openplaten-fw-lcd7b-1024x600-app.bin",
        full_asset="openplaten-fw-lcd7b-1024x600-full.zip",
    ),
)


def sha256_file(path: Path) -> str:
    """Compute lowercase hexadecimal SHA-256 digest of a file."""
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(CHUNK_SIZE)
            if not chunk:
                break
            digest.update(chunk)
    return digest.hexdigest()


def normalize_version(tag: str, explicit_version: str | None = None) -> str:
    """Extract semantic version from a release tag (e.g. 'v0.2.0' -> '0.2.0')."""
    if explicit_version:
        version = explicit_version.strip()
        if not version:
            raise ValueError("Version cannot be empty.")
        return version
    cleaned = tag.strip()
    if not cleaned:
        raise ValueError("Tag cannot be empty.")
    if cleaned.startswith(("v", "V")):
        cleaned = cleaned[1:]
    if not cleaned:
        raise ValueError(f"Invalid tag {tag!r}: missing version after 'v'.")
    return cleaned


def utc_now_iso() -> str:
    """Return current UTC timestamp formatted as YYYY-MM-DDTHH:MM:SSZ."""
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def build_manifest(
    artifacts_dir: Path,
    tag: str,
    version: str | None = None,
    published_at: str | None = None,
    *,
    allow_partial: bool = False,
) -> dict[str, Any]:
    """Build the schema_version 1 release manifest dictionary."""
    if not artifacts_dir.is_dir():
        raise FileNotFoundError(f"Artifacts directory does not exist: {artifacts_dir}")

    tag_clean = tag.strip()
    if not TAG_RE.match(tag_clean):
        raise ValueError(
            f"Invalid release tag {tag!r}: expected semver tag such as 'v0.2.0'."
        )

    resolved_version = normalize_version(tag_clean, version)
    resolved_published_at = published_at or utc_now_iso()

    missing: list[str] = []
    desktop: dict[str, dict[str, Any]] = {}
    for spec in DESKTOP_SPECS:
        asset_path = artifacts_dir / spec.asset
        if not asset_path.is_file():
            missing.append(spec.asset)
            continue
        desktop[spec.target] = {
            "asset": spec.asset,
            "sha256": sha256_file(asset_path),
            "size_bytes": asset_path.stat().st_size,
        }

    firmware: dict[str, dict[str, Any]] = {}
    for spec in FIRMWARE_SPECS:
        app_path = artifacts_dir / spec.app_asset
        full_path = artifacts_dir / spec.full_asset
        board_missing = False
        if not app_path.is_file():
            missing.append(spec.app_asset)
            board_missing = True
        if not full_path.is_file():
            missing.append(spec.full_asset)
            board_missing = True
        if board_missing:
            continue
        firmware[spec.profile] = {
            "version": resolved_version,
            "board": spec.board,
            "app_asset": spec.app_asset,
            "app_offset": spec.app_offset,
            "app_sha256": sha256_file(app_path),
            "full_asset": spec.full_asset,
            "full_sha256": sha256_file(full_path),
        }

    if missing and not allow_partial:
        missing_list = ", ".join(sorted(missing))
        raise FileNotFoundError(
            f"Missing required release artifact(s) in {artifacts_dir}: {missing_list}"
        )

    return {
        "schema_version": SCHEMA_VERSION,
        "tag": tag_clean,
        "version": resolved_version,
        "published_at": resolved_published_at,
        "desktop": desktop,
        "firmware": firmware,
    }


def format_sha256sums(
    artifacts_dir: Path,
    *,
    exclude_names: set[str] | None = None,
) -> str:
    """Build standard GNU sha256sum lines sorted deterministically by filename."""
    excluded = set(exclude_names or ())
    files = sorted(
        (
            entry
            for entry in artifacts_dir.iterdir()
            if entry.is_file()
            and not entry.name.startswith(".")
            and entry.name not in excluded
        ),
        key=lambda p: p.name,
    )
    lines = [f"{sha256_file(path)}  {path.name}" for path in files]
    return ("\n".join(lines) + "\n") if lines else ""


def generate_release_files(
    artifacts_dir: Path,
    tag: str,
    *,
    version: str | None = None,
    published_at: str | None = None,
    manifest_out: Path | None = None,
    checksums_out: Path | None = None,
    allow_partial: bool = False,
) -> tuple[Path, Path, dict[str, Any]]:
    """Write release-manifest.json and SHA256SUMS.txt and return their paths + manifest."""
    resolved_manifest_out = manifest_out or (artifacts_dir / "release-manifest.json")
    resolved_checksums_out = checksums_out or (artifacts_dir / "SHA256SUMS.txt")

    manifest = build_manifest(
        artifacts_dir=artifacts_dir,
        tag=tag,
        version=version,
        published_at=published_at,
        allow_partial=allow_partial,
    )

    resolved_manifest_out.parent.mkdir(parents=True, exist_ok=True)
    resolved_manifest_out.write_text(
        json.dumps(manifest, indent=2) + "\n",
        encoding="utf-8",
        newline="\n",
    )

    exclude = {resolved_checksums_out.name}
    checksums_text = format_sha256sums(artifacts_dir, exclude_names=exclude)
    resolved_checksums_out.parent.mkdir(parents=True, exist_ok=True)
    resolved_checksums_out.write_text(
        checksums_text,
        encoding="utf-8",
        newline="\n",
    )

    return resolved_manifest_out, resolved_checksums_out, manifest


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Generate release-manifest.json and SHA256SUMS.txt for OpenPlaten."
    )
    parser.add_argument(
        "--artifacts-dir",
        type=Path,
        required=True,
        help="Directory containing staged release artifacts.",
    )
    parser.add_argument(
        "--tag",
        required=True,
        help="Git release tag (e.g. v0.2.0).",
    )
    parser.add_argument(
        "--version",
        default=None,
        help="Optional explicit semver string (defaults to tag without leading 'v').",
    )
    parser.add_argument(
        "--published-at",
        default=None,
        help="Optional RFC3339 UTC timestamp (defaults to current UTC time).",
    )
    parser.add_argument(
        "--manifest-out",
        type=Path,
        default=None,
        help="Output path for release-manifest.json (defaults to <artifacts-dir>/release-manifest.json).",
    )
    parser.add_argument(
        "--checksums-out",
        type=Path,
        default=None,
        help="Output path for SHA256SUMS.txt (defaults to <artifacts-dir>/SHA256SUMS.txt).",
    )
    parser.add_argument(
        "--allow-partial",
        action="store_true",
        help="Allow missing release artifacts instead of failing (for testing/dry runs).",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    args = parse_args(argv)
    try:
        manifest_path, checksums_path, manifest = generate_release_files(
            artifacts_dir=args.artifacts_dir,
            tag=args.tag,
            version=args.version,
            published_at=args.published_at,
            manifest_out=args.manifest_out,
            checksums_out=args.checksums_out,
            allow_partial=args.allow_partial,
        )
    except Exception as exc:  # noqa: BLE001
        print(f"error: {exc}", file=sys.stderr)
        return 1

    print(
        f"Generated {manifest_path} (tag={manifest['tag']}, "
        f"desktop={len(manifest['desktop'])}, firmware={len(manifest['firmware'])}) "
        f"and {checksums_path}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
