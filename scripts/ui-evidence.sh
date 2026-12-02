#!/usr/bin/env bash
set -euo pipefail

usage() {
  printf '%s\n' \
    'Usage: scripts/ui-evidence.sh [integrated-checkout]' \
    '       scripts/ui-evidence.sh --check-tools' \
    'Requires Linux, Rust/Cargo, Node.js, Xvfb/xauth/xwininfo, libX11/libXtst,' \
    'software GL, Python 3.11+ with Pillow ImageGrab, Noto Sans CJK, and Tesseract chi_sim.' \
    'Set UI_EVIDENCE_TESSDATA if chi_sim.traineddata is in a custom directory.' \
    'Set CARGO_TARGET_DIR to reuse an existing Cargo target directory.' \
    'Evidence is written beneath evidence/m1/ui/ beside this script.'
}

case "${1:-}" in
  -h|--help) usage; exit 0 ;;
  --check-tools) check_only=1 ;;
  -*) usage >&2; exit 2 ;;
  *) check_only=0 ;;
esac
if (( $# > 1 )); then usage >&2; exit 2; fi

for tool in cargo git node xvfb-run Xvfb xauth xwininfo python3 tesseract; do
  if ! command -v "$tool" >/dev/null; then
    printf 'ui-evidence: missing %s\n' "$tool" >&2
    exit 1
  fi
done
ocr_args=()
if [[ -n "${UI_EVIDENCE_TESSDATA:-}" ]]; then
  UI_EVIDENCE_TESSDATA="$(realpath -e -- "$UI_EVIDENCE_TESSDATA")"
  export UI_EVIDENCE_TESSDATA
  ocr_args=(--tessdata-dir "$UI_EVIDENCE_TESSDATA")
fi
ocr_languages="$(tesseract --list-langs "${ocr_args[@]}")"
if ! grep -Fxq chi_sim <<< "$ocr_languages"; then
  printf 'ui-evidence: install Tesseract chi_sim or set UI_EVIDENCE_TESSDATA\n' >&2
  exit 1
fi

script_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd -P)"
if (( check_only )); then
  source_root="$script_root"
  target_dir=""
else
  source_root="$(cd "${1:-$script_root}" && pwd -P)"
  target_dir="$(realpath -m -- "${CARGO_TARGET_DIR:-$source_root/target}")"
  if [[ ! -f "$source_root/scripts/fixtures/rust-smoke-mail.mjs" ]]; then
    printf 'ui-evidence: integrated checkout is missing the T69 loopback IMAP fixture\n' >&2
    exit 1
  fi
fi

unset DISPLAY XAUTHORITY
exec xvfb-run -a -s '-screen 0 1600x1000x24 -nolisten tcp' \
  python3 - "$check_only" "$source_root" "$target_dir" "$script_root/evidence/m1/ui" <<'PY'
import csv
import ctypes as xlib
import hashlib
import io
import json
import os
import re
import secrets
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from contextlib import contextmanager
from datetime import datetime, timezone
from pathlib import Path

from PIL import Image, ImageGrab, ImageOps


VIEWPORT = (1440, 900)
SUBJECT = "中文测试邮件"
PAGES = {
    'composer': ('composer', [('收件人',), ('主题',), ('验收邮箱',)]),
    'tasks': ('tasks', [('没有待办', '我的待办', '回到邮件')]),
    'timeline': ('timeline', [('时间线上还没有待办', '打开待办', '今天')]),
    'settings': ('settings', [('个人档案',), ('保存档案', '当前档案')]),
}
OFFLINE = ('正在重连本地服务', '离线模式', '本地服务未连接', '无法连接本地服务')
PANIC = re.compile(r'panicked at|panic occurred|fatal runtime error', re.I)


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def wait_for(label, check, seconds=20):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        result = check()
        if result is not None:
            return result
        time.sleep(0.2)
    raise RuntimeError(f'timed out waiting for {label}')


def command(args, **kwargs):
    return subprocess.check_output(args, text=True, timeout=10, **kwargs)


def digest(path):
    with path.open('rb') as data:
        return hashlib.file_digest(data, 'sha256').hexdigest()


def source_identity(source):
    git = ['git', '-C', str(source)]
    revision = command(git + ['rev-parse', 'HEAD']).strip()
    paths = subprocess.check_output(git + [
        'ls-files', '-z', '--cached', '--others', '--exclude-standard', '--',
        'Cargo.toml', 'Cargo.lock', 'rust-toolchain.toml', 'crates', 'assets',
        'scripts/fixtures/rust-smoke-mail.mjs',
    ]).split(b'\0')
    fingerprint = hashlib.sha256()
    for name in sorted(set(paths) - {b''}):
        path = source / os.fsdecode(name)
        if path.is_symlink():
            entry = 'link:' + os.readlink(path)
        else:
            entry = digest(path) if path.is_file() else 'missing'
        fingerprint.update(name + b'\0' + os.fsencode(entry) + b'\0')
    return {'gitHead': revision, 'rustSourcesSha256': fingerprint.hexdigest()}


def binding(library, name, result, *arguments):
    bind = getattr(library, name)
    bind.restype = result
    bind.argtypes = arguments
    return bind


class XClientMessage(xlib.Structure):
    _fields_ = [('type', xlib.c_int), ('serial', xlib.c_ulong),
                ('send_event', xlib.c_int), ('display', xlib.c_void_p),
                ('window', xlib.c_ulong), ('message_type', xlib.c_ulong),
                ('format', xlib.c_int), ('data', xlib.c_long * 5)]


class XEvent(xlib.Union):
    _fields_ = [('client', XClientMessage), ('pad', xlib.c_long * 24)]


class Display:
    def __init__(self):
        self.name = os.environ['DISPLAY']
        require(re.fullmatch(r':\d+(?:\.\d+)?', self.name), 'expected private local Xvfb display')
        x11 = xlib.CDLL('libX11.so.6')
        xtst = xlib.CDLL('libXtst.so.6')
        pointer, integer, ulong = xlib.c_void_p, xlib.c_int, xlib.c_ulong
        connect = binding(x11, 'XOpenDisplay', pointer, xlib.c_char_p)
        self.connection = connect(self.name.encode())
        require(self.connection, 'could not open Xvfb display')
        self.flush = binding(x11, 'XFlush', integer, pointer)
        self.atom = binding(x11, 'XInternAtom', ulong, pointer, xlib.c_char_p, integer)
        self.send = binding(x11, 'XSendEvent', integer, pointer, ulong, integer,
                            xlib.c_long, xlib.POINTER(XEvent))
        self.motion = binding(xtst, 'XTestFakeMotionEvent', integer, pointer,
                              integer, integer, integer, ulong)
        self.button = binding(xtst, 'XTestFakeButtonEvent', integer, pointer,
                              xlib.c_uint, integer, ulong)

    def window(self):
        tree = command(['xwininfo', '-root', '-tree'])
        matches = re.findall(
            r'^\s*(0x[\da-f]+) "MailCollect[^"\n]*":.*? (\d+)x(\d+)\+\d+\+\d+\s+\+(-?\d+)\+(-?\d+)\s*$',
            tree, re.M,
        )
        if not matches:
            return None
        require(len(matches) == 1, 'expected exactly one MailCollect window on Xvfb')
        win, width, height, left, top = matches[0]
        require((int(width), int(height)) == VIEWPORT, 'unexpected MailCollect window size')
        return int(win, 16), int(left), int(top)

    def click(self, window, x, y):
        _, left, top = window
        require(self.motion(self.connection, 0, left + x, top + y, 0), 'XTest motion failed')
        for press in (1, 0):
            require(self.button(self.connection, 1, press, 0), 'XTest click failed')
        self.flush(self.connection)

    def close(self, window):
        event = XEvent()
        event.client.type = 33  # ClientMessage
        event.client.display = self.connection
        event.client.window = window[0]
        event.client.message_type = self.atom(self.connection, b'WM_PROTOCOLS', 0)
        event.client.format = 32
        event.client.data[0] = self.atom(self.connection, b'WM_DELETE_WINDOW', 0)
        require(self.send(self.connection, window[0], 0, 0, xlib.byref(event)), 'X11 close failed')
        self.flush(self.connection)

    def grab(self, window):
        _, left, top = window
        width, height = VIEWPORT
        return ImageGrab.grab(bbox=(left, top, left + width, top + height), xdisplay=self.name)


def ocr(image, start_x):
    # Exclude sidebar navigation so it cannot satisfy a page or body assertion.
    crop = image.crop((start_x, 0, image.width, image.height)).convert('L')
    crop = crop.resize((crop.width * 2, crop.height * 2), Image.Resampling.LANCZOS)
    args = ['tesseract', 'stdin', 'stdout', '-l', 'chi_sim', '--psm', '11']
    if tessdata := os.getenv('UI_EVIDENCE_TESSDATA'):
        args += ['--tessdata-dir', tessdata]
    image_bytes = io.BytesIO()
    crop.save(image_bytes, format='PNG')
    # A custom model directory need not contain Tesseract's optional tsv config.
    args += ['-c', 'tessedit_create_tsv=1', '-c', 'tessedit_create_txt=0']
    result = subprocess.run(args, input=image_bytes.getvalue(),
                            capture_output=True, check=True, timeout=10)
    lines = {}
    words = csv.DictReader(io.StringIO(result.stdout.decode()), delimiter='\t')
    require(words.fieldnames and 'level' in words.fieldnames, 'Tesseract did not produce TSV')
    for word in words:
        if word['level'] == '5' and word['text']:
            key = (word['block_num'], word['par_num'], word['line_num'])
            lines.setdefault(key, []).append(word)
    return [
        (re.sub(r'\s+', '', ''.join(word['text'] for word in words)),
         start_x + (int(words[0]['left']) + int(words[0]['width']) // 2) // 2,
         (int(words[0]['top']) + int(words[0]['height']) // 2) // 2)
        for words in lines.values()
    ]


def region_ocr(image, bounds):
    crop = image.crop(bounds).convert('L')
    crop = ImageOps.autocontrast(crop.resize((crop.width * 3, crop.height * 3), Image.Resampling.LANCZOS))
    args = ['tesseract', 'stdin', 'stdout', '-l', 'chi_sim', '--psm', '7']
    if tessdata := os.getenv('UI_EVIDENCE_TESSDATA'):
        args += ['--tessdata-dir', tessdata]
    image_bytes = io.BytesIO()
    crop.save(image_bytes, format='PNG')
    result = subprocess.run(args, input=image_bytes.getvalue(), capture_output=True, check=True, timeout=10)
    return re.sub(r'\s+', '', result.stdout.decode())


def capture(display, app, stage, label, groups, *, online=False, start_x=230, keep_failure=False):
    last_lines = []
    last_frame = None

    def save_frame(image, hits):
        path = stage / f'{label}.png'
        image.save(path, format='PNG')
        with Image.open(path) as saved:
            require(saved.format == 'PNG' and saved.size == VIEWPORT, f'{label}: invalid PNG')
            saved.verify()
        return {'file': path.name, 'sha256': digest(path), 'ocr': hits}

    def find_frame():
        nonlocal last_frame
        require(app.poll() is None, f'iced exited while capturing {label}: {app.returncode}')
        window = display.window()
        if window is None:
            return None
        image = display.grab(window)
        require(image.size == VIEWPORT, f'{label}: cropped capture dimensions are wrong')
        last_frame = (window, image)
        if image.getcolors(128) is not None:
            return None
        lines = ocr(image, start_x)
        last_lines[:] = [text for text, _, _ in lines]
        if label == 'composer':
            # The account label shares a line with a Latin address. Read only
            # the Chinese sender pixels so OCR does not assign it a Latin script.
            last_lines.append(region_ocr(image, (321, 246, 391, 273)))
        if online and any(marker in text for marker in OFFLINE for text in last_lines):
            return None
        hits = [next((term for term in group if any(term in text for text in last_lines)), None)
                for group in groups]
        if any(hit is None for hit in hits):
            return None
        print(f'ui-evidence: {label} {VIEWPORT[0]}x{VIEWPORT[1]} OCR {hits}', flush=True)
        return save_frame(image, hits), window, lines

    try:
        return wait_for(f'{label} with visible text {groups}', find_frame, seconds=30)
    except RuntimeError as error:
        failure = f'{error}; last content OCR: {last_lines[:25]}'
        if not keep_failure or app.poll() is not None or last_frame is None:
            raise RuntimeError(failure) from error
        window, image = last_frame
        report = save_frame(image, [])
        report['failure'] = failure
        print(f'ui-evidence: {failure}', file=sys.stderr, flush=True)
        return report, window, []


@contextmanager
def process(args, env, cwd, log):
    with log.open('wb') as output:
        child = subprocess.Popen(args, cwd=cwd, env=env, stdout=output, stderr=output)
        try:
            yield child
        finally:
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=5)
            require(not PANIC.search(log.read_text(errors='replace')), f'{log.stem} panic in process log')


def request(base, token, method, route, body=None):
    data = json.dumps(body).encode() if body is not None else None
    req = urllib.request.Request(base + route, data=data, method=method,
                                 headers={'Authorization': f'Bearer {token}',
                                          'Content-Type': 'application/json'})
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    try:
        with opener.open(req, timeout=3) as reply:
            return json.load(reply)
    except urllib.error.HTTPError as error:
        raise RuntimeError(f'{method} {route} returned HTTP {error.code}') from error


def ready_file(path, child):
    require(child.poll() is None, f'fixture process exited early: {child.returncode}')
    if path.is_file():
        content = path.read_text().strip()
        if content:
            return content
    return None


def run(source, target, output, display, *, build=True):
    app = target / 'debug/mc-app'
    server = target / 'debug/mc-server'
    snapshot = source_identity(source)
    print(f'ui-evidence: source {snapshot}', flush=True)
    if build:
        subprocess.run(['cargo', 'build', '--locked', '--target-dir', str(target),
                        '-p', 'mc-server', '-p', 'mc-app'], cwd=source, check=True)
        require(snapshot == source_identity(source), 'Rust source changed during build')
    binaries = {binary.name: digest(binary) for binary in (app, server)}
    print(f'ui-evidence: binaries {binaries}', flush=True)
    with tempfile.TemporaryDirectory(prefix='mailcollect-ui-evidence-') as work_dir:
        work = Path(work_dir)
        stage = work / 'captures'
        stage.mkdir()
        runtime = work / 'runtime'
        runtime.mkdir(mode=0o700)
        addr = work / 'addr'
        fixture_info = work / 'fixture'
        token = secrets.token_hex(24)
        env = {
            'PATH': os.environ['PATH'], 'LANG': 'C.UTF-8', 'HOME': str(work),
            'XDG_DATA_HOME': str(work / 'data'), 'XDG_CONFIG_HOME': str(work / 'config'),
            'XDG_CACHE_HOME': str(work / 'cache'), 'XDG_STATE_HOME': str(work / 'state'),
            'XDG_RUNTIME_DIR': str(runtime), 'DISPLAY': display.name,
            'XAUTHORITY': os.environ['XAUTHORITY'], 'WINIT_UNIX_BACKEND': 'x11',
            'LIBGL_ALWAYS_SOFTWARE': '1', 'WGPU_BACKEND': 'gl', 'RUST_BACKTRACE': '1',
            'MC_ADDR_FILE': str(addr), 'MC_DATA_DIR': str(work / 'server-data'),
            'MC_BIND': '127.0.0.1:0', 'MAILCOLLECT_TOKEN': token,
        }
        fixture = '''
import {writeFileSync, renameSync} from 'node:fs';
import {startImap, mailboxUser, imapPassword, inboxText} from './scripts/fixtures/rust-smoke-mail.mjs';
const [path, subject] = process.argv.slice(1);
const listener = await startImap({subjects:[subject, '项目进度通知']});
writeFileSync(`${path}.tmp`, JSON.stringify({port: listener.port, mailboxUser, imapPassword, inboxText}));
renameSync(`${path}.tmp`, path);
'''
        shots = {}

        @contextmanager
        def desktop(page):
            require(display.window() is None, 'prior iced window still present')
            with process([str(app)], dict(env, MC_APP_PAGE=page), work, work / f'{page}.log') as client:
                yield client
                require(client.poll() is None, f'iced exited unexpectedly: {client.returncode}')
                window = display.window()
                require(window is not None, 'iced window vanished')
                display.close(window)
                require(client.wait(timeout=10) == 0, 'iced did not exit cleanly')

        def shot(client, name, groups, **options):
            shots[name], window, lines = capture(display, client, stage, name, groups, **options)
            return window, lines

        with process([str(server)], env, work, work / 'server.log') as backend:
            address = wait_for('the Rust server address', lambda: ready_file(addr, backend))
            require(re.fullmatch(r'127\.0\.0\.1:[1-9]\d*', address), 'server was not bound to loopback')
            base = 'http://' + address

            def api(method, route, body=None):
                return request(base, token, method, '/api' + route, body)

            def health():
                try:
                    return api('GET', '/health')
                except urllib.error.URLError:
                    require(backend.poll() is None, 'mc-server exited during health check')
                    return None

            require(wait_for('HTTP health', health).get('status') == 'ok', 'unhealthy Rust server')
            require(api('GET', '/accounts')['items'] == [], 'fresh data dir has an account')
            require(api('GET', '/messages')['items'] == [], 'fresh data dir has a message')
            require(api('PUT', '/onboarding', {'skipped': True}).get('skipped'), 'onboarding skip not persisted')
            with desktop('inbox') as client:
                shot(client, 'empty', [('尚无账号', '没有账号', '没有邮件', '暂无邮件', '还没有邮箱',
                                         '连接邮箱账号', '没有可显示的邮件', '当前没有邮件')], online=True)

            with process(['node', '--input-type=module', '-e', fixture, str(fixture_info), SUBJECT],
                         env, source, work / 'imap.log') as upstream:
                mailbox = json.loads(wait_for('loopback IMAP fixture', lambda: ready_file(fixture_info, upstream)))
                api('PUT', '/profile', {'displayName': '视觉验收', 'aliases': [],
                                        'emails': [mailbox['mailboxUser']], 'timezone': 'Asia/Shanghai'})
                result = api('POST', '/accounts', {
                    'provider': 'imap', 'label': '验收邮箱', 'email': mailbox['mailboxUser'],
                    'secret': mailbox['imapPassword'],
                    'config': {'host': '127.0.0.1', 'port': str(mailbox['port']), 'tls': 'false',
                               'timeoutMs': '1500', 'retries': '0'},
                })
                account_id = result['account']['id']
                require(api('POST', '/sync', {'accountId': account_id}).get('jobId'), 'no sync job ID')

                def mail_row():
                    rows = api('GET', '/messages')['items']
                    return next((row for row in rows if row['subject'] == SUBJECT), None)

                row = wait_for('the synchronized Chinese message in INBOX', mail_row, seconds=30)
                body = api('GET', '/messages/' + row['id'])['body']
                require(mailbox['inboxText'] in body['text'], 'HTTP body does not match the Chinese fixture')
                body_check = re.sub(r'[^\u4e00-\u9fff]', '', mailbox['inboxText'])
                require(len(body_check) >= 6, 'fixture body must provide a Chinese OCR phrase')
                with desktop('inbox') as client:
                    window, lines = shot(client, 'main', [(SUBJECT,)], online=True)
                    _, x, y = next(line for line in lines if SUBJECT in line[0])
                    display.click(window, x, y)
                    shot(client, 'reader', [(SUBJECT,), (body_check,),
                                            ('返回收件箱', '安全视图', '回复全部')], online=True)

                for label, (page, groups) in PAGES.items():
                    with desktop(page) as client:
                        shot(client, label, groups, online=True, keep_failure=True)
                require(backend.poll() is None, 'mc-server exited before the offline check')
                with desktop('inbox') as client:
                    # Wait for real messages before stopping the server so a loading frame
                    # cannot count as proof of the cached offline state.
                    shot(client, 'online-before-stop', [(SUBJECT,)], online=True)
                    stage.joinpath(shots.pop('online-before-stop')['file']).unlink()
                    backend.terminate()
                    backend.wait(timeout=8)
                    host, port = address.split(':')
                    with socket.socket() as probe:
                        probe.settimeout(2)
                        require(probe.connect_ex((host, int(port))) != 0,
                                'Rust server still accepts connections')
                    shot(client, 'offline', [OFFLINE, ('重试连接', '重试'), (SUBJECT,)],
                         keep_failure=True)

        require(len({shot['sha256'] for shot in shots.values()}) == len(shots), 'duplicate screenshots')
        require(binaries == {binary.name: digest(binary) for binary in (app, server)},
                'Cargo artifacts changed during capture')
        require(snapshot == source_identity(source), 'Rust source changed during capture')
        now = datetime.now(timezone.utc)
        failures = [name for name, shot in shots.items() if 'failure' in shot]
        result = {'capturedAt': now.isoformat(), 'source': snapshot, 'binariesSha256': binaries,
                  'cargoBuildInThisRun': build, 'captureChecks': 'FAIL' if failures else 'PASS',
                  'viewport': list(VIEWPORT), 'serverHealth': 'ok', 'seed': 'local IMAP through Rust HTTP sync',
                  'offline': 'loopback server stopped and port unreachable',
                  'applicationExits': '0; no Rust panic marker', 'pages': shots}
        (stage / 'report.json').write_text(json.dumps(result, ensure_ascii=False, indent=2) + '\n')
        output.mkdir(parents=True, exist_ok=True)
        with tempfile.TemporaryDirectory(prefix='.staging-', dir=output) as pending:
            publish = Path(pending) / 'run'
            shutil.copytree(stage, publish)
            destination = output / now.strftime('run-%Y%m%dT%H%M%S-%fZ')
            publish.rename(destination)
        print(f'ui-evidence: archived {len(shots)} PNGs and report.json in {destination}', flush=True)
        require(not failures, 'capture checks failed: ' + ', '.join(failures))


try:
    check_only, source, target, output = sys.argv[1:]
    display = Display()
    require(ImageGrab.grab(xdisplay=display.name).size == (1600, 1000), 'Xvfb capture probe failed')
    if check_only == '1':
        require(display.motion(display.connection, 0, 0, 0, 0), 'XTest input probe failed')
        display.flush(display.connection)
        print('ui-evidence: Xvfb, X11, XTest, Pillow capture and Tesseract chi_sim available')
    else:
        run(Path(source), Path(target), Path(output), display)
except (OSError, RuntimeError, KeyError, ValueError, subprocess.SubprocessError) as error:
    print(f'ui-evidence: {error}', file=sys.stderr)
    sys.exit(1)
PY
