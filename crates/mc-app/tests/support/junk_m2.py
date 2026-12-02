"""Drive T74's native controls under Xvfb with an isolated local POP3 mirror.

The account is disabled to keep the synthetic mailbox local. Remote success and
rollback are covered by the mail-provider fixtures in mc-server.
"""

import ctypes as ctypes
import json
import os
from pathlib import Path
import secrets
import sqlite3
import subprocess
import sys
import tempfile
import time
from urllib.request import Request, urlopen

APP, SERVER, CAPTURE, TESSDATA, OUTPUT = map(lambda value: Path(value).resolve(), sys.argv[1:])
SUBJECT = '发票核对邮件'
ACCOUNT = 'work'
ACCOUNT_LABEL = '垃圾验收邮箱'
STAMP = '2026-11-11T00:00:00Z'


def eventually(label, operation):
    deadline = time.monotonic() + 14
    while time.monotonic() < deadline:
        value = operation()
        if value:
            return value
        time.sleep(0.1)
    raise AssertionError(f'{label} timed out')


def capture(name, *targets):
    subprocess.run(['python3', str(CAPTURE), str(OUTPUT / f'{name}.png'), str(TESSDATA), *targets],
                   check=True, timeout=30)


def click_at(x, y):
    # Capture verifies the neighboring labels first. Xvfb places this sole
    # 1440x900 window at (0,0), so adjacent buttons need no OCR line grouping.
    x11, xtest = ctypes.CDLL('libX11.so.6'), ctypes.CDLL('libXtst.so.6')
    pointer, integer, ulong = ctypes.c_void_p, ctypes.c_int, ctypes.c_ulong
    x11.XOpenDisplay.argtypes = [ctypes.c_char_p]
    x11.XOpenDisplay.restype = pointer
    connection = x11.XOpenDisplay(None)
    assert connection
    xtest.XTestFakeMotionEvent.argtypes = [pointer, integer, integer, integer, ulong]
    xtest.XTestFakeButtonEvent.argtypes = [pointer, ctypes.c_uint, integer, ulong]
    x11.XSync.argtypes = [pointer, integer]
    x11.XCloseDisplay.argtypes = [pointer]
    assert xtest.XTestFakeMotionEvent(connection, 0, x, y, 0)
    assert xtest.XTestFakeButtonEvent(connection, 1, 1, 0)
    assert xtest.XTestFakeButtonEvent(connection, 1, 0, 0)
    x11.XSync(connection, 0)
    x11.XCloseDisplay(connection)


OUTPUT.mkdir(parents=True, exist_ok=True)
with tempfile.TemporaryDirectory(prefix='mailcollect-junk-qa-') as directory:
    work = Path(directory)
    runtime = work / 'runtime'
    runtime.mkdir(mode=0o700)
    data = work / 'data'
    address = work / 'address'
    token = secrets.token_hex(24)
    env = {'PATH': os.environ['PATH'], 'HOME': directory, 'LANG': 'C.UTF-8', 'TZ': 'UTC',
           'MC_BIND': '127.0.0.1:0', 'MC_ADDR_FILE': str(address), 'MC_DATA_DIR': str(data),
           'MAILCOLLECT_TOKEN': token, 'DISPLAY': os.environ['DISPLAY'], 'XAUTHORITY': os.environ['XAUTHORITY'],
           'XDG_RUNTIME_DIR': str(runtime), 'WINIT_UNIX_BACKEND': 'x11', 'LIBGL_ALWAYS_SOFTWARE': '1'}
    with (work / 'server.log').open('wb') as log:
        server = subprocess.Popen([SERVER], cwd=work, env=env, stdout=log, stderr=subprocess.STDOUT)
    app = None
    try:
        host = eventually('server address', lambda: address.read_text().strip() if address.exists() else None)
        assert host.startswith('127.0.0.1:')

        def api(route, method='GET', body=None):
            request = Request(f'http://{host}/api{route}', data=json.dumps(body).encode() if body is not None else None,
                              method=method, headers={'Authorization': f'Bearer {token}', 'Content-Type': 'application/json'})
            with urlopen(request, timeout=4) as response:
                return json.load(response)

        assert api('/onboarding', 'PUT', {'skipped': True})['skipped']
        db = sqlite3.connect(data / 'mailcollect.sqlite')
        with db:
            db.execute('''INSERT INTO accounts(id,provider,label,email,config_json,enabled,created_at,updated_at)
                          VALUES('work','pop3',?,'owner@example.invalid',?,0,?,?)''',
                       (ACCOUNT_LABEL, '{"host":"127.0.0.1","port":"1","tls":"false"}', STAMP, STAMP))
            db.executemany('''INSERT INTO folders(id,account_id,path,name,role,unread_count,created_at,updated_at)
                              VALUES(?,'work',?,?,?,?,?,?)''',
                           [('inbox','INBOX','INBOX','inbox',1,STAMP,STAMP), ('junk','Junk Mail','Junk Mail','junk',0,STAMP,STAMP)])
            db.execute('''INSERT INTO messages(id,account_id,folder_id,remote_key,pop3_uidl,message_id,subject,
                        from_email,body_text,sent_at,created_at,updated_at)
                          VALUES('test','work','inbox','pop3:u1','u1','fixture-mid',?,'sample@example.invalid','这是合成邮件正文',?,?,?)''',
                       (SUBJECT, STAMP, STAMP, STAMP))
            db.execute('''INSERT INTO categories(id,name,created_at,updated_at) VALUES('test-category','验收分类',?,?)''', (STAMP, STAMP))
        db.close()
        response = api('/rules', 'POST', {'name': '发票规则', 'categoryId': 'test-category',
                                          'tree': {'kind': 'field', 'field': 'subject', 'op': 'contains', 'value': '发票'}})
        rule_id = response['rule']['id']
        with (work / 'app.log').open('wb') as log:
            app = subprocess.Popen([APP], cwd=work, env=dict(env, MC_API_URL=f'http://{host}', MC_APP_PAGE='inbox'),
                                   stdout=log, stderr=subprocess.STDOUT)

        capture('01-mark-in-inbox', SUBJECT, 'click:垃圾邮件')
        eventually('junk list', lambda: any(row['id'] == 'test' and row['isJunk'] for row in
                   api('/messages?accountId=work&folder=junk')['items']))
        capture('02-account-picker', 'click:所有账号')
        capture('03-select-account', f'click:{ACCOUNT_LABEL}')
        capture('04-select-junk-folder', ACCOUNT_LABEL, 'click:垃圾邮件')
        capture('05-open-junk-reader', 'click:发票核对邮件')
        capture('06-block-sender', '不是垃圾', 'click:阻止发件人')
        eventually('sender blocked', lambda: api('/messages/test')['senderBlocked'])
        capture('07-unblock-sender', '解除阻止')
        click_at(434, 330)
        eventually('sender unblocked', lambda: not api('/messages/test')['senderBlocked'])
        capture('08-mark-not-junk', 'click:不是垃圾')
        eventually('returned inbox', lambda: any(row['id'] == 'test' and not row['isJunk'] for row in
                   api('/messages?accountId=work&folder=inbox')['items']))
        capture('09-open-settings', 'click:设置')
        capture('10-general-settings', 'click:通用设置')
        capture('11-select-junk-rule', '自动标记垃圾邮件', 'click:发票规则')
        capture('12-save-junk-rule', 'click:保存垃圾邮件规则')
        eventually('rule saved', lambda: api('/settings/junk-rules')['ruleIds'] == [rule_id])
        print('PASS native mark/unmark, sender block/unblock, persisted rule opt-in', flush=True)
    except Exception:
        for name in ('app.log', 'server.log'):
            path = work / name
            if path.exists():
                print(path.read_text(errors='replace').replace(token, '[redacted]'), file=sys.stderr)
        raise
    finally:
        for child in (app, server):
            if child is not None and child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=8)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=5)
