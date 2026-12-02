#!/usr/bin/env python3
"""Create an unsigned MailCollect installer from native or sealed Rust binaries."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import struct
import subprocess
import sys
import tempfile
from typing import Final

from license_files import LICENSES

ROOT: Final = Path(__file__).resolve().parent.parent
PACKAGING: Final = ROOT / "packaging"
LAUNCHER: Final = PACKAGING / "launcher" / "Cargo.toml"
PACKAGER_VERSION: Final = "0.11.8"
FORMATS: Final = {"linux": "deb", "windows": "nsis", "macos": "dmg"}
SUFFIXES: Final = {"deb": ".deb", "nsis": ".exe", "dmg": ".dmg"}


def run(*args: str, capture: bool = False, env: dict[str, str] | None = None) -> str:
    result = subprocess.run(args, cwd=ROOT, check=True, capture_output=capture, env=env, text=True)
    return result.stdout if capture else ""


def digest(path: Path) -> str:
    with path.open("rb") as data:
        return hashlib.file_digest(data, "sha256").hexdigest()


def cargo_state() -> tuple[str, Path]:
    metadata = json.loads(run("cargo", "metadata", "--locked", "--no-deps", "--format-version", "1", capture=True))
    versions = {row["version"] for row in metadata["packages"] if row["name"] in ("mc-app", "mc-server")}
    if len(versions) != 1:
        raise ValueError("mc-app and mc-server must have the same workspace version")
    version = versions.pop()
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("installers use a numeric MAJOR.MINOR.PATCH workspace version")
    return version, Path(metadata["target_directory"])


def binary_platform(path: Path) -> tuple[str, str]:
    with path.open("rb") as data:
        header = data.read(64)
        if header.startswith(b"\x7fELF\x02\x01"):
            machine = struct.unpack_from("<H", header, 18)[0]
            return "linux", {62: "x86_64", 183: "aarch64"}.get(machine, "unknown")
        if header.startswith(b"MZ") and len(header) == 64:
            data.seek(struct.unpack_from("<I", header, 60)[0])
            pe = data.read(6)
            if len(pe) == 6 and pe[:4] == b"PE\0\0":
                machine = struct.unpack_from("<H", pe, 4)[0]
                return "windows", {0x8664: "x86_64", 0xAA64: "aarch64"}.get(machine, "unknown")
        if header.startswith(b"\xcf\xfa\xed\xfe"):
            machine = struct.unpack_from("<I", header, 4)[0]
            return "macos", {0x01000007: "x86_64", 0x0100000C: "aarch64"}.get(machine, "unknown")
    raise ValueError(f"unsupported executable format: {path.name}")


def target_platform(target: str) -> str:
    if "-apple-darwin" in target:
        return "macos"
    if "-windows-" in target:
        return "windows"
    if "-linux-gnu" in target:
        return "linux"
    raise ValueError(f"unsupported installer target: {target}")


def staged_binary(path: Path, destination: Path, os_name: str, arch: str) -> Path:
    if binary_platform(path) != (os_name, arch):
        raise ValueError(f"{path.name} does not match {os_name} {arch}")
    copied = destination / path.name
    shutil.copy2(path, copied)
    return copied


def libc_floor(binaries: list[Path]) -> str:
    versions = []
    for binary in binaries:
        versions.extend(re.findall(r"\bName: GLIBC_([0-9]+(?:\.[0-9]+)+)", run("readelf", "--version-info", str(binary), capture=True)))
    if not versions:
        raise ValueError("readelf did not report a GNU libc requirement")
    return max(versions, key=lambda value: tuple(map(int, value.split("."))))


def package(args: argparse.Namespace) -> None:
    compiler = run("rustc", "-Vv", capture=True)
    host = next(line.removeprefix("host: ") for line in compiler.splitlines() if line.startswith("host: "))
    target = args.target or host
    os_name = target_platform(target)
    arch = target.split("-")[0]
    if arch not in ("x86_64", "aarch64"):
        raise ValueError(f"unsupported installer architecture: {arch}")
    if os_name == "macos" and sys.platform != "darwin":
        raise ValueError("macOS DMG creation requires a macOS host with Xcode tools and hdiutil")
    if os_name == "linux" and sys.platform != "linux":
        raise ValueError("Debian package creation requires Linux")
    if not compiler.startswith("rustc 1.99.0 "):
        raise ValueError("rust-toolchain.toml requires the official Rust 1.99.0 compiler")
    packager = args.packager or shutil.which("cargo-packager")
    if not packager or run(packager, "--version", capture=True).strip() != f"cargo-packager {PACKAGER_VERSION}":
        raise ValueError(f"install cargo-packager {PACKAGER_VERSION} with --locked and supply its executable")
    github_sha = os.environ.get("GITHUB_SHA")
    if github_sha:
        if run("git", "rev-parse", "HEAD", capture=True).strip() != github_sha:
            raise ValueError("GITHUB_SHA differs from the packaging checkout")
        run("git", "diff", "--quiet", "HEAD", "--")
    version, cargo_target = cargo_state()
    output = args.output.resolve()
    if output.exists() and (not output.is_dir() or any(output.iterdir())):
        raise ValueError("installer output must be a new or empty directory")
    output.mkdir(parents=True, exist_ok=True)
    if args.bin_dir is None:
        run("cargo", "build", "--workspace", "--locked", "--release", "--target", target)
    payload = args.bin_dir.resolve() if args.bin_dir else cargo_target / target / "release"
    exe = ".exe" if os_name == "windows" else ""
    with tempfile.TemporaryDirectory(prefix="mailcollect-package-", dir=output.parent) as scratch:
        stage = Path(scratch)
        build = stage / "launcher-target"
        env = dict(os.environ, MAILCOLLECT_PACKAGE_VERSION=version, CARGO_BUILD_BUILD_DIR=str(build))
        run("cargo", "build", "--locked", "--release", "--manifest-path", str(LAUNCHER), "--target", target,
            "--target-dir", str(build), env=env)
        bins = stage / "bin"
        bins.mkdir()
        launcher = staged_binary(build / target / "release" / f"mailcollect{exe}", bins, os_name, arch)
        copied = [staged_binary(payload / f"mc-{name}{exe}", bins, os_name, arch) for name in ("app", "server")]
        license_files = {name: ROOT / source for name, source in LICENSES.items()}
        config = json.loads((PACKAGING / "packager.json").read_text(encoding="utf-8"))
        config.update(version=version, outDir=str(output), binariesDir=str(bins), targetTriple=target,
                      formats=[FORMATS[os_name]])
        # cargo-packager turns licenseFile into a mount-time agreement for DMGs.
        # The bundle already carries the GPL and third-party notices as resources.
        if os_name != "macos":
            config["licenseFile"] = str(ROOT / "LICENSE")
        config["resources"] = [{"src": str(path), "target": f"licenses/{name}"} for name, path in license_files.items()]
        icon_dir = PACKAGING / "icons"
        config["icons"] = [str(icon_dir / ("mailcollect.ico" if os_name == "windows" else "mailcollect.png"))]
        if os_name == "linux":
            config["deb"]["depends"].insert(0, f"libc6 (>= {libc_floor([launcher, *copied])})")
        if os_name == "windows":
            config["nsis"]["installerIcon"] = str(icon_dir / "mailcollect.ico")
        config_file = stage / "packager.json"
        config_file.write_text(json.dumps(config, ensure_ascii=False, indent=2), encoding="utf-8")
        unsigned_env = {key: value for key, value in os.environ.items()
                        if not key.startswith(("APPLE_", "CARGO_PACKAGER_SIGN_"))}
        unsigned_env["XDG_CACHE_HOME"] = str(stage / "cache")
        unsigned_env["LOCALAPPDATA"] = str(stage / "cache")
        run(packager, "--config", str(config_file), env=unsigned_env)
        artifacts = sorted(path for path in output.iterdir() if path.is_file() and path.suffix == SUFFIXES[FORMATS[os_name]])
        if not artifacts:
            raise ValueError(f"cargo-packager produced no {FORMATS[os_name]} installer")
        inputs = "".join(f"{digest(path)}  {path.name}\n" for path in [launcher, *copied])
        (output / "PACKAGED-INPUTS.sha256").write_text(inputs, encoding="ascii")
        sums = "".join(f"{digest(path)}  {path.name}\n" for path in artifacts)
        (output / "SHA256SUMS").write_text(sums, encoding="ascii")
        build_info = {"version": version, "target": target, "host": host,
                      "rustc": compiler.strip(), "cargo": run("cargo", "--version", capture=True).strip(),
                      "packager": f"cargo-packager {PACKAGER_VERSION}",
                      "githubSha": github_sha}
        (output / "BUILD-INFO.json").write_text(json.dumps(build_info, indent=2) + "\n", encoding="utf-8")
        print(f"MailCollect {version} | build host {host} | installer target {target}\n{sums}", end="")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", help="Rust target triple (defaults to the compiler host)")
    parser.add_argument("--bin-dir", type=Path, help="take exact mc-app and mc-server from an accepted build")
    parser.add_argument("--packager", help="cargo-packager 0.11.8 executable")
    parser.add_argument("--output", required=True, type=Path, help="new or empty output directory")
    try:
        package(parser.parse_args())
    except (ValueError, OSError, StopIteration, subprocess.CalledProcessError) as error:
        raise SystemExit(f"MailCollect packaging: {error}") from error


if __name__ == "__main__":
    main()
