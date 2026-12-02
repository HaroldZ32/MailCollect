"""Regression cases for T140. Candidate data here is test-only, not a benchmark."""

from copy import deepcopy
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

from perf_compare import EvidenceError, build_identity, compare, measurement_build, method_identity, read_reference, succeeded
from perf_identity import CONFIG, HERE, expected_fixture, expected_mail_ids, expected_task_ids, file_sha, record_sha

BASELINE = HERE/'baseline-final/report.json'
ENTRY = HERE/'../../../scripts/perf-rust.sh'
ARTIFACTS = {'mc-app':'1'*64,'mc-server':'2'*64}


class PerfComparison(unittest.TestCase):
    def setUp(self) -> None:
        self.ref = read_reference(BASELINE)
        self.report = deepcopy(self.ref.report)
        self.report.update(method=method_identity(), fixtureSha256=expected_fixture(), failures=[],
            binariesSha256=ARTIFACTS, coverage={
                'mail':{'idsSha256':record_sha(expected_mail_ids()), 'uniqueRows':10000, 'returnedRows':10000,
                        'allSuccessful':True, 'terminal':True, 'pages':100},
                'tasks':{'idsSha256':record_sha(expected_task_ids()), 'uniqueRows':1000,'returnedRows':1000},
            })
        self.report['gantt']['drag'] = [{'taskId':'perf-task-0000','httpStatus':200,'deltaSeconds':(-1)**(i+1),
            'ackMs':300,'ms':500} for i in range(5)]
        self.report['gantt']['zoom'] = [{'mode':'day' if i%2==0 else 'week','ms':500} for i in range(5)]
        self.scratch = tempfile.TemporaryDirectory()
        self.addCleanup(self.scratch.cleanup)
        self.work = Path(self.scratch.name)
        self.manifest = self.work/'INPUTS.sha256'
        self.manifest.write_text(f'{"0"*64}  Cargo.lock\n')
        self.receipt = self.work/'build.json'
        self.receipt_data = {'schemaVersion':1,'configuration':deepcopy(CONFIG),'inputsSha256':file_sha(self.manifest),
            'cargoLockSha256':'0'*64, 'binariesSha256':ARTIFACTS, 'inputManifest':self.manifest.name}
        self.receipt.write_text(json.dumps(self.receipt_data))
        self.report['build'] = build_identity(self.receipt,ARTIFACTS)

    def test_exact_historical_reference_accepts_distinct_candidate_binary_hashes(self) -> None:
        gates = compare(self.report,self.ref)
        self.assertTrue(succeeded(self.report,gates))
        self.assertEqual(gates['scroll']['baselineP95Ms'],523.051766)
        self.assertEqual(gates['select']['baselineP95Ms'],685.729155)
        self.assertEqual(gates['scroll']['limitMs'],601.5095309)
        self.assertEqual(gates['select']['limitMs'],788.58852825)
        self.assertNotEqual(self.report['binariesSha256'],self.ref.report['binariesSha256'])
        self.assertFalse(self.ref.report['benchmarks']['drag'])

    def test_t140_wrong_coverage_seed_and_empty_samples_exit_nonzero(self) -> None:
        corrupt = deepcopy(self.ref.report)
        corrupt['seed'].update(mails=9999,utc='2025-01-01T00:00:00Z')
        for metric in ('scroll','select'):
            corrupt['list'][metric]['samplesMs'] = []
        bad = self.work/'corrupted.json'
        bad.write_text(json.dumps(corrupt))
        candidate = self.work/'candidate.json'
        candidate.write_text(json.dumps(self.report))
        with patch.dict('os.environ',{'MC_PERF_BUILD_RECEIPT':str(self.receipt)}):
            valid = subprocess.run(['bash',str(ENTRY),'compare',str(candidate),str(BASELINE)],capture_output=True,text=True,check=False)
            changed = subprocess.run(['bash',str(ENTRY),'compare',str(candidate),str(bad)],capture_output=True,text=True,check=False)
        self.assertEqual(valid.returncode,0,valid.stderr)
        self.assertEqual(changed.returncode,1)
        self.assertIn('baseline SHA-256',changed.stderr)

    def test_candidate_report_corruption_detects_all_comparison_boundaries(self) -> None:
        cases = [
            ('seed','mails',9999,'seed UTC'),
            ('seed','utc','2025-01-01','seed UTC'),
            ('method','samplerSha256','0'*64,'method/protocol'),
            ('environment','visibleCpus',8,'visibleCpus'),
            ('build','configuration',dict(CONFIG,profile='release'),'build config'),
            ('build','binariesSha256',self.ref.report['binariesSha256'],'binary pair'),
            ('build','inputsSha256','missing','inputsSha256'),
        ]
        for group,key,new,reason in cases:
            with self.subTest(key=key):
                result = deepcopy(self.report)
                result[group][key]=new
                with self.assertRaisesRegex(EvidenceError,reason):
                    compare(result,self.ref)
        for proof in ['mail','tasks']:
            with self.subTest(proof=proof):
                result=deepcopy(self.report)
                result['coverage'][proof]['uniqueRows']-=1
                with self.assertRaisesRegex(EvidenceError,'pagination proof|Gantt response'):
                    compare(result,self.ref)
        result=deepcopy(self.report)
        result['fixtureSha256']='0'*64
        with self.assertRaisesRegex(EvidenceError,'fingerprint'):
            compare(result,self.ref)

    def test_candidate_samples_require_valid_counts_and_exact_recomputed_percentile(self) -> None:
        for key,value,reason in [
            ('warmupsMs',[1],'requires 2'),
            ('samplesMs',[1]*19,'requires 20'),
            ('samplesMs',[1]*21,'requires 20'),
            ('samplesMs',[True]+[1]*19,'finite positive'),
            ('samplesMs',[0]+[1]*19,'finite positive'),
            ('samplesMs',[float('inf')]+[1]*19,'finite positive'),
            ('samplesMs',[float('nan')]+[1]*19,'finite positive'),
            ('p95Ms',1,'nearest-rank'),
        ]:
            with self.subTest(key=key, value=value):
                candidate=deepcopy(self.report)
                candidate['list']['scroll'][key]=value
                with self.assertRaisesRegex(EvidenceError,reason):
                    compare(candidate,self.ref)
        candidate=deepcopy(self.report)
        candidate['list']['scroll']['samplesMs']=[10]*18+[600,10_000]
        candidate['list']['scroll']['p95Ms']=600
        self.assertEqual(compare(candidate,self.ref)['scroll']['candidateP95Ms'],600)

    def test_exact_absolute_limits_and_missing_actions_remain_failures(self) -> None:
        candidate=deepcopy(self.report)
        candidate['gantt']['zoom'][0]['ms']=500.001
        candidate['gantt']['drag'][0].pop('ackMs')
        candidate['coldStart'][0]['serverAndAppMs']=5000
        gates=compare(candidate,self.ref)
        self.assertFalse(any(gates[name] for name in ('drag','zoom','cold')))
        self.assertFalse(succeeded(candidate,gates))
        candidate=deepcopy(self.report)
        candidate['failures']=[{'gantt':'process exit'}]
        self.assertFalse(succeeded(candidate,compare(candidate,self.ref)))

    def test_original_binary_pair_derives_build_provenance_without_a_receipt(self) -> None:
        with patch.dict('os.environ', {}, clear=True):
            build = measurement_build(self.ref.report['binariesSha256'], self.ref)
            self.assertEqual(build['cargoLockSha256'], self.ref.build['cargoLockSha256'])
            with self.assertRaisesRegex(EvidenceError, 'unrecognized binary pair'):
                measurement_build(ARTIFACTS, self.ref)

    def test_build_receipt_binds_manifest_and_cargo_lock(self) -> None:
        self.manifest.write_text('changed manifest')
        with self.assertRaisesRegex(EvidenceError,'manifest SHA-256 mismatch'):
            build_identity(self.receipt,ARTIFACTS)
        self.receipt_data['inputsSha256']=file_sha(self.manifest)
        self.receipt.write_text(json.dumps(self.receipt_data))
        with self.assertRaisesRegex(EvidenceError,'recorded Cargo.lock'):
            build_identity(self.receipt,ARTIFACTS)
