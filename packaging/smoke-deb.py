#!/usr/bin/env python3
"""Check a genuinely installed MailCollect Debian package in a private X11 session."""
from __future__ import annotations

from ctypes import CDLL, Structure, Union, byref, c_char_p, c_int, c_long, c_ulong, c_void_p
import json
import os
from pathlib import Path
import re
import signal
import stat
import subprocess
import sys
import tempfile
import time
from urllib.error import HTTPError
from urllib.request import ProxyHandler, build_opener

from license_files import LICENSES


class ClientMessage(Structure):
    _fields_ = [("type", c_int), ("serial", c_ulong), ("send_event", c_int), ("display", c_void_p),
                ("window", c_ulong), ("message_type", c_ulong), ("format", c_int), ("data", c_long * 5)]


class XEvent(Union):
    _fields_ = [("client", ClientMessage), ("padding", c_long * 24)]


def close_window(window: int) -> None:
    x11 = CDLL("libX11.so.6")
    x11.XOpenDisplay.argtypes = [c_char_p]
    x11.XOpenDisplay.restype = c_void_p
    x11.XInternAtom.argtypes = [c_void_p, c_char_p, c_int]
    x11.XInternAtom.restype = c_ulong
    x11.XSendEvent.argtypes = [c_void_p, c_ulong, c_int, c_long, c_void_p]
    x11.XCloseDisplay.argtypes = [c_void_p]
    display = x11.XOpenDisplay(None)
    if not display:
        raise RuntimeError("X11 session is unavailable")
    try:
        message = XEvent()
        message.client = ClientMessage(33, 0, 1, display, window, x11.XInternAtom(display, b"WM_PROTOCOLS", 0),
                                       32, (c_long * 5)(x11.XInternAtom(display, b"WM_DELETE_WINDOW", 0)))
        if not x11.XSendEvent(display, window, 0, 0, byref(message)):
            raise RuntimeError("X11 could not request a normal close")
    finally:
        x11.XCloseDisplay(display)


def stdout(*args: str) -> str:
    return subprocess.check_output(args, text=True, timeout=5).strip()


def insist(holds: bool, description: str) -> None:
    if not holds:
        raise RuntimeError(description)


def main() -> None:
    insist(os.getuid() != 0 and bool(os.environ.get("DISPLAY")), "run as a non-root X11 user")
    version = stdout("dpkg-query", "-W", "-f=${Version}", "mailcollect")
    insist(stdout("dpkg-query", "-W", "-f=${Status}", "mailcollect") == "install ok installed", "package was not installed")
    insist(stdout("/usr/bin/mailcollect", "--version") == f"MailCollect {version}", "launcher and package version differ")
    for binary in ("mailcollect", "mc-app", "mc-server"):
        insist(os.access(Path("/usr/bin") / binary, os.X_OK), f"missing installed {binary}")
    files = [Path(entry) for entry in stdout("dpkg-query", "-L", "mailcollect").splitlines()]
    for file in ("mailcollect.desktop", "mailcollect.png", *LICENSES):
        insist(any(path.name == file and path.is_file() for path in files), f"missing installed {file}")
    opener = build_opener(ProxyHandler({}))
    with tempfile.TemporaryDirectory(prefix="mailcollect-installed-") as directory:
        workspace = Path(directory)
        runtime = workspace / "runtime"
        runtime.mkdir(mode=0o700)
        environment = {
            "PATH": "/usr/bin:/bin", "LANG": "C.UTF-8", "DISPLAY": os.environ["DISPLAY"],
            "XDG_DATA_HOME": str(workspace / "xdg-data"), "XDG_CONFIG_HOME": str(workspace / "config"),
            "XDG_CACHE_HOME": str(workspace / "cache"), "XDG_RUNTIME_DIR": str(runtime),
            "WINIT_UNIX_BACKEND": "x11", "LIBGL_ALWAYS_SOFTWARE": "1",
        }
        if auth := os.environ.get("XAUTHORITY"):
            environment["XAUTHORITY"] = auth
        legacy = workspace / ".data"
        legacy.mkdir()
        marker = legacy / "sentinel"
        marker.write_bytes(b"legacy storage is untouched\n")
        original = marker.stat()
        log = workspace / "launch.log"
        with log.open("wb") as sink:
            process = subprocess.Popen(["/usr/bin/mailcollect"], cwd=workspace, env=environment,
                                       stdout=sink, stderr=subprocess.STDOUT, start_new_session=True)
            try:
                deadline = time.monotonic() + 30
                address = None
                window = None
                while time.monotonic() < deadline and process.poll() is None:
                    address = re.search(r"mc-server listening on http://(127\.0\.0\.1:\d+)", log.read_text(errors="replace"))
                    window = re.search(r'^\s*(0x[0-9a-f]+) "MailCollect[^"\n]*":', stdout("xwininfo", "-root", "-tree"), re.M)
                    if address and window:
                        break
                    time.sleep(0.15)
                insist(address is not None and window is not None, f"installed window or loopback health missing: {log.read_text(errors='replace')}")
                base = f"http://{address[1]}"
                with opener.open(base + "/api/health", timeout=5) as response:
                    health = json.load(response)
                    insist(response.status == 200 and health["ok"] and health["accountCount"] == 0, "installed service health failed")
                try:
                    opener.open(base + "/api/profile", timeout=5).close()
                except HTTPError as error:
                    with error:
                        insist(error.code == 401 and json.load(error)["error"]["code"] == "unauthorized", "missing bearer rejection")
                else:
                    raise RuntimeError("installed service accepted an unauthenticated profile request")
                db = workspace / "xdg-data/mailcollect/mailcollect.sqlite"
                insist(db.is_file() and stat.S_IMODE(db.stat().st_mode) == 0o600, "expected private SQLite in XDG data")
                insist(marker.read_bytes() == b"legacy storage is untouched\n" and marker.stat().st_mtime_ns == original.st_mtime_ns,
                       "legacy directory changed")
                duplicate = subprocess.run(["/usr/bin/mailcollect"], cwd=workspace, env=environment,
                                           capture_output=True, text=True, timeout=5)
                insist(duplicate.returncode == 1 and "owns this data directory" in duplicate.stderr, "second launcher did not refuse the same data directory")
                close_window(int(window[1], 16))
                insist(process.wait(timeout=10) == 0, "installed desktop did not close normally")
                try:
                    opener.open(base + "/api/health", timeout=2).close()
                except OSError:
                    pass
                else:
                    raise RuntimeError("the launcher left its owned loopback service running")
                print(f"Installed MailCollect {version}; real X11 window, health 200, missing bearer 401")
                print("Private XDG SQLite 0600, legacy sentinel unchanged, duplicate launcher rejected, service gone on close")
            finally:
                if process.poll() is None:
                    os.killpg(process.pid, signal.SIGTERM)
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.wait(timeout=5)


if __name__ == "__main__":
    try:
        main()
    except (OSError, RuntimeError, subprocess.SubprocessError) as error:
        sys.exit(f"Installed Linux smoke: {error}")
