"""Drive the real iced app over loopback HTTP/SSE and a private D-Bus service."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import time
from collections.abc import Callable
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from queue import Queue
from threading import Event, Thread
from typing import Final
from urllib.parse import urlsplit

import dbus
import dbus.service
from dbus.mainloop.glib import DBusGMainLoop
from gi.repository import GLib

BUS_NAME: Final = "org.freedesktop.Notifications"
STAMP: Final = "2026-11-27T00:00:00Z"
TOKEN: Final = "native-notification-fixture"
EVENTS: Final[Queue[bytes]] = Queue()
REQUESTS: Final[Queue[str]] = Queue()
SETTINGS_SERVED: Final = Event()
STREAM_READY: Final = Event()


def inbox_account() -> dict[str, str | bool | None]:
    return {
        "id": "fixture-account", "provider": "imap", "label": "测试邮箱", "email": "user@example.test",
        "enabled": True, "hasSecret": True, "lastSyncAt": STAMP, "createdAt": STAMP, "syncState": "idle",
    }


def mail_detail() -> dict[str, object]:
    return {
        "message": {
            "id": "mail-newest", "accountId": "fixture-account", "uid": "3", "messageId": "mail@example.test",
            "fromName": "合成发件人", "fromEmail": "sender@example.test", "to": [], "cc": [],
            "subject": "测试邮件", "sentAt": STAMP, "createdAt": STAMP, "bodyText": "合成正文",
            "hasAttachments": False, "headers": {},
        },
        "body": {"text": "合成正文", "html": None}, "folder": "INBOX", "attachments": [],
        "categoryIds": [], "isRead": True,
    }


class Http(BaseHTTPRequestHandler):
    def log_message(self, fmt: str, *args: object) -> None:
        return

    def do_GET(self) -> None:
        if self.headers.get("Authorization") != f"Bearer {TOKEN}":
            self.send_json(401, {"error": {"code": "unauthorized", "message": "fixture token required"}})
            return
        REQUESTS.put(self.path)
        match urlsplit(self.path).path:
            case "/api/events":
                self.sse()
            case "/api/settings":
                self.send_json(200, {"settings": {"notificationsEnabled": True, "notificationSound": False}})
                SETTINGS_SERVED.set()
            case "/api/accounts":
                self.send_json(200, {"items": [inbox_account()]})
            case "/api/categories":
                self.send_json(200, {"items": []})
            case "/api/folders":
                self.send_json(200, {"items": [{"accountId": "fixture-account", "path": "INBOX", "role": "inbox", "unread": 4}]})
            case "/api/messages":
                self.send_json(200, {"items": [], "nextCursor": None})
            case "/api/messages/mail-newest":
                self.send_json(200, mail_detail())
            case _:
                self.send_json(404, {"error": {"code": "not_found", "message": "fixture mail missing"}})

    def sse(self) -> None:
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        self.wfile.write(b"retry: 3000\n\nevent: ready\ndata: {}\n\n")
        self.wfile.flush()
        STREAM_READY.set()
        while True:
            frame = EVENTS.get()
            if not frame:
                return
            self.wfile.write(frame)
            self.wfile.flush()

    def send_json(self, status: int, data: dict[str, object]) -> None:
        body = json.dumps(data).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)


class Notifications(dbus.service.Object):
    def __init__(self) -> None:
        super().__init__(dbus.service.BusName(BUS_NAME, bus=dbus.SessionBus()), "/org/freedesktop/Notifications")
        self.received: list[tuple[str, str, list[str], dict[str, object]]] = []

    @dbus.service.method(BUS_NAME, in_signature="", out_signature="as")
    def GetCapabilities(self) -> list[str]:
        return ["actions", "body", "body-markup", "sound"]

    @dbus.service.method(BUS_NAME, in_signature="", out_signature="ssss")
    def GetServerInformation(self) -> tuple[str, str, str, str]:
        return ("MailCollect fixture", "Local test", "1", "1.2")

    @dbus.service.method(BUS_NAME, in_signature="susssasa{sv}i", out_signature="u")
    def Notify(self, app: str, replace: int, icon: str, summary: str, body: str, actions: list[str], hints: dict[str, object], duration: int) -> int:
        assert app == "MailCollect"
        self.received.append((str(summary), str(body), list(actions), dict(hints)))
        return len(self.received)

    @dbus.service.method(BUS_NAME, in_signature="u", out_signature="")
    def CloseNotification(self, notification_id: int) -> None:
        return

    @dbus.service.signal(BUS_NAME, signature="us")
    def ActionInvoked(self, notification_id: int, action: str) -> None:
        return


def event(sequence: int, message: str, notify: bool | None) -> None:
    payload = {"accountId": "fixture-account", "id": message, "fromName": "合成发件人", "subject": "测试邮件"}
    if notify is not None:
        payload["notify"] = notify
    EVENTS.put(f"event: email\nid: e:{sequence}\ndata: {json.dumps(payload)}\n\n".encode())


def pump() -> None:
    context = GLib.MainContext.default()
    while context.pending():
        context.iteration(False)


def until(predicate: Callable[[], bool], app: subprocess.Popen[bytes], label: str, seconds: float = 12) -> None:
    end = time.monotonic() + seconds
    while time.monotonic() < end:
        pump()
        assert app.poll() is None, "desktop exited during native probe"
        if predicate():
            return
        time.sleep(0.02)
    raise AssertionError(label)


def window_title_contains(title: str) -> bool:
    result = subprocess.run(["xwininfo", "-root", "-tree"], capture_output=True, check=True, text=True)
    return f"MailCollect — {title}" in result.stdout


def main(binary: Path) -> None:
    DBusGMainLoop(set_as_default=True)
    native = Notifications()
    with ThreadingHTTPServer(("127.0.0.1", 0), Http) as http:
        thread = Thread(target=http.serve_forever, daemon=True)
        thread.start()
        env = {**os.environ, "MC_API_URL": f"http://127.0.0.1:{http.server_port}", "MAILCOLLECT_TOKEN": TOKEN, "MC_APP_PAGE": "inbox", "WGPU_BACKEND": "gl"}
        env.pop("MC_APP_OFFLINE", None)
        with subprocess.Popen([binary], env=env, stdin=subprocess.DEVNULL) as app:
            try:
                until(lambda: SETTINGS_SERVED.is_set() and STREAM_READY.is_set() and window_title_contains("收件箱"), app, "real desktop and settings ready")
                event(1, "mail-backfill", None)
                event(2, "mail-replay", False)
                wait_end = time.monotonic() + 2.25
                while time.monotonic() < wait_end:
                    pump()
                    time.sleep(0.02)
                assert not native.received, "backfill/replay triggered native notification"
                event(3, "mail-first", True)
                event(4, "mail-first", True)
                event(5, "mail-newest", True)
                until(lambda: len(native.received) == 1, app, "native D-Bus accepts one batched notification")
                summary, body, actions, hints = native.received[0]
                assert summary == "2 封新邮件"
                assert "合成发件人" in body and "测试邮件" in body
                assert actions == ["default", "打开邮件"]
                assert bool(hints["suppress-sound"])
                time.sleep(0.2)
                native.ActionInvoked(1, "default")
                until(lambda: window_title_contains("阅读"), app, "clicked notification opens existing reader window")
                paths: list[str] = []
                def read_request(path: str) -> bool:
                    while not REQUESTS.empty():
                        paths.append(REQUESTS.get_nowait())
                    return path in paths
                until(lambda: read_request("/api/messages/mail-newest"), app, "click must fetch the newest mail id over HTTP")
                event(6, "mail-deleted", True)
                until(lambda: len(native.received) == 2, app, "second native notification")
                time.sleep(0.2)
                native.ActionInvoked(2, "default")
                until(lambda: read_request("/api/messages/mail-deleted") and window_title_contains("收件箱"), app, "deleted notification opens account Inbox")
                assert any(path == "/api/folders?accountId=fixture-account" for path in paths)
                print("Linux native D-Bus: suppression, batching, sender/subject, silent preference, detail click and missing-mail fallback passed")
            finally:
                app.terminate()
                EVENTS.put(b"")
                http.shutdown()
                thread.join()


if __name__ == "__main__":
    main(Path(sys.argv[1]).resolve(strict=True))
