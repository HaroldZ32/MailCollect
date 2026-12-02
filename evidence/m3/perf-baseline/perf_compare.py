"""Validate native evidence, then compare only the two relative list metrics."""

from dataclasses import dataclass
from hashlib import sha256
import json
import os
from pathlib import Path
import re
import sys

from perf_identity import CONFIG, ENV_KEYS, HERE, METHOD_INPUTS, PROTOCOL, SEED, expected_fixture, expected_mail_ids, expected_task_ids, file_sha, record_sha

LEGACY_REPORT = 'f8b4f2d992232b92e4650befaef3b8dd1869d292765eebcb3ba2d0cde8d700f4'
LEGACY_BINARIES = {
    'mc-app': 'efb6a7a3c7b9e2b57cabee0166e4f859fb89c5edb7c0d5bb02b2c0a89de38857',
    'mc-server': 'bd91247ef80c8d64910d44d8875fdfb0940a9c5134ce3c4e95df6945c37128cb',
}
LEGACY_INPUTS = 'c5a47169985cc8869b03129d1205519da47b61e439d2b98a2f1e58ed55e934d2'
LEGACY_LOCK = 'a09ab96d0fedd2c6b694eb98107e9572ac72b03693f25d9cf893e4c50bc89046'
SAMPLER = 'd5ebc3c6c19c06303a4cf339d7f12cf5cc739972a88bb2eb1902e70822cdc7f3'
METRICS = ('scroll', 'select')


class EvidenceError(ValueError):
    """A supplied report is incompatible, incomplete, or corrupt."""


def need(condition: bool, reason: str) -> None:
    if not condition:
        raise EvidenceError(reason)


def mapping(value, label: str) -> dict:
    need(isinstance(value, dict), f'{label} must be an object')
    return value


def duration(value) -> bool:
    return type(value) in (int, float) and 0 < value < float('inf')


def hash_string(value) -> bool:
    return isinstance(value, str) and re.fullmatch('[0-9a-f]{64}', value) is not None


def exact(value, expected) -> bool:
    # JSON equality retains the distinction between true, 1, and 1.0.
    return json.dumps(value, sort_keys=True) == json.dumps(expected, sort_keys=True)


def load(raw: bytes, label: str) -> dict:
    def unique(pairs):
        collected = {}
        for name, value in pairs:
            need(name not in collected, f'{label} contains a duplicate JSON key: {name}')
            collected[name] = value
        return collected

    def invalid(constant):
        raise EvidenceError(f'{label} contains non-finite value {constant}')

    try:
        return mapping(json.loads(raw, object_pairs_hook=unique, parse_constant=invalid), label)
    except (UnicodeError, json.JSONDecodeError) as error:
        raise EvidenceError(f'{label} is not valid UTF-8 JSON') from error


def method_identity() -> dict:
    for relative, expected in METHOD_INPUTS.items():
        need(file_sha(HERE/relative)==expected, f'method input digest differs: {relative}')
    code = (HERE/'measure.py').read_bytes()
    sampler = sha256(code[code.index(b'def bounds('):code.index(b'def run(')]).hexdigest()
    need(sampler==SAMPLER, 'native sampling functions differ from the accepted protocol')
    return {'inputs': METHOD_INPUTS, 'samplerSha256': sampler, 'protocol': PROTOCOL}


def build_identity(receipt: Path, binaries: dict) -> dict:
    raw = receipt.read_bytes()
    body = load(raw, 'candidate build receipt')
    build = validate_build(body, binaries)
    manifest_path = body.get('inputManifest')
    need(isinstance(manifest_path,str) and bool(manifest_path), 'build receipt inputManifest is required')
    manifest = (receipt.parent / manifest_path).read_bytes()
    need(sha256(manifest).hexdigest()==build['inputsSha256'], 'build input manifest SHA-256 mismatch')
    entries = re.findall(rb'^([0-9a-f]{64}) [ *](?:\./)?Cargo\.lock$', manifest, re.M)
    need(entries == [build['cargoLockSha256'].encode()], 'build input manifest must pin exactly the recorded Cargo.lock')
    return {**build, 'receiptSha256': sha256(raw).hexdigest()}


def validate_build(value: dict, binaries: dict) -> dict:
    need(exact(value.get('schemaVersion'),1), 'build receipt schemaVersion must be 1')
    need(exact(value.get('configuration'),CONFIG), 'build config differs from the accepted dev/profile/target/features')
    need(hash_string(value.get('inputsSha256')), 'build receipt inputsSha256 is invalid')
    need(hash_string(value.get('cargoLockSha256')), 'build receipt cargoLockSha256 is invalid')
    need(set(binaries)==set(LEGACY_BINARIES) and all(hash_string(value) for value in binaries.values()), 'binary identity is invalid')
    need(exact(value.get('binariesSha256'),binaries), 'build receipt does not bind the measured binary pair')
    return {key:value[key] for key in ('schemaVersion','configuration','inputsSha256','cargoLockSha256','binariesSha256')}


@dataclass(frozen=True, slots=True)
class Reference:
    raw_sha256: str
    report: dict
    build: dict


def measurement_build(binaries: dict, reference: Reference) -> dict:
    configured = os.getenv('MC_PERF_BUILD_RECEIPT')
    if configured:
        return build_identity(Path(configured), binaries)
    need(exact(binaries, LEGACY_BINARIES), 'MC_PERF_BUILD_RECEIPT is required for an unrecognized binary pair')
    return {**reference.build, 'receiptSha256': reference.raw_sha256}


def read_reference(path: Path) -> Reference:
    raw = path.read_bytes()
    digest = sha256(raw).hexdigest()
    need(digest==LEGACY_REPORT, 'baseline SHA-256 does not match the accepted original T128 M2 report')
    report = load(raw, 'baseline report')
    need(exact(report.get('binariesSha256'),LEGACY_BINARIES), 'baseline binary hashes differ from T96 provenance')
    need(exact(report.get('seed'),SEED), 'baseline fixture size or timestamp differs from T128')
    check_list(report, 'baseline')
    need(exact(mapping(report.get('gantt'),'baseline gantt').get('taskRows'),SEED['tasks']), 'baseline task count differs from T128')
    build = {'schemaVersion':1, 'configuration':CONFIG, 'inputsSha256':LEGACY_INPUTS,
             'cargoLockSha256':LEGACY_LOCK, 'binariesSha256':LEGACY_BINARIES}
    return Reference(digest,report,build)


def check_list(report: dict, label: str) -> dict[str, float]:
    mail = mapping(report.get('list'), f'{label} list')
    pages = mapping(mail.get('pagination'), f'{label} pagination')
    need(exact(pages.get('rows'),SEED['mails']) and exact(pages.get('pages'),PROTOCOL['mailPages'])
         and duration(pages.get('elapsedMs')), f'{label} pagination must contain all 10,000 distinct mails in 100 completed pages')
    values = {}
    for name in METRICS:
        series = mapping(mail.get(name), f'{label} {name}')
        for key, count in [('warmupsMs',PROTOCOL['listWarmups']), ('samplesMs',PROTOCOL['listSamples'])]:
            raw = series.get(key)
            need(isinstance(raw,list) and len(raw)==count and all(duration(sample) for sample in raw),
                 f'{label} {name}.{key} requires {count} finite positive samples')
        samples = series['samplesMs']
        rank = (95*len(samples)+99)//100
        p95 = sorted(samples)[rank-1]
        need(duration(series.get('p95Ms')) and series['p95Ms']==p95, f'{label} {name} p95Ms disagrees with nearest-rank raw samples')
        values[name] = p95
    return values


def check_coverage(report: dict) -> None:
    proofs = mapping(report.get('coverage'), 'candidate observed coverage')
    mail = {'returnedRows':SEED['mails'], 'uniqueRows':SEED['mails'], 'pages':PROTOCOL['mailPages'],
            'terminal':True, 'allSuccessful':True, 'idsSha256':record_sha(expected_mail_ids())}
    tasks = {'returnedRows':SEED['tasks'], 'uniqueRows':SEED['tasks'], 'idsSha256':record_sha(expected_task_ids())}
    need(exact(proofs.get('mail'),mail), 'candidate native pagination proof is incomplete, duplicated or has unexpected mail IDs')
    need(exact(proofs.get('tasks'),tasks), 'candidate native Gantt response did not contain 1,000 distinct fixture IDs')
    need(exact(mapping(report.get('gantt'),'candidate gantt').get('taskRows'),SEED['tasks']), 'candidate did not confirm 1,000 drawable tasks')


def absolute(report: dict) -> dict[str, bool]:
    cold = report.get('coldStart')
    gantt = mapping(report.get('gantt'),'candidate gantt')
    def cold_valid(sample) -> bool:
        return isinstance(sample,dict) and duration(sample.get('serverAndAppMs')) and duration(sample.get('appOnlyMs')) \
            and 0 < sample['appOnlyMs'] <= sample['serverAndAppMs'] < 5000 and isinstance(sample.get('visibleSubject'),str) \
            and 'PERFMAIL09999' in sample['visibleSubject'] and 'error' not in sample
    def zoom_valid(index: int, sample: dict) -> bool:
        return sample.get('mode')==('day' if index%2==0 else 'week')
    def drag_valid(index: int, sample: dict) -> bool:
        delta = sample.get('deltaSeconds')
        return exact(sample.get('httpStatus'),200) and duration(sample.get('ackMs')) and sample['ackMs']<=sample['ms'] \
            and type(delta) in (int,float) and 0 < delta*(-1 if index%2==0 else 1) < float('inf') \
            and isinstance(sample.get('taskId'),str) and re.fullmatch('perf-task-0[0-9]{3}',sample['taskId']) is not None
    gates = {'cold':isinstance(cold,list) and len(cold)==PROTOCOL['coldStarts'] and all(cold_valid(sample) for sample in cold)}
    for name, check in [('drag',drag_valid),('zoom',zoom_valid)]:
        series = gantt.get(name)
        gates[name] = isinstance(series,list) and len(series)==5 and all(isinstance(sample,dict) and 'error' not in sample
            and duration(sample.get('ms')) and sample['ms']<=500 and check(index,sample) for index,sample in enumerate(series))
    if gates['drag']:
        gates['drag'] = len({sample['taskId'] for sample in gantt['drag']})==1
    return gates


def compare(report: dict, reference: Reference | None) -> dict:
    gates = absolute(report)
    need(exact(report.get('seed'),SEED), 'candidate fixture size or seed UTC differs from T128')
    need(report.get('fixtureSha256')==expected_fixture(), 'candidate normalized seeded database fingerprint differs')
    need(exact(report.get('method'),method_identity()), 'candidate method/protocol/input digests differ from T128')
    check_coverage(report)
    after = check_list(report,'candidate')
    if reference is None:
        return {**gates, 'listCoverage':True}
    build = mapping(report.get('build'), 'candidate build receipt')
    need(hash_string(build.get('receiptSha256')), 'candidate build receipt digest is missing')
    validate_build(build, mapping(report.get('binariesSha256'),'candidate binaries'))
    host = mapping(report.get('environment'),'candidate environment')
    base = reference.report['environment']
    mismatches = [key for key in ENV_KEYS if not exact(host.get(key),base[key])]
    need(not mismatches, 'candidate host or measurement environment differs: '+', '.join(mismatches))
    before = check_list(reference.report, 'baseline')
    gates = {**gates, 'sameEnvironment':True}
    for name in METRICS:
        limit = max(before[name]*1.15, before[name]+16.7)
        gates[name] = {'limitMs':limit, 'baselineP95Ms':before[name], 'candidateP95Ms':after[name], 'pass':after[name]<=limit}
    return gates


def succeeded(report: dict, gates: dict) -> bool:
    return exact(report.get('failures'),[]) and all(value if isinstance(value,bool) else value['pass'] for value in gates.values())


def main() -> int:
    if len(sys.argv)!=3:
        print('Usage: perf-rust.sh compare CANDIDATE_REPORT M2_BASELINE_JSON', file=sys.stderr)
        return 2
    try:
        candidate = load(Path(sys.argv[1]).read_bytes(), 'candidate report')
        reference = read_reference(Path(sys.argv[2]))
        build = measurement_build(mapping(candidate.get('binariesSha256'), 'candidate binaries'), reference)
        need(exact(candidate.get('build'), build), 'candidate report does not match the supplied build receipt')
        gates = compare(candidate, reference)
    except (EvidenceError,OSError,RecursionError) as error:
        print(f'not comparable: {error}',file=sys.stderr)
        return 1
    print(json.dumps(gates))
    return int(not succeeded(candidate,gates))


if __name__ == '__main__':
    raise SystemExit(main())
