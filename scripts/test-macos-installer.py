#!/usr/bin/env python3
"""Generic macOS installer & package lifecycle verification script.

Mirrors ``scripts/test-installer.ps1`` for macOS:
  1. Verifies the packaged ``.app`` bundle (Info.plist, icon, licenses, codesign, --version, helpers).
  2. Verifies ``SHA256SUMS.txt`` matches every produced archive.
  3. Mounts the ``.dmg`` read-only, verifies the Applications symlink & app inside, installs via
     ``ditto`` into an isolated Applications folder, verifies the installed app, and detaches.
  4. Extracts the ``.zip`` archive with ``ditto -x -k`` and verifies bundle integrity and binary
     parity with the ``.dmg`` install.
  5. Verifies ``.pkg`` structure with ``pkgutil --expand-full`` (if a ``.pkg`` was produced).
  6. Verifies clean uninstall removes the app while leaving user data untouched.

Safe by default: outside GitHub Actions, requires ``--sandbox-dir`` so it never touches
``/Applications`` or ``~/Applications`` on a real Mac.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import logging
import os
import pathlib
import plistlib
import shutil
import subprocess
import sys
import tempfile
from typing import Any

LOG = logging.getLogger("test-macos-installer")


def configure_logging(verbose: bool) -> None:
    logging.basicConfig(
        level=logging.DEBUG if verbose else logging.INFO,
        format="%(asctime)s %(levelname)s [%(name)s] %(message)s",
        datefmt="%H:%M:%S",
    )


def run(cmd: list[str], *, capture: bool = False) -> subprocess.CompletedProcess[str]:
    LOG.debug("Running: %s", " ".join(cmd))
    return subprocess.run(cmd, check=True, text=True, capture_output=capture)


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def verify_app_bundle(
    app_dir: pathlib.Path,
    manifest: dict[str, Any],
    expected_version: str,
) -> None:
    if not app_dir.is_dir():
        raise AssertionError(f"App bundle missing: {app_dir}")

    plist_path = app_dir / "Contents/Info.plist"
    if not plist_path.is_file():
        raise AssertionError(f"Info.plist missing in {app_dir}")
    info = plistlib.loads(plist_path.read_bytes())

    checks = {
        "CFBundleExecutable": manifest["binary_name"],
        "CFBundleIdentifier": manifest["bundle_id"],
        "CFBundleShortVersionString": expected_version,
        "CFBundleVersion": expected_version,
    }
    for key, want in checks.items():
        got = info.get(key)
        if got != want:
            raise AssertionError(f"Info.plist {key}: got {got!r}, expected {want!r}")

    for key in manifest.get("info_plist", {}):
        if key not in info:
            raise AssertionError(f"Info.plist missing expected key: {key}")

    icon_cfg = manifest.get("icon")
    if icon_cfg:
        icon_name = icon_cfg.get("name", manifest["app_name"])
        icon_file = app_dir / "Contents/Resources" / f"{icon_name}.icns"
        if not icon_file.is_file() or icon_file.stat().st_size == 0:
            raise AssertionError(f"Icon missing or empty: {icon_file}")

    lic_cfg = manifest.get("licenses", {})
    if lic_cfg.get("files"):
        combined = app_dir / "Contents/Resources/LICENSE.txt"
        if not combined.is_file() or combined.stat().st_size == 0:
            raise AssertionError(f"LICENSE.txt missing in {app_dir}")
    if lic_cfg.get("about_template"):
        notices = app_dir / "Contents/Resources/THIRD-PARTY-NOTICES.txt"
        if not notices.is_file() or notices.stat().st_size == 0:
            raise AssertionError(f"THIRD-PARTY-NOTICES.txt missing in {app_dir}")

    for extra in manifest.get("extra_binaries", []):
        if extra.get("required", True):
            helper = app_dir / extra["destination"]
            if not helper.is_file():
                raise AssertionError(f"Bundled helper missing: {helper}")
            run(["codesign", "--verify", "--strict", str(helper)])
            extra_vargs = extra.get("version_args")
            if extra_vargs:
                res = run([str(helper), *extra_vargs], capture=True)
                out = res.stdout.strip()
                tpl = extra.get("version_output_template")
                if tpl:
                    want_out = tpl.format(version=expected_version)
                    if out != want_out:
                        raise AssertionError(
                            f"{helper.name} {' '.join(extra_vargs)} printed {out!r}, expected {want_out!r}"
                        )

    for res_entry in manifest.get("extra_resources", []):
        res_file = app_dir / res_entry["destination"]
        if not res_file.is_file() or res_file.stat().st_size == 0:
            raise AssertionError(f"Bundled resource missing or empty: {res_file}")
        if res_file.suffix == ".plist":
            run(["plutil", "-lint", str(res_file)], capture=True)

    run(["codesign", "--verify", "--strict", "--deep", str(app_dir)])

    binary = app_dir / "Contents/MacOS" / manifest["binary_name"]
    version_args = manifest.get("version_args")
    if version_args:
        res = run([str(binary), *version_args], capture=True)
        out = res.stdout.strip()
        tpl = manifest.get("version_output_template")
        if tpl:
            want_out = tpl.format(version=expected_version)
            if out != want_out:
                raise AssertionError(
                    f"{binary.name} {' '.join(version_args)} printed {out!r}, expected {want_out!r}"
                )


def verify_checksums(dist_dir: pathlib.Path) -> dict[str, str]:
    sums_path = dist_dir / "SHA256SUMS.txt"
    if not sums_path.is_file():
        raise AssertionError(f"SHA256SUMS.txt missing in {dist_dir}")
    verified: dict[str, str] = {}
    for line in sums_path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        expected, name = line.split("  ", 1)
        target = dist_dir / name
        if not target.is_file():
            raise AssertionError(f"SHA256SUMS.txt references missing file: {name}")
        actual = sha256_file(target)
        if actual != expected:
            raise AssertionError(f"Checksum mismatch for {name}: got {actual}, expected {expected}")
        verified[name] = actual
    if not verified:
        raise AssertionError("SHA256SUMS.txt contained no entries")
    LOG.info("Verified %d entries in SHA256SUMS.txt", len(verified))
    return verified


def parse_args(argv: list[str]) -> argparse.Namespace:
    root = pathlib.Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser(description="Verify macOS app bundle and installers.")
    parser.add_argument(
        "--config",
        type=pathlib.Path,
        default=root / "installer/macos.json",
        help="Path to macOS packaging manifest.",
    )
    parser.add_argument(
        "--dist",
        type=pathlib.Path,
        default=root / "artifacts/macos",
        help="Directory containing built macOS artifacts.",
    )
    parser.add_argument(
        "--version",
        required=True,
        help="Expected version string.",
    )
    parser.add_argument(
        "--arch",
        required=True,
        help="Expected architecture label (arm64, x64, universal).",
    )
    parser.add_argument(
        "--sandbox-dir",
        type=pathlib.Path,
        help="Isolated directory for install/uninstall tests (required outside CI).",
    )
    parser.add_argument("-v", "--verbose", action="store_true")
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    if sys.platform != "darwin":
        raise SystemExit("scripts/test-macos-installer.py must run on macOS.")

    args = parse_args(argv if argv is not None else sys.argv[1:])
    configure_logging(args.verbose)

    in_ci = os.environ.get("GITHUB_ACTIONS") == "true"
    if not in_ci and not args.sandbox_dir:
        raise SystemExit(
            "Refusing to run outside GitHub Actions without --sandbox-dir."
        )

    manifest = json.loads(args.config.resolve().read_text(encoding="utf-8"))
    dist_dir = args.dist.resolve()
    app_name = manifest["app_name"]
    prefix = manifest.get("archive_prefix", manifest["binary_name"])
    bundle_name = f"{app_name}.app"
    binary_rel = pathlib.Path("Contents/MacOS") / manifest["binary_name"]

    work_dir = (
        args.sandbox_dir.resolve()
        if args.sandbox_dir
        else pathlib.Path(tempfile.mkdtemp(prefix="macos-installer-test-"))
    )
    work_dir.mkdir(parents=True, exist_ok=True)
    own_work_dir = args.sandbox_dir is None

    try:
        LOG.info("1. Verifying SHA256SUMS.txt")
        verify_checksums(dist_dir)

        app_dir = dist_dir / bundle_name
        if app_dir.is_dir():
            LOG.info("2. Verifying staged %s", bundle_name)
            verify_app_bundle(app_dir, manifest, args.version)

        apps_dir = work_dir / "Applications"
        apps_dir.mkdir(exist_ok=True)
        user_data_marker = work_dir / "user-data-marker.txt"
        user_data_marker.write_text("user data must survive install and uninstall\n", encoding="utf-8")

        dmg_path = dist_dir / f"{prefix}-{args.version}-macos-{args.arch}.dmg"
        dmg_binary_hash: str | None = None
        if dmg_path.is_file():
            LOG.info("3. Verifying DMG mount, Applications symlink, and install (%s)", dmg_path.name)
            mount_point = work_dir / "mnt"
            mount_point.mkdir(exist_ok=True)
            run(
                [
                    "hdiutil",
                    "attach",
                    str(dmg_path),
                    "-nobrowse",
                    "-readonly",
                    "-mountpoint",
                    str(mount_point),
                ]
            )
            try:
                apps_link = mount_point / "Applications"
                if not apps_link.is_symlink() or os.readlink(apps_link) != "/Applications":
                    raise AssertionError("DMG is missing the /Applications symlink")
                dmg_app = mount_point / bundle_name
                verify_app_bundle(dmg_app, manifest, args.version)

                installed_app = apps_dir / bundle_name
                if installed_app.exists():
                    shutil.rmtree(installed_app)
                run(["ditto", str(dmg_app), str(installed_app)])
                verify_app_bundle(installed_app, manifest, args.version)
                dmg_binary_hash = sha256_file(installed_app / binary_rel)
            finally:
                run(["hdiutil", "detach", str(mount_point), "-force"])

            LOG.info("4. Verifying clean uninstall preserves user data")
            shutil.rmtree(apps_dir / bundle_name)
            if (apps_dir / bundle_name).exists():
                raise AssertionError("App bundle still present after uninstall")
            if not user_data_marker.is_file():
                raise AssertionError("User data marker was removed")

        zip_path = dist_dir / f"{prefix}-{args.version}-macos-{args.arch}.zip"
        if zip_path.is_file():
            LOG.info("5. Verifying ZIP extraction with ditto (%s)", zip_path.name)
            zip_extract = work_dir / "zip-extract"
            if zip_extract.exists():
                shutil.rmtree(zip_extract)
            zip_extract.mkdir(parents=True)
            run(["ditto", "-x", "-k", str(zip_path), str(zip_extract)])
            zip_app = zip_extract / bundle_name
            verify_app_bundle(zip_app, manifest, args.version)
            if dmg_binary_hash is not None:
                zip_binary_hash = sha256_file(zip_app / binary_rel)
                if zip_binary_hash != dmg_binary_hash:
                    raise AssertionError("ZIP and DMG carry different executable bytes")

        pkg_path = dist_dir / f"{prefix}-{args.version}-macos-{args.arch}.pkg"
        if pkg_path.is_file():
            LOG.info("6. Verifying PKG structure and payload (%s)", pkg_path.name)
            pkg_expand = work_dir / "pkg-expand"
            if pkg_expand.exists():
                shutil.rmtree(pkg_expand)
            run(["pkgutil", "--expand-full", str(pkg_path), str(pkg_expand)])
            dist_file = pkg_expand / "Distribution"
            if not dist_file.is_file():
                raise AssertionError("Expanded PKG is missing Distribution XML")
            found_apps = list(pkg_expand.glob(f"*.pkg/Payload/{bundle_name}"))
            if not found_apps:
                raise AssertionError(f"Expanded PKG payload is missing {bundle_name}")
            verify_app_bundle(found_apps[0], manifest, args.version)
            if dmg_binary_hash is not None:
                pkg_binary_hash = sha256_file(found_apps[0] / binary_rel)
                if pkg_binary_hash != dmg_binary_hash:
                    raise AssertionError("PKG and DMG carry different executable bytes")

        LOG.info("macOS installer lifecycle verification passed.")
        return 0
    finally:
        if own_work_dir:
            shutil.rmtree(work_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
