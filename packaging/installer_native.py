"""Open the actual installer on its target OS and locate its installed payload."""
from __future__ import annotations

from collections.abc import Iterator
from contextlib import contextmanager
from dataclasses import dataclass
import os
from pathlib import Path
import plistlib
import re
import shutil
import struct
import subprocess
from typing import Final

from package import digest


INSTALLER_KIND: Final = {"linux": "Debian package", "macos": "Apple Disk Image", "windows": "NSIS PE"}


class ReceiptError(RuntimeError):
    """The observed installer failed a receipt requirement."""


@dataclass(frozen=True, slots=True)
class Installed:
    """Locations and observed platform metadata for the verified package."""

    binaries: Path
    licenses: Path
    icon: Path
    metadata: dict[str, str]


def output(*args: str, env: dict[str, str] | None = None) -> str:
    """Run a native inspector with a finite timeout."""
    return subprocess.check_output(args, env=env, encoding="utf-8", errors="replace", timeout=120).strip()


def expect(condition: bool, reason: str) -> None:
    """Fail the receipt when an expected observation is absent."""
    if not condition:
        raise ReceiptError(reason)


@contextmanager
def debian(package: Path, scratch: Path, version: str, architecture: str) -> Iterator[Installed]:
    """Check both the DEB file and the system-installed files after apt."""
    with package.open("rb") as data:
        expect(data.read(8) == b"!<arch>\n", "expected a Debian ar container")
    for field, expected in (("Package", "mailcollect"), ("Version", version), ("Architecture", architecture)):
        expect(output("dpkg-deb", "-f", str(package), field) == expected, f"DEB {field} differs from the build")
    dependencies = output("dpkg-deb", "-f", str(package), "Depends")
    names = {entry.split()[0] for entry in dependencies.split(",")}
    required = {"cups-client", "libfontconfig1", "libfreetype6", "gpg", "gpgconf", "gpg-agent", "openssl"}
    expect(required <= names, "DEB runtime prerequisites are missing")
    expect(output("dpkg-query", "-W", "-f=${Status}\t${Version}", "mailcollect") == f"install ok installed\t{version}",
           "install this DEB with apt before creating the receipt")
    root = scratch / "extracted"
    output("dpkg-deb", "--extract", str(package), str(root))
    for name in ("mailcollect", "mc-app", "mc-server"):
        expect(digest(root / "usr/bin" / name) == digest(Path("/usr/bin") / name), f"apt-installed {name} differs from the extracted file")
    desktop = root / "usr/share/applications/mailcollect.desktop"
    entry = {line.split("=", 1)[0]: line.split("=", 1)[1].strip() for line in desktop.read_text().splitlines() if "=" in line}
    expect(entry.get("Exec") == entry.get("Icon") == "mailcollect", "DEB desktop entry differs")
    runtime = output("dpkg-query", "-W", "-f=${binary:Package} ${Version}\n", *sorted(required))
    yield Installed(Path("/usr/bin"), root / "usr/lib/mailcollect/licenses",
                    root / "usr/share/icons/hicolor/512x512/apps/mailcollect.png",
                    {"install": "apt-installed", "container": INSTALLER_KIND["linux"], "architecture": architecture,
                     "dependencies": dependencies, "installedPrerequisites": runtime})


@contextmanager
def darwin(package: Path, scratch: Path, version: str, architecture: str) -> Iterator[Installed]:
    """Verify and read-only mount a DMG, then copy and run its actual app."""
    output("hdiutil", "verify", str(package))
    image = plistlib.loads(subprocess.check_output(("hdiutil", "imageinfo", "-plist", str(package)), timeout=120))
    agreement = image.get("Properties", {}).get("Software License Agreement")
    agreement_status = {True: "present", False: "absent"}.get(agreement, "not reported")
    print(f"DMG checksum verified; mount-time license agreement: {agreement_status}", flush=True)
    expect(agreement is not True, "DMG contains an unexpected mount-time license agreement")
    mount = scratch / "mounted"
    mount.mkdir()
    attached = subprocess.run(
        ("hdiutil", "attach", "-plist", "-readonly", "-nobrowse", "-mountpoint", str(mount), str(package)),
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, timeout=120, check=False,
    )
    expect(attached.returncode == 0, f"hdiutil attach exited {attached.returncode}; mount-time license agreement: {agreement_status}")
    try:
        entities = plistlib.loads(attached.stdout)["system-entities"]
        expect(any(row.get("mount-point") == str(mount) for row in entities), "DMG did not mount at the requested path")
        source = mount / "MailCollect.app"
        expect((source / "Contents/Info.plist").is_file(), "mounted DMG does not contain the expected MailCollect.app")
        destination = scratch / source.name
        output("ditto", str(source), str(destination))
        contents = destination / "Contents"
        with (contents / "Info.plist").open("rb") as plist:
            info = plistlib.load(plist)
        expect(info["CFBundleShortVersionString"] == version and info["CFBundleExecutable"] == "mailcollect"
               and info["CFBundleIdentifier"] == "io.github.haroldz32.mailcollect", "macOS bundle identity/version differs")
        icon_name = info["CFBundleIconFile"]
        expect(Path(icon_name).name == icon_name and icon_name.endswith(".icns"), "expected a bundle ICNS name")
        signature = subprocess.run(("codesign", "-dv", "--verbose=4", str(destination)), text=True,
                                   capture_output=True, timeout=30, check=False)
        flags = re.findall(r"^(?:Signature|Authority|TeamIdentifier|Format)=.*$", signature.stderr, re.MULTILINE)
        yield Installed(contents / "MacOS", contents / "Resources/licenses", contents / "Resources" / icon_name,
                        {"install": "DMG verified, mounted read-only and app copied with ditto", "container": INSTALLER_KIND["macos"],
                         "architecture": architecture, "mountLicenseAgreement": agreement_status,
                          "bundleIdentifier": info["CFBundleIdentifier"],
                         "bundleBuildVersion": info["CFBundleVersion"], "applicationSignature": "\n".join(flags) or "unsigned"})
    finally:
        output("hdiutil", "detach", str(mount))


def pe_machine(package: Path) -> str:
    """Identify the architecture of the NSIS bootstrapper independently of its payload."""
    with package.open("rb") as data:
        header = data.read(64)
        expect(len(header) == 64 and header.startswith(b"MZ"), "installer has no PE header")
        data.seek(struct.unpack_from("<I", header, 60)[0])
        pe = data.read(6)
        expect(len(pe) == 6 and pe.startswith(b"PE\x00\x00"), "invalid installer PE signature")
        cpu = struct.unpack_from("<H", pe, 4)[0]
        machine = {0x14C: "x86", 0x8664: "x86_64", 0xAA64: "aarch64"}.get(cpu)
        expect(machine is not None, "unknown installer PE architecture")
    return {0x14C: "x86", 0x8664: "x86_64", 0xAA64: "aarch64"}[cpu]


def windows_metadata(path: Path) -> tuple[str, str]:
    """Read actual Windows file metadata and Authenticode status."""
    env = dict(os.environ, MC_RECEIPT_FILE=str(path))
    script = "(Get-Item -LiteralPath $env:MC_RECEIPT_FILE).VersionInfo.ProductVersion; (Get-AuthenticodeSignature -LiteralPath $env:MC_RECEIPT_FILE).Status"
    version, status = output("pwsh", "-NoProfile", "-NonInteractive", "-Command", script, env=env).splitlines()
    return version, status


def nsis_has_header(package: Path) -> bool:
    """Recognize the NSIS archive marker appended to the native PE stub."""
    marker = b"\xef\xbe\xad\xdeNullsoftInst"
    with package.open("rb") as data:
        previous = b""
        while block := data.read(1024 * 1024):
            joined = previous + block
            if marker in joined:
                return True
            previous = joined[-len(marker):]
    return False


@contextmanager
def nsis(package: Path, scratch: Path, version: str, architecture: str) -> Iterator[Installed]:
    """Run NSIS as the current user in runner scratch and uninstall afterward."""
    stub = pe_machine(package)
    expect(nsis_has_header(package), "PE lacks the NSIS installer header")
    product_version, signature = windows_metadata(package)
    expect(product_version == version, "Windows installer ProductVersion differs from workspace")
    destination = scratch / "installed"
    try:
        # NSIS requires an unquoted /D value as the final raw command-line argument.
        subprocess.run(f'"{package}" /S /NS /D={destination}', check=True, timeout=120)
        expect((destination / "uninstall.exe").is_file(), "NSIS did not install to runner scratch")
        yield Installed(destination, destination / "licenses", destination / "mailcollect.exe",
                        {"install": "NSIS silent current-user install", "container": INSTALLER_KIND["windows"],
                         "architecture": architecture, "bootstrapperArchitecture": stub, "authenticode": signature})
    finally:
        uninstaller = destination / "uninstall.exe"
        if uninstaller.is_file():
            subprocess.run(f'"{uninstaller}" /S _?={destination}', check=True, timeout=120)
            expect(not (destination / "mc-server.exe").exists(), "NSIS uninstaller left the service executable")
            if destination.exists():
                shutil.rmtree(destination)
