#!/usr/bin/env python3
"""Generic, manifest-driven macOS app bundler and installer builder.

Reads a JSON manifest (default: ``installer/macos.json``) and builds:
  - ``<AppName>.app`` (signed, verified macOS application bundle)
  - ``<prefix>-<version>-macos-<arch>.zip`` (ditto archive for portable use & in-app updates)
  - ``<prefix>-<version>-macos-<arch>.dmg`` (drag-to-Applications disk image)
  - ``<prefix>-<version>-macos-<arch>.pkg`` (macOS Installer package supporting user/system install)
  - ``SHA256SUMS.txt`` over all archive artifacts

Uses only Python 3 stdlib and built-in macOS Xcode/Apple tools so any project
(Rust, Swift, Go, C++, etc.) can adopt it directly or via the reusable GitHub
Actions workflow ``.github/workflows/macos-package.yml``.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import logging
import os
import pathlib
import platform
import plistlib
import shutil
import subprocess
import sys
import tempfile
from typing import Any
from xml.sax.saxutils import escape as xml_escape

LOG = logging.getLogger("package-macos")
VALID_FORMATS = ("app", "zip", "dmg", "pkg")
FORBIDDEN_DYLIB_PREFIXES = ("/opt/homebrew/", "/usr/local/")


def configure_logging(verbose: bool) -> None:
    logging.basicConfig(
        level=logging.DEBUG if verbose else logging.INFO,
        format="%(asctime)s %(levelname)s [%(name)s] %(message)s",
        datefmt="%H:%M:%S",
    )


def run(
    cmd: list[str],
    *,
    cwd: pathlib.Path | None = None,
    capture: bool = False,
) -> subprocess.CompletedProcess[str]:
    LOG.debug("Running: %s", " ".join(cmd))
    return subprocess.run(
        cmd,
        cwd=cwd,
        check=True,
        text=True,
        capture_output=capture,
    )


def detect_arch() -> str:
    machine = platform.machine().lower()
    if machine in ("arm64", "aarch64"):
        return "arm64"
    if machine in ("x86_64", "amd64"):
        return "x64"
    return machine


def load_manifest(path: pathlib.Path) -> dict[str, Any]:
    if not path.is_file():
        raise SystemExit(f"Manifest not found: {path}")
    data = json.loads(path.read_text(encoding="utf-8"))
    for key in ("app_name", "binary_name", "bundle_id"):
        if not data.get(key):
            raise SystemExit(f"Manifest {path} is missing required key: {key}")
    return data


def cargo_metadata(root: pathlib.Path) -> dict[str, Any]:
    out = subprocess.check_output(
        ["cargo", "metadata", "--no-deps", "--format-version", "1"],
        cwd=root,
        text=True,
    )
    return json.loads(out)


def resolve_binary_and_version(
    root: pathlib.Path,
    manifest: dict[str, Any],
    args: argparse.Namespace,
) -> tuple[pathlib.Path, str, pathlib.Path | None, pathlib.Path | None]:
    """Build or locate the main binary (or combine two binaries with lipo)."""
    meta: dict[str, Any] | None = None
    version = args.version or manifest.get("version")
    cargo_release_dir: pathlib.Path | None = None

    if args.binary_arm64 and args.binary_x64:
        arm64 = pathlib.Path(args.binary_arm64).resolve()
        x64 = pathlib.Path(args.binary_x64).resolve()
        for p in (arm64, x64):
            if not p.is_file():
                raise SystemExit(f"Binary not found: {p}")
        lipo_dir = pathlib.Path(tempfile.mkdtemp(prefix="package-macos-lipo-"))
        universal = lipo_dir / manifest["binary_name"]
        run(["lipo", "-create", str(arm64), str(x64), "-output", str(universal)])
        universal.chmod(0o755)
        binary = universal
        cleanup_dir: pathlib.Path | None = lipo_dir
    elif args.binary:
        binary = pathlib.Path(args.binary).resolve()
        if not binary.is_file():
            raise SystemExit(f"Binary not found: {binary}")
        cargo_release_dir = binary.parent
        cleanup_dir = None
    else:
        pkg = manifest.get("cargo_package")
        if not pkg:
            raise SystemExit(
                "Manifest has no cargo_package; pass --binary (or --binary-arm64 and --binary-x64)."
            )
        extra_pkgs = [
            e["cargo_package"]
            for e in manifest.get("extra_binaries", [])
            if e.get("cargo_package")
        ]
        build_pkgs = [pkg, *[p for p in extra_pkgs if p != pkg]]
        build_cmd = ["cargo", "build", "--release", "--locked"]
        for p in build_pkgs:
            build_cmd.extend(["-p", p])
        if args.cargo_target:
            build_cmd.extend(["--target", args.cargo_target])
        LOG.info("Building Cargo package(s): %s...", ", ".join(build_pkgs))
        run(build_cmd, cwd=root)
        meta = cargo_metadata(root)
        target_dir = pathlib.Path(meta["target_directory"])
        if args.cargo_target:
            cargo_release_dir = target_dir / args.cargo_target / "release"
        else:
            cargo_release_dir = target_dir / "release"
        binary = cargo_release_dir / manifest["binary_name"]
        if not binary.is_file():
            raise SystemExit(f"Built binary not found at {binary}")
        cleanup_dir = None

    if not version:
        pkg = manifest.get("cargo_package")
        if pkg:
            if meta is None:
                meta = cargo_metadata(root)
            for p in meta["packages"]:
                if p["name"] == pkg:
                    version = p["version"]
                    break
        if not version:
            raise SystemExit("Could not determine version; pass --version or set cargo_package.")

    return binary, version, cleanup_dir, cargo_release_dir


def verify_no_non_system_dylibs(binary: pathlib.Path) -> None:
    linked = subprocess.check_output(["otool", "-L", str(binary)], text=True)
    bad = [
        line.strip()
        for line in linked.splitlines()[1:]
        if any(prefix in line for prefix in FORBIDDEN_DYLIB_PREFIXES)
    ]
    if bad:
        joined = "\n  ".join(bad)
        raise SystemExit(
            f"{binary.name} links against non-system libraries and is not self-contained:\n  {joined}"
        )


def build_icon(
    root: pathlib.Path,
    manifest: dict[str, Any],
    binary: pathlib.Path,
    resources_dir: pathlib.Path,
    work_dir: pathlib.Path,
) -> str | None:
    icon_cfg = manifest.get("icon")
    if not icon_cfg:
        return None
    icon_name = icon_cfg.get("name", manifest["app_name"])
    dest_icns = resources_dir / f"{icon_name}.icns"

    if "icns" in icon_cfg:
        src = (root / icon_cfg["icns"]).resolve()
        if not src.is_file():
            raise SystemExit(f"Icon file not found: {src}")
        shutil.copy2(src, dest_icns)
        return icon_name

    iconset = work_dir / f"{icon_name}.iconset"
    iconset.mkdir(parents=True, exist_ok=True)

    if "generator" in icon_cfg:
        template = icon_cfg["generator"]
        for size in (16, 32, 128, 256, 512):
            for scale in (1, 2):
                suffix = "@2x" if scale == 2 else ""
                out_png = iconset / f"icon_{size}x{size}{suffix}.png"
                cmd = [
                    part.format(
                        binary=str(binary),
                        output=str(out_png),
                        size=str(size * scale),
                        root=str(root),
                    )
                    for part in template
                ]
                run(cmd, cwd=root)
    elif "png" in icon_cfg or "ico" in icon_cfg:
        src_key = "png" if "png" in icon_cfg else "ico"
        src_img = (root / icon_cfg[src_key]).resolve()
        if not src_img.is_file():
            raise SystemExit(f"Source icon image not found: {src_img}")
        for size in (16, 32, 128, 256, 512):
            for scale in (1, 2):
                px = size * scale
                suffix = "@2x" if scale == 2 else ""
                out_png = iconset / f"icon_{size}x{size}{suffix}.png"
                run(
                    [
                        "sips",
                        "-s",
                        "format",
                        "png",
                        "-z",
                        str(px),
                        str(px),
                        str(src_img),
                        "--out",
                        str(out_png),
                    ],
                    capture=True,
                )
    else:
        raise SystemExit("Manifest icon section must specify one of: icns, png, ico, generator.")

    run(["iconutil", "-c", "icns", str(iconset), "-o", str(dest_icns)])
    return icon_name


def write_licenses_and_notices(
    root: pathlib.Path,
    manifest: dict[str, Any],
    version: str,
    resources_dir: pathlib.Path,
) -> pathlib.Path | None:
    lic_cfg = manifest.get("licenses")
    if not lic_cfg:
        return None

    files = lic_cfg.get("files", [])
    parts: list[str] = []
    if lic_cfg.get("intro"):
        parts.append(lic_cfg["intro"])

    sep = "\n" + ("=" * 80) + "\n"
    for rel in files:
        src = (root / rel).resolve()
        if not src.is_file():
            raise SystemExit(f"License file not found: {src}")
        shutil.copy2(src, resources_dir / src.name)
        parts.append(src.read_text(encoding="utf-8").strip())

    combined_path: pathlib.Path | None = None
    if parts:
        combined_path = resources_dir / "LICENSE.txt"
        combined_path.write_text(sep.join(parts) + "\n", encoding="utf-8")

    about_tpl = lic_cfg.get("about_template")
    if about_tpl:
        notices_path = resources_dir / "THIRD-PARTY-NOTICES.txt"
        tpl_path = (root / about_tpl).resolve()
        if shutil.which("cargo-about") and tpl_path.is_file():
            LOG.info("Generating THIRD-PARTY-NOTICES.txt with cargo-about...")
            run(
                ["cargo", "about", "generate", "-o", str(notices_path), str(tpl_path)],
                cwd=root,
            )
        else:
            LOG.warning(
                "cargo-about not installed; writing placeholder THIRD-PARTY-NOTICES.txt."
            )
            notices_path.write_text(
                f"Third-party notices are generated in CI release builds.\n"
                f"This is a local package of {manifest['app_name']} {version}.\n",
                encoding="utf-8",
            )

    return combined_path


def bundle_extra_binaries(
    root: pathlib.Path,
    manifest: dict[str, Any],
    app_dir: pathlib.Path,
    cargo_release_dir: pathlib.Path | None,
) -> list[pathlib.Path]:
    """Copy configured helper binaries into the bundle and return paths to codesign."""
    signed_targets: list[pathlib.Path] = []
    for entry in manifest.get("extra_binaries", []):
        name = entry["name"]
        resolved: str | pathlib.Path | None = None
        if entry.get("path"):
            resolved = (root / entry["path"]).resolve()
        elif entry.get("cargo_package") and cargo_release_dir is not None:
            candidate = cargo_release_dir / name
            if candidate.is_file():
                resolved = candidate
        if not resolved:
            resolved = shutil.which(name)
        if not resolved:
            if entry.get("required", True):
                hint = entry.get("install_hint", f"Install or build {name} before packaging.")
                raise SystemExit(f"Required helper binary '{name}' not found. {hint}")
            LOG.warning("Optional helper binary '%s' not found; skipping.", name)
            continue

        src = pathlib.Path(resolved)
        if entry.get("forbid_non_system_dylibs", True):
            verify_no_non_system_dylibs(src)

        dest = app_dir / entry["destination"]
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dest)
        dest.chmod(0o755)
        signed_targets.append(dest)
        LOG.info("Bundled helper binary %s -> %s", src, entry["destination"])

        lic_spec = entry.get("license_from_prefix")
        if lic_spec:
            prefix = src.resolve().parents[1]
            lic_src = prefix / lic_spec["relative_path"]
            if not lic_src.is_file():
                raise SystemExit(
                    f"License file for {name} was not found at {lic_src}"
                )
            lic_dest = app_dir / lic_spec["destination"]
            lic_dest.parent.mkdir(parents=True, exist_ok=True)
            shutil.copy2(lic_src, lic_dest)

        notice_spec = entry.get("notice")
        if notice_spec:
            notice_dest = app_dir / notice_spec["destination"]
            notice_dest.parent.mkdir(parents=True, exist_ok=True)
            content = notice_spec["content"]
            if isinstance(content, list):
                text = "\n".join(content) + "\n"
            else:
                text = str(content)
            notice_dest.write_text(text, encoding="utf-8")

    return signed_targets


def bundle_extra_resources(
    root: pathlib.Path,
    manifest: dict[str, Any],
    app_dir: pathlib.Path,
) -> None:
    """Copy configured static resource files into the bundle."""
    for entry in manifest.get("extra_resources", []):
        src = (root / entry["source"]).resolve()
        if not src.is_file():
            raise SystemExit(f"Resource file not found: {src}")
        dest = app_dir / entry["destination"]
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(src, dest)
        LOG.info("Bundled resource %s -> %s", entry["source"], entry["destination"])


def codesign(
    target: pathlib.Path,
    identity: str,
    *,
    entitlements: pathlib.Path | None = None,
    is_app_bundle: bool = False,
) -> None:
    cmd = ["codesign", "--force", "--sign", identity]
    if identity != "-":
        cmd.extend(["--options", "runtime", "--timestamp"])
        if entitlements and is_app_bundle:
            cmd.extend(["--entitlements", str(entitlements)])
    cmd.append(str(target))
    run(cmd)


def create_zip(app_dir: pathlib.Path, zip_path: pathlib.Path) -> None:
    if zip_path.exists():
        zip_path.unlink()
    LOG.info("Creating zip archive %s...", zip_path.name)
    run(
        [
            "ditto",
            "-c",
            "-k",
            "--sequesterRsrc",
            "--keepParent",
            str(app_dir),
            str(zip_path),
        ]
    )


def create_dmg(
    app_dir: pathlib.Path,
    dmg_path: pathlib.Path,
    *,
    volume_name: str,
    license_file: pathlib.Path | None,
    sign_identity: str,
    work_dir: pathlib.Path,
) -> None:
    if dmg_path.exists():
        dmg_path.unlink()
    stage = work_dir / "dmg-stage"
    if stage.exists():
        shutil.rmtree(stage)
    stage.mkdir(parents=True)
    # ditto preserves bundle metadata and signatures.
    run(["ditto", str(app_dir), str(stage / app_dir.name)])
    (stage / "Applications").symlink_to("/Applications")
    if license_file and license_file.is_file():
        shutil.copy2(license_file, stage / "LICENSE.txt")

    LOG.info("Creating DMG image %s (volume '%s')...", dmg_path.name, volume_name)
    run(
        [
            "hdiutil",
            "create",
            "-volname",
            volume_name,
            "-srcfolder",
            str(stage),
            "-ov",
            "-format",
            "UDZO",
            str(dmg_path),
        ]
    )
    if sign_identity != "-":
        codesign(dmg_path, sign_identity)


def create_pkg(
    app_dir: pathlib.Path,
    pkg_path: pathlib.Path,
    *,
    manifest: dict[str, Any],
    version: str,
    license_file: pathlib.Path | None,
    installer_identity: str | None,
    work_dir: pathlib.Path,
) -> None:
    if pkg_path.exists():
        pkg_path.unlink()
    pkg_cfg = manifest.get("pkg", {})
    pkg_id = pkg_cfg.get("identifier", f"{manifest['bundle_id']}.pkg")
    install_loc = pkg_cfg.get("install_location", "/Applications")
    allow_user = bool(pkg_cfg.get("allow_current_user_home", True))
    allow_system = bool(pkg_cfg.get("allow_local_system", True))

    pkg_root = work_dir / "pkg-root"
    if pkg_root.exists():
        shutil.rmtree(pkg_root)
    pkg_root.mkdir(parents=True)
    run(["ditto", str(app_dir), str(pkg_root / app_dir.name)])

    component_plist = work_dir / "component.plist"
    with component_plist.open("wb") as f:
        plistlib.dump(
            [
                {
                    "RootRelativeBundlePath": app_dir.name,
                    "BundleIsRelocatable": False,
                    "BundleIsVersionChecked": True,
                    "BundleHasStrictIdentifier": True,
                    "BundleOverwriteAction": "upgrade",
                }
            ],
            f,
        )

    component_pkg = work_dir / f"{manifest.get('archive_prefix', manifest['binary_name'])}-component.pkg"
    LOG.info("Building component pkg...")
    run(
        [
            "pkgbuild",
            "--root",
            str(pkg_root),
            "--component-plist",
            str(component_plist),
            "--identifier",
            pkg_id,
            "--version",
            version,
            "--install-location",
            install_loc,
            str(component_pkg),
        ]
    )

    pkg_resources = work_dir / "pkg-resources"
    pkg_resources.mkdir(exist_ok=True)
    license_tag = ""
    if license_file and license_file.is_file():
        shutil.copy2(license_file, pkg_resources / "LICENSE.txt")
        license_tag = '    <license file="LICENSE.txt" mime-type="text/plain"/>\n'

    display_name = xml_escape(manifest.get("display_name", manifest["app_name"]))
    dist_xml = work_dir / "distribution.xml"
    dist_xml.write_text(
        '<?xml version="1.0" encoding="utf-8"?>\n'
        '<installer-gui-script minSpecVersion="2">\n'
        f"    <title>{display_name} {xml_escape(version)}</title>\n"
        f"{license_tag}"
        '    <options customize="never" require-scripts="false" hostArchitectures="arm64,x86_64"/>\n'
        f'    <domains enable_anywhere="false" enable_currentUserHome="{str(allow_user).lower()}" '
        f'enable_localSystem="{str(allow_system).lower()}"/>\n'
        '    <choices-outline>\n'
        '        <line choice="default">\n'
        '            <line choice="app"/>\n'
        '        </line>\n'
        '    </choices-outline>\n'
        '    <choice id="default"/>\n'
        f'    <choice id="app" visible="false">\n'
        f'        <pkg-ref id="{xml_escape(pkg_id)}"/>\n'
        '    </choice>\n'
        f'    <pkg-ref id="{xml_escape(pkg_id)}" version="{xml_escape(version)}" '
        f'onConclusion="none">{xml_escape(component_pkg.name)}</pkg-ref>\n'
        '</installer-gui-script>\n',
        encoding="utf-8",
    )

    cmd = [
        "productbuild",
        "--distribution",
        str(dist_xml),
        "--package-path",
        str(work_dir),
        "--resources",
        str(pkg_resources),
    ]
    if installer_identity:
        cmd.extend(["--sign", installer_identity, "--timestamp"])
    cmd.append(str(pkg_path))
    LOG.info("Building product installer %s...", pkg_path.name)
    run(cmd)


def notarize_and_staple(
    target: pathlib.Path,
    *,
    staple_targets: list[pathlib.Path],
    apple_id: str | None,
    team_id: str | None,
    app_password: str | None,
    keychain_profile: str | None,
) -> None:
    cmd = ["xcrun", "notarytool", "submit", str(target), "--wait"]
    if keychain_profile:
        cmd.extend(["--keychain-profile", keychain_profile])
    elif apple_id and team_id and app_password:
        cmd.extend(
            [
                "--apple-id",
                apple_id,
                "--team-id",
                team_id,
                "--password",
                app_password,
            ]
        )
    else:
        raise SystemExit(
            "--notarize requires either --notary-profile or APPLE_ID, APPLE_TEAM_ID and APPLE_APP_PASSWORD."
        )
    LOG.info("Submitting %s for Apple notarization...", target.name)
    run(cmd)
    for item in staple_targets:
        if item.exists():
            LOG.info("Stapling notarization ticket to %s...", item.name)
            run(["xcrun", "stapler", "staple", str(item)])


def sha256_file(path: pathlib.Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def parse_args(argv: list[str]) -> argparse.Namespace:
    root = pathlib.Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser(
        description="Build macOS .app bundle and installer packages from a JSON manifest."
    )
    parser.add_argument(
        "--config",
        type=pathlib.Path,
        default=root / "installer/macos.json",
        help="Path to packaging manifest JSON (default: installer/macos.json).",
    )
    parser.add_argument(
        "--binary",
        type=pathlib.Path,
        help="Prebuilt executable path (skips cargo build).",
    )
    parser.add_argument(
        "--binary-arm64",
        type=pathlib.Path,
        help="Prebuilt arm64 executable (use with --binary-x64 for universal2).",
    )
    parser.add_argument(
        "--binary-x64",
        type=pathlib.Path,
        help="Prebuilt x86_64 executable (use with --binary-arm64 for universal2).",
    )
    parser.add_argument(
        "--cargo-target",
        help="Optional Rust target triple for cargo build.",
    )
    parser.add_argument(
        "--version",
        help="Override package version (auto-detected from Cargo metadata if omitted).",
    )
    parser.add_argument(
        "--arch",
        help="Architecture label for archive names: arm64, x64, universal (default: auto).",
    )
    parser.add_argument(
        "--formats",
        help="Comma-separated output formats from {app,zip,dmg,pkg} (default: manifest formats).",
    )
    parser.add_argument(
        "--output",
        type=pathlib.Path,
        default=root / "artifacts/macos",
        help="Output directory for bundle and installers (default: artifacts/macos).",
    )
    parser.add_argument(
        "--sign-identity",
        default=os.environ.get("MACOS_SIGN_IDENTITY", "-"),
        help="codesign identity (default: $MACOS_SIGN_IDENTITY or '-' for ad-hoc).",
    )
    parser.add_argument(
        "--installer-sign-identity",
        default=os.environ.get("MACOS_INSTALLER_SIGN_IDENTITY") or None,
        help="productbuild signing identity for .pkg (default: $MACOS_INSTALLER_SIGN_IDENTITY).",
    )
    parser.add_argument(
        "--entitlements",
        type=pathlib.Path,
        help="Optional entitlements plist for hardened runtime signing.",
    )
    parser.add_argument(
        "--notarize",
        action="store_true",
        help="Notarize and staple outputs with xcrun notarytool.",
    )
    parser.add_argument(
        "--notary-profile",
        default=os.environ.get("APPLE_NOTARY_PROFILE") or None,
        help="Keychain profile name for notarytool (alternative to APPLE_ID env vars).",
    )
    parser.add_argument(
        "-v",
        "--verbose",
        action="store_true",
        help="Enable debug logging.",
    )
    return parser.parse_args(argv)


def main(argv: list[str] | None = None) -> int:
    if sys.platform != "darwin":
        raise SystemExit("scripts/package-macos.py must be run on macOS.")

    args = parse_args(argv if argv is not None else sys.argv[1:])
    configure_logging(args.verbose)

    config_path = args.config.resolve()
    root = pathlib.Path(__file__).resolve().parents[1]
    manifest = load_manifest(config_path)

    formats_raw = (
        [f.strip().lower() for f in args.formats.split(",") if f.strip()]
        if args.formats
        else [str(f).lower() for f in manifest.get("formats", ["app", "zip", "dmg"])]
    )
    for fmt in formats_raw:
        if fmt not in VALID_FORMATS:
            raise SystemExit(f"Unsupported format '{fmt}'. Choose from: {', '.join(VALID_FORMATS)}")
    formats = set(formats_raw)

    if args.binary_arm64 and args.binary_x64:
        arch = args.arch or "universal"
    else:
        arch = args.arch or detect_arch()

    binary, version, cleanup_dir, cargo_release_dir = resolve_binary_and_version(
        root, manifest, args
    )
    out_dir = args.output.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    app_name = manifest["app_name"]
    display_name = manifest.get("display_name", app_name)
    binary_name = manifest["binary_name"]
    archive_prefix = manifest.get("archive_prefix", binary_name)
    sign_identity = args.sign_identity.strip() or "-"
    entitlements = args.entitlements.resolve() if args.entitlements else None

    app_dir = out_dir / f"{app_name}.app"
    if app_dir.exists():
        shutil.rmtree(app_dir)

    work_dir = pathlib.Path(tempfile.mkdtemp(prefix="package-macos-work-"))
    try:
        macos_dir = app_dir / "Contents/MacOS"
        resources_dir = app_dir / "Contents/Resources"
        macos_dir.mkdir(parents=True)
        resources_dir.mkdir(parents=True)

        app_binary = macos_dir / binary_name
        shutil.copy2(binary, app_binary)
        app_binary.chmod(0o755)
        verify_no_non_system_dylibs(app_binary)

        icon_name = build_icon(root, manifest, binary, resources_dir, work_dir)
        license_file = write_licenses_and_notices(root, manifest, version, resources_dir)
        extra_targets = bundle_extra_binaries(root, manifest, app_dir, cargo_release_dir)
        bundle_extra_resources(root, manifest, app_dir)

        plist_data: dict[str, Any] = {
            "CFBundleExecutable": binary_name,
            "CFBundleIdentifier": manifest["bundle_id"],
            "CFBundleName": app_name,
            "CFBundleDisplayName": display_name,
            "CFBundlePackageType": "APPL",
            "CFBundleShortVersionString": version,
            "CFBundleVersion": version,
            "LSMinimumSystemVersion": manifest.get("min_macos", "14.0"),
        }
        if manifest.get("category"):
            plist_data["LSApplicationCategoryType"] = manifest["category"]
        if icon_name:
            plist_data["CFBundleIconFile"] = icon_name
        plist_data.update(manifest.get("info_plist", {}))

        with (app_dir / "Contents/Info.plist").open("wb") as f:
            plistlib.dump(plist_data, f)

        # Sign nested executables first, then the outer bundle.
        for extra in extra_targets:
            codesign(extra, sign_identity)
        codesign(app_dir, sign_identity, entitlements=entitlements, is_app_bundle=True)
        run(["codesign", "--verify", "--strict", "--deep", str(app_dir)])
        LOG.info("Built and verified %s (%s, %s)", app_dir, version, arch)

        produced_archives: list[pathlib.Path] = []
        zip_path = out_dir / f"{archive_prefix}-{version}-macos-{arch}.zip"
        dmg_path = out_dir / f"{archive_prefix}-{version}-macos-{arch}.dmg"
        pkg_path = out_dir / f"{archive_prefix}-{version}-macos-{arch}.pkg"

        if args.notarize and sign_identity == "-":
            raise SystemExit("--notarize requires a Developer ID signing identity, not ad-hoc '-'.")

        if args.notarize and "zip" not in formats:
            # Notarize the app via a temporary zip first so the stapled ticket
            # lands inside the app bundle before DMG/PKG creation.
            tmp_zip = work_dir / "notarize-app.zip"
            create_zip(app_dir, tmp_zip)
            notarize_and_staple(
                tmp_zip,
                staple_targets=[app_dir],
                apple_id=os.environ.get("APPLE_ID"),
                team_id=os.environ.get("APPLE_TEAM_ID"),
                app_password=os.environ.get("APPLE_APP_PASSWORD"),
                keychain_profile=args.notary_profile,
            )

        if "zip" in formats:
            create_zip(app_dir, zip_path)
            if args.notarize:
                notarize_and_staple(
                    zip_path,
                    staple_targets=[app_dir],
                    apple_id=os.environ.get("APPLE_ID"),
                    team_id=os.environ.get("APPLE_TEAM_ID"),
                    app_password=os.environ.get("APPLE_APP_PASSWORD"),
                    keychain_profile=args.notary_profile,
                )
                # Rebuild zip after stapling ticket into .app so unpacked copies carry the ticket.
                create_zip(app_dir, zip_path)
            produced_archives.append(zip_path)

        if "dmg" in formats:
            dmg_cfg = manifest.get("dmg", {})
            vol_tpl = dmg_cfg.get("volume_name", "{app_name} {version}")
            vol_name = vol_tpl.format(app_name=display_name, version=version)
            dmg_lic = license_file if dmg_cfg.get("include_license", True) else None
            create_dmg(
                app_dir,
                dmg_path,
                volume_name=vol_name,
                license_file=dmg_lic,
                sign_identity=sign_identity,
                work_dir=work_dir,
            )
            if args.notarize:
                notarize_and_staple(
                    dmg_path,
                    staple_targets=[dmg_path],
                    apple_id=os.environ.get("APPLE_ID"),
                    team_id=os.environ.get("APPLE_TEAM_ID"),
                    app_password=os.environ.get("APPLE_APP_PASSWORD"),
                    keychain_profile=args.notary_profile,
                )
            produced_archives.append(dmg_path)

        if "pkg" in formats:
            create_pkg(
                app_dir,
                pkg_path,
                manifest=manifest,
                version=version,
                license_file=license_file,
                installer_identity=args.installer_sign_identity,
                work_dir=work_dir,
            )
            if args.notarize and args.installer_sign_identity:
                notarize_and_staple(
                    pkg_path,
                    staple_targets=[pkg_path],
                    apple_id=os.environ.get("APPLE_ID"),
                    team_id=os.environ.get("APPLE_TEAM_ID"),
                    app_password=os.environ.get("APPLE_APP_PASSWORD"),
                    keychain_profile=args.notary_profile,
                )
            produced_archives.append(pkg_path)

        if produced_archives:
            sums_lines = []
            for archive in produced_archives:
                digest = sha256_file(archive)
                LOG.info("%12d bytes  %s", archive.stat().st_size, archive.name)
                sums_lines.append(f"{digest}  {archive.name}")
            sums_path = out_dir / "SHA256SUMS.txt"
            sums_path.write_text("\n".join(sums_lines) + "\n", encoding="utf-8")
            LOG.info("Wrote %s", sums_path)

        if "app" not in formats and app_dir.exists():
            shutil.rmtree(app_dir)

        print(app_dir if "app" in formats else out_dir)
        return 0
    finally:
        shutil.rmtree(work_dir, ignore_errors=True)
        if cleanup_dir:
            shutil.rmtree(cleanup_dir, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
