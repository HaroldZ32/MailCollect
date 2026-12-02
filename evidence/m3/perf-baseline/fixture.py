# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
# Run through scripts/perf-rust.sh. This module seeds only a private temporary store.
"""Deterministic mail and task fixture and transparent loopback HTTP recorder."""

from contextlib import contextmanager
from datetime import datetime, timedelta, timezone
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from threading import Thread
import json
import sqlite3
import time

MAIL_COUNT = 10_000
TASK_COUNT = 1_000
ANCHOR = datetime(2026, 11, 23, tzinfo=timezone.utc)


def fixed_date(delta: timedelta = timedelta()) -> str:
    return (ANCHOR + delta).isoformat(timespec='milliseconds').replace('+00:00','Z')


def seed_store(store: Path, account_id: str) -> None:
    """The released server creates/migrates the database before this setup step."""
    database = store/'mailcollect.sqlite'
    if not database.is_file():
        raise RuntimeError('expected an initialized synthetic database')
    stamp = fixed_date()
    with sqlite3.connect(database) as connection:
        connection.execute('PRAGMA foreign_keys=ON')
        connection.execute('''INSERT INTO folders(id,account_id,path,name,role,unread_count,total_count,created_at,updated_at)
                           VALUES ('perf-inbox',?,'INBOX','Inbox','inbox',?,?,?,?)''',
                           (account_id,MAIL_COUNT,MAIL_COUNT,stamp,stamp))
        connection.executemany('''INSERT INTO messages(id,account_id,folder_id,remote_key,subject,body_text,from_email,sent_at,
                               created_at,updated_at,extracted_at) VALUES (?,?,'perf-inbox',?,?,?,'sender@example.invalid',?,?,?,?)''',
                               [(f'perf-mail-{index:05}',account_id,f'fixture:{index:05}',f'PERF MAIL {index:05}',
                                 'Synthetic performance body',fixed_date(timedelta(seconds=index)),stamp,stamp,stamp)
                                for index in range(MAIL_COUNT)])
        connection.executemany('''INSERT INTO todos(id,title,owner,kind,status,origin,confidence,evidence_quote,evidence_verified,
                               source_message_id,start_at,window_end,timezone,time_confidence,created_at,updated_at)
                               VALUES (?,?,'me','window','confirmed','personal',1,'Synthetic performance body',1,?,?,?,'UTC',1,?,?)''',
                               [(f'perf-task-{index:04}',f'PERF TASK {index:04}',f'perf-mail-{index:05}',
                                 fixed_date(timedelta(hours=6+index%7)), fixed_date(timedelta(hours=22+index%7)),stamp,stamp)
                                for index in range(TASK_COUNT)])
        if connection.execute('PRAGMA foreign_key_check').fetchone():
            raise RuntimeError('synthetic fixture violated foreign keys')
    with sqlite3.connect(database) as connection:
        connection.execute('PRAGMA wal_checkpoint(TRUNCATE)')


@contextmanager
def record_http(upstream: str):
    """Keep request timing and selected response facts, without logging credentials."""
    host, port = upstream.rsplit(':',1)
    events = []

    class Handler(BaseHTTPRequestHandler):
        protocol_version = 'HTTP/1.1'

        def log_message(self, *_args) -> None:
            return

        def forward(self) -> None:
            stamp = time.monotonic_ns()
            headers = {k:v for k,v in self.headers.items() if k.lower() not in ('host','connection','accept-encoding')}
            body = self.rfile.read(int(self.headers.get('Content-Length','0'))) or None
            conn = HTTPConnection(host,int(port), timeout=180 if self.path.startswith('/api/events') else 10)
            try:
                conn.request(self.command,self.path,body=body,headers=headers)
                response = conn.getresponse()
                stream = self.path.startswith('/api/events') and response.status==200
                self.send_response(response.status)
                for name,value in response.getheaders():
                    if name.lower() not in ('content-length','transfer-encoding','connection','date','server'):
                        self.send_header(name,value)
                if stream:
                    self.send_header('Connection','close')
                    self.end_headers()
                    while chunk:=response.read1(65536):
                        self.wfile.write(chunk)
                        self.wfile.flush()
                    return
                data=response.read()
                event={'path':self.path,'method':self.command,'sentNs':stamp,'status':response.status}
                if ('/views/' in self.path and '/messages' in self.path) or self.path.startswith('/api/tasks'):
                    parsed=json.loads(data)
                    event.update(ids=[row.get('message',row).get('id') for row in parsed.get('items',[])],
                                 cursor=parsed.get('nextCursor'))
                    if self.command=='PATCH':
                        event['payload']=json.loads(body)
                        event['task']=parsed.get('task')
                elif self.path.startswith('/api/messages'):
                    parsed=json.loads(data)
                    event.update(ids=[row.get('id') for row in parsed.get('items',[])],cursor=parsed.get('nextCursor'))
                self.send_header('Content-Length',str(len(data)))
                self.end_headers()
                self.wfile.write(data)
                self.wfile.flush()
                event['ackNs']=time.monotonic_ns()
                events.append(event)
            except (ConnectionError,TimeoutError,ValueError):
                self.close_connection=True
            finally:
                conn.close()

        do_GET=do_POST=do_PATCH=do_PUT=do_DELETE=forward

    server=ThreadingHTTPServer(('127.0.0.1',0),Handler)
    thread=Thread(target=server.serve_forever,daemon=True)
    thread.start()
    try:
        yield f'http://127.0.0.1:{server.server_port}',events
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)
