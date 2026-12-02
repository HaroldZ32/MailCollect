"""Identity and normalized fixture receipts for the T128 native sampling protocol."""

from datetime import timedelta
from hashlib import file_digest, sha256
import json
from pathlib import Path
import sqlite3

from fixture import ANCHOR, MAIL_COUNT, TASK_COUNT, fixed_date

HERE = Path(__file__).resolve().parent
SEED = {'mails': MAIL_COUNT, 'tasks': TASK_COUNT, 'utc': ANCHOR.strftime('%Y-%m-%dT%H:%M:%SZ')}
PROTOCOL = {
    'version': 't128-native-v1',
    'mailPages': 100,
    'listWarmups': 2,
    'listSamples': 20,
    'coldStarts': 5,
    'ganttDrag': 5,
    'ganttZoom': 5,
    'percentile': 'nearest-rank',
}
CONFIG = {
    'rustc': '1.99.0 (b940084d7 2026-09-28)',
    'target': 'x86_64-unknown-linux-gnu',
    'profile': 'dev',
    'defaultFeatures': True,
    'debug': 0,
    'incremental': False,
    'rendererOptLevel': 2,
}
ENV_KEYS = (
    'kernel', 'arch', 'cpu', 'visibleCpus', 'memory', 'xvfbScreen', 'viewport',
    'softwareRendering', 'python', 'sqlite', 'tesseract',
)
METHOD_INPUTS = {
    'METHOD.md': 'b991b05a2889a170ea3334a097d6e053712f0dc646ec4a87768ade52f4281a50',
    'fixture.py': '1b3902dee375d76c5b675c8e077ee70527a7ffd4a2ffa953294b341419a01c32',
    'gantt.py': '0580368eba5f2763c90fe2b541aebf6ca73a2bf99651dffd53aff5328c7f96fa',
    '../../../scripts/ui-evidence.sh': '14df5eebb46dac4a34b5bce75da57e6b6789ddea742b2a1a0e21cc6e4e58d014',
}


def file_sha(path: Path) -> str:
    with path.open('rb') as stream:
        return file_digest(stream, 'sha256').hexdigest()


def record_sha(value: list | dict) -> str:
    return sha256(json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=True).encode()).hexdigest()


def expected_mail_ids() -> list[str]:
    return [f'perf-mail-{index:05}' for index in range(MAIL_COUNT)]


def expected_task_ids() -> list[str]:
    return [f'perf-task-{index:04}' for index in range(TASK_COUNT)]


def expected_fixture() -> str:
    stamp = fixed_date()
    mail = [[id_, 'perf-inbox', f'fixture:{i:05}', f'PERF MAIL {i:05}',
             'Synthetic performance body', 'sender@example.invalid', fixed_date(timedelta(seconds=i)),
             stamp, stamp, stamp, 0] for i, id_ in enumerate(expected_mail_ids())]
    tasks = [[id_, f'PERF TASK {i:04}', 'me', 'window', 'confirmed', 'personal',
              f'perf-mail-{i:05}', fixed_date(timedelta(hours=6+i%7)),
              fixed_date(timedelta(hours=22+i%7)), 'UTC', stamp, stamp]
             for i, id_ in enumerate(expected_task_ids())]
    return record_sha({'mail': mail, 'tasks': tasks})


def actual_fixture(database: Path, account: str) -> str:
    """Fingerprint the seed that the actual measurement instances will copy."""
    with sqlite3.connect(database.as_uri()+'?mode=ro', uri=True) as conn:
        mail = conn.execute('''SELECT id,folder_id,remote_key,subject,body_text,from_email,sent_at,
            created_at,updated_at,extracted_at,is_read FROM messages WHERE account_id=? ORDER BY id''', (account,)).fetchall()
        tasks = conn.execute('''SELECT id,title,owner,kind,status,origin,source_message_id,start_at,
            window_end,timezone,created_at,updated_at FROM todos ORDER BY id''').fetchall()
    return record_sha({'mail': mail, 'tasks': tasks})


def native_mail_proof(events: list[dict]) -> dict:
    pages = [event for event in events if event['method']=='GET' and '/api/views/' in event['path']
             and '/messages' in event['path'] and event.get('ids')
             and str(event['ids'][0]).startswith('perf-mail-')]
    ids = [id_ for page in pages for id_ in page['ids'] if isinstance(id_,str)]
    unique = sorted(set(ids))
    return {'returnedRows':len(ids), 'uniqueRows':len(unique), 'pages':len(pages),
            'terminal':bool(pages and pages[-1]['cursor'] is None),
            'allSuccessful':bool(pages and all(page['status']==200 and 'ackNs' in page for page in pages)),
            'idsSha256':record_sha(unique)}


def native_task_proof(events: list[dict]) -> dict:
    pages = [event for event in events if event['method']=='GET' and event['path'].split('?')[0]=='/api/tasks'
             and event['status']==200 and len(event.get('ids',[]))==TASK_COUNT and 'ackNs' in event]
    ids = [id_ for id_ in pages[-1]['ids'] if isinstance(id_,str)] if pages else []
    unique = sorted(set(ids))
    return {'returnedRows':len(ids), 'uniqueRows':len(unique), 'idsSha256':record_sha(unique)}
