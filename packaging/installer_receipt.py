#!/usr/bin/env python3
"""Certify the installer, installed payload and a real native service from the same build."""
from __future__ import annotations

import argparse
from hashlib import sha256
import json
import os
from pathlib import Path
import platform
import re
import secrets
import subprocess
import sys
import tempfile
import time
from typing import Final, TypedDict
from urllib.error import HTTPError, URLError
from urllib.request import ProxyHandler, Request, build_opener

from installer_native import Installed, ReceiptError, darwin, debian, expect, nsis, output
from license_files import LICENSES
from package import ROOT, SUFFIXES, FORMATS, binary_platform, digest, target_platform
from pe_resources import icon_group


BINARIES: Final = ("mailcollect", "mc-app", "mc-server")


class BuildInfo(TypedDict):
    version: str
    target: str
    host: str
    rustc: str
    cargo: str
    packager: str
    githubSha: str | None


def sums(path: Path) -> dict[str, str]:
    """Parse sha256sum records without permitting paths or duplicate names."""
    entries: dict[str, str] = {}
    for line in path.read_text(encoding="ascii").splitlines():
        parsed = re.fullmatch(r"([a-f0-9]{64})  ([A-Za-z0-9_.-]+)", line)
        if not parsed or parsed[2] in entries or parsed[2] in (".", ".."):
            raise ReceiptError(f"invalid checksum record in {path.name}")
        entries[parsed[2]] = parsed[1]
    return entries


def inspect_icon(icon: Path, os_name: str) -> str:
    """Verify the platform-specific installed application icon."""
    match os_name:
        case "linux":
            expect(digest(icon) == digest(ROOT / "packaging/icons/mailcollect.png"), "installed PNG differs")
        case "macos":
            with icon.open("rb") as stream:
                header = stream.read(8)
            expect(len(header) == 8 and header[:4] == b"icns" and int.from_bytes(header[4:], "big") == icon.stat().st_size,
                   "invalid bundle ICNS container")
        case "windows":
            return sha256(icon_group(icon, 1)).hexdigest()
        case _:
            raise ReceiptError("unknown icon platform")
    return digest(icon)


def installed_inputs(installed: Installed, expected: dict[str, str], os_name: str, arch: str) -> dict[str, str]:
    """Verify original byte identity and native architecture for each installed binary."""
    suffix = ".exe" if os_name == "windows" else ""
    expect(set(expected) == {name + suffix for name in BINARIES}, "input list must contain both programs and the launcher")
    for name, checksum in expected.items():
        path = installed.binaries / name
        expect(binary_platform(path) == (os_name, arch), f"{name} has unexpected native binary format or architecture")
        expect(digest(path) == checksum, f"installed {name} differs from the packaged build input")
    return expected


def request_status(url: str, token: str | None = None) -> tuple[int, bytes]:
    """Make a time-bounded request on loopback, bypassing the environment proxy."""
    headers = {"Authorization": f"Bearer {token}"} if token else {}
    try:
        with build_opener(ProxyHandler({})).open(Request(url, headers=headers), timeout=2) as response:
            return response.status, response.read(65536)
    except HTTPError as error:
        with error:
            return error.code, error.read(65536)


def service(server: Path, scratch: Path, version: str) -> dict[str, int | str]:
    """Run the installed service in private scratch with ephemeral in-memory credentials."""
    data = scratch / "instance"
    data.mkdir(mode=0o700)
    address = scratch / "service.addr"
    token = secrets.token_hex(32)
    env = dict(os.environ, MC_BIND="127.0.0.1:0", MC_DATA_DIR=str(data), MC_ADDR_FILE=str(address), MAILCOLLECT_TOKEN=token)
    with subprocess.Popen((str(server),), env=env, cwd=scratch, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL) as child:
        try:
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline and child.poll() is None:
                if address.is_file():
                    endpoint = address.read_text(encoding="ascii").strip()
                    if re.fullmatch(r"127\.0\.0\.1:[1-9]\d{0,4}", endpoint):
                        base = f"http://{endpoint}/api"
                        try:
                            health, body = request_status(base + "/health")
                        except (URLError, TimeoutError):
                            time.sleep(.1)
                            continue
                        payload = json.loads(body)
                        expect(health == 200 and payload["ok"] is True and payload["version"] == version and payload["accountCount"] == 0,
                               "native service health does not identify the expected empty instance")
                        unauthorized, _ = request_status(base + "/profile")
                        authorized, _ = request_status(base + "/profile", token)
                        expect(unauthorized == 401 and authorized == 200, "native service bearer handling differs")
                        expect((data / "mailcollect.sqlite").is_file(), "native service did not create isolated storage")
                        return {"health": health, "unauthorizedProfile": unauthorized, "authorizedProfile": authorized, "storage": "isolated SQLite"}
                time.sleep(.1)
            raise ReceiptError("installed service did not provide health within 30 seconds")
        finally:
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=3)


def tool_versions(os_name: str) -> dict[str, str]:
    """Record resolved native tool and application runtime versions."""
    versions = {command: output(command, argument).splitlines()[0] for command, argument in (
        ("cmake", "--version"), ("gpg", "--version"), ("gpg-agent", "--version"),
        ("gpgconf", "--version"), ("openssl", "version"),
    )}
    expect(all(re.search(r"\b2\.[4-9]\d*\.\d+\b", versions[name]) is not None
               for name in ("gpg", "gpg-agent", "gpgconf")), "GnuPG 2.4 or later in the 2.x series is required")
    expect(re.match(r"OpenSSL 3\.", versions["openssl"]) is not None, "OpenSSL 3 is required")
    match os_name:
        case "linux":
            expect(all(Path(name).is_file() for name in ("/usr/bin/lp", "/usr/bin/lpstat")), "CUPS clients were not installed")
            versions["nativeCompiler"] = output("cc", "--version").splitlines()[0]
            versions["fontconfig"] = output("pkg-config", "--modversion", "fontconfig")
            versions["freetype"] = output("pkg-config", "--modversion", "freetype2")
        case "macos":
            versions["xcode"] = output("xcodebuild", "-version")
            versions["sdk"] = output("xcrun", "--sdk", "macosx", "--show-sdk-version")
            versions["nativeCompiler"] = output("xcrun", "clang", "--version").splitlines()[0]
        case "windows":
            versions["vs"] = output(str(Path(os.environ["ProgramFiles(x86)"]) / "Microsoft Visual Studio/Installer/vswhere.exe"),
                                    "-latest", "-products", "*", "-requires", "Microsoft.VisualStudio.Component.VC.Tools.x86.x64", "-property", "installationVersion")
            expect(bool(versions["vs"]), "Windows C++ build tools were not identified")
    return versions


def verify(directory: Path) -> None:
    """Build and write one receipt after native installed checks pass."""
    build: BuildInfo = json.loads((directory / "BUILD-INFO.json").read_text(encoding="utf-8"))
    os_name, arch = target_platform(build["target"]), build["target"].split("-", 1)[0]
    current_os = {"linux": "linux", "darwin": "macos", "win32": "windows"}.get(sys.platform)
    machine = platform.machine().lower()
    expect(current_os == os_name and {"amd64": "x86_64", "arm64": "aarch64"}.get(machine, machine) == arch
           and build["host"] == build["target"], "receipt requires a native build on its target runner")
    github_sha = os.environ.get("GITHUB_SHA")
    expect(build["githubSha"] == github_sha and (not github_sha or output("git", "rev-parse", "HEAD") == github_sha),
           "installer was not built from the runner checkout SHA")
    installers = sums(directory / "SHA256SUMS")
    expect(len(installers) == 1, "expected one installer from this runner")
    filename, checksum = next(iter(installers.items()))
    artifact = directory / filename
    expect(artifact.suffix == SUFFIXES[FORMATS[os_name]] and digest(artifact) == checksum, "installer suffix or hash differs")
    expected = sums(directory / "PACKAGED-INPUTS.sha256")
    native = {"linux": debian, "macos": darwin, "windows": nsis}[os_name]
    native_arch = {"x86_64": "amd64", "aarch64": "arm64"}[arch] if os_name == "linux" else arch
    desktop_window = "manual check pending"
    with tempfile.TemporaryDirectory(prefix="mailcollect-receipt-") as temporary:
        scratch = Path(temporary).resolve()
        with native(artifact, scratch, build["version"], native_arch) as installed:
            binaries = installed_inputs(installed, expected, os_name, arch)
            license_hashes = {name: digest(installed.licenses / name) for name in LICENSES}
            expect(all(license_hashes[name] == digest(ROOT / source) for name, source in LICENSES.items()), "installed licenses differ")
            icon_hash = inspect_icon(installed.icon, os_name)
            if os_name != "windows":
                expect(output(str(installed.binaries / "mailcollect"), "--version") == f"MailCollect {build['version']}",
                       "installed launcher version differs")
            observations = service(installed.binaries / ("mc-server.exe" if os_name == "windows" else "mc-server"), scratch, build["version"])
            if os_name == "linux":
                desktop_window = output("xvfb-run", "-a", "-s", "-screen 0 1600x1000x24 -nolisten tcp", sys.executable,
                                        "-B", str(ROOT / "packaging/smoke-deb.py"))
                print(desktop_window)
    if os_name == "windows":
        installed.metadata["installerIconSha256"] = sha256(icon_group(artifact, 103)).hexdigest()
    receipt = {"build": build, "runner": {"os": os.environ.get("RUNNER_OS", platform.system()),
                   "arch": os.environ.get("RUNNER_ARCH", platform.machine()), "imageOS": os.environ.get("ImageOS"),
                   "imageVersion": os.environ.get("ImageVersion"), "python": platform.python_version(), "platform": platform.platform(),
                   "runId": os.environ.get("GITHUB_RUN_ID"), "runAttempt": os.environ.get("GITHUB_RUN_ATTEMPT"),
                   "ref": os.environ.get("GITHUB_REF"), "event": os.environ.get("GITHUB_EVENT_NAME")},
               "tools": tool_versions(os_name), "artifact": {"name": filename, "bytes": artifact.stat().st_size, "sha256": checksum},
               "payload": {"files": binaries, "format": {"linux": "ELF", "windows": "PE", "macos": "Mach-O"}[os_name], "architecture": arch,
                           "licenses": license_hashes, "iconSha256": icon_hash}, "package": installed.metadata,
               "smoke": {**observations, "desktopWindow": desktop_window}}
    (directory / "INSTALLER-RECEIPT.json").write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print(f"Verified {filename} {checksum} on {os_name} {arch}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path)
    args = parser.parse_args()
    try:
        verify(args.directory.resolve())
    except (ReceiptError, OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        sys.exit(f"Installer receipt: {error}")
