# /// script
# requires-python = ">=3.11"
# dependencies = []
# ///
# python3 evidence/m3/perf-baseline/security-http.py MC_SERVER OUTPUT_JSON
"""Check local permissions, redaction and inert HTML using only synthetic data."""

from email.message import EmailMessage
from email.policy import SMTP
from pathlib import Path
from secrets import token_hex
from tempfile import TemporaryDirectory
from urllib.error import HTTPError
from urllib.request import ProxyHandler, Request, build_opener
import hashlib
import json
import os
import re
import stat
import subprocess
import sys
import time


def run(binary: Path, output: Path, m3: bool = False) -> None:
    marker='t128-synthetic-'+token_hex(12)
    token=token_hex(24)
    client=build_opener(ProxyHandler({}))
    with TemporaryDirectory(prefix='mailcollect-security-') as temporary:
        work=Path(temporary)
        addr=work/'address'
        store=work/'data'
        env={'HOME':temporary,'PATH':os.environ['PATH'],'LANG':'C.UTF-8','XDG_DATA_HOME':str(work/'xdg'),
             'MC_DATA_DIR':str(store),'MC_ADDR_FILE':str(addr),'MC_BIND':'127.0.0.1:0','MAILCOLLECT_TOKEN':token}
        log=work/'server.log'
        with log.open('wb') as stream:
            child=subprocess.Popen([str(binary)],cwd=work,env=env,stdout=stream,stderr=stream)
            try:
                deadline=time.monotonic()+8
                while time.monotonic()<deadline and not addr.is_file():
                    if child.poll() is not None:raise RuntimeError('test server exited')
                    time.sleep(.04)
                address=addr.read_text().strip()
                if not re.fullmatch(r'127\.0\.0\.1:[1-9]\d*',address):raise RuntimeError('expected private loopback')

                def http(method,route,body=None,*,expected=200,authorization=True,content_type='application/json'):
                    headers={'Content-Type':content_type}
                    if authorization:headers['Authorization']='Bearer '+token
                    payload=body if isinstance(body,bytes) else json.dumps(body).encode() if body is not None else None
                    req=Request('http://'+address+'/api'+route,data=payload,method=method,headers=headers)
                    try:
                        with client.open(req,timeout=8) as reply: code,raw=reply.status,reply.read()
                    except HTTPError as error:code,raw=error.code,error.read()
                    if code!=expected:raise RuntimeError(f'{method} {route.split("?")[0]}: expected {expected}, got {code}')
                    if marker.encode() in raw or token.encode() in raw:raise RuntimeError('fixture secret appeared in HTTP response')
                    return json.loads(raw)

                http('GET','/accounts',expected=401,authorization=False)
                account=http('POST','/accounts',{'provider':'imap','label':'Synthetic security receipt','email':'account@example.invalid',
                      'secret':marker,'config':{'host':'127.0.0.1','port':'1','tls':'false','retries':'0'},'send':{'smtpPassword':marker}},expected=201)['account']
                http('PATCH','/accounts/'+account['id'],{'enabled':False})
                http('GET','/accounts')
                http('GET','/sync/changes')
                eml=EmailMessage(policy=SMTP)
                eml['From']='sender@example.invalid';eml['To']='account@example.invalid';eml['Subject']='T128 inert markup'
                eml['Date']='Mon, 23 Nov 2026 00:00:00 +0000';eml['Message-ID']='<inert@fixture.invalid>'
                eml.set_content('Plain body')
                eml.add_alternative('<p>Allowed text</p><script type="application/json">"inert-marker"</script>',subtype='html')
                boundary=b't128-security-multipart'
                body=b'--'+boundary+b'\r\nContent-Disposition: form-data; name="accountId"\r\n\r\n'+account['id'].encode()+b'\r\n'
                body+=b'--'+boundary+b'\r\nContent-Disposition: form-data; name="files"; filename="inert.eml"\r\nContent-Type: message/rfc822\r\n\r\n'+eml.as_bytes()+b'\r\n--'+boundary+b'--\r\n'
                local=http('POST','/io/eml',body,expected=201,content_type='multipart/form-data; boundary='+boundary.decode())['items'][0]
                positive=http('GET','/messages/'+local['id']+'/local')['body']['html']
                if 'Allowed text' not in positive or 'inert-marker' in positive or '<script' in positive:
                    raise RuntimeError('inert HTML did not round trip through whitelist sanitizer')
                result={'serverSha256':hashlib.sha256(binary.read_bytes()).hexdigest(),'loopback':True,'unauthenticated':401,
                        'httpChangeLogSecretAbsent':True,'safeHtmlRoundTrip':True,'phase':'M3' if m3 else 'M2'}
                if m3:
                    fresh_head=http('GET','/sync/changes')['head']
                    for scheme in ('pgp','smime'):
                        http('GET','/keys/'+scheme,expected=401,authorization=False)
                        if http('GET','/keys/'+scheme)['items']!=[]:raise RuntimeError('fresh key manager not empty')
                        invalid=(b'--'+boundary+b'\r\nContent-Disposition: form-data; name="file"; filename="plain.txt"\r\n'
                                 b'Content-Type: text/plain\r\n\r\nThis is a plain synthetic reading fixture.\r\n--'+boundary+b'--\r\n')
                        http('POST','/keys/'+scheme+'/import',invalid,expected=400,
                             content_type='multipart/form-data; boundary='+boundary.decode())
                        if http('GET','/keys/'+scheme)['items']!=[]:raise RuntimeError('invalid plain material changed key store')
                    http('GET','/extensions',expected=401,authorization=False)
                    hooks=http('GET','/extensions/hooks')
                    if any(hooks.get(name) for name in ('commands','columns','transforms')):
                        raise RuntimeError('fresh extension store unexpectedly exposed hooks')
                    http('POST','/extensions/missing.synthetic/commands/local/run',{},expected=404)
                    if http('GET','/sync/changes')['head']!=fresh_head:raise RuntimeError('failed M3 operations changed journal')
                    result.update(invalidPlainKeyMaterialRejected=['pgp','smime'],uninstalledHookRejected=True,negativeWritesAbsent=True)
            finally:
                child.terminate()
                try: child.wait(timeout=8)
                except subprocess.TimeoutExpired:child.kill();child.wait(timeout=5)
        key=store/'secret.key'
        if not key.is_file():raise RuntimeError('expected initialized private key file absent')
        if stat.S_IMODE(key.stat().st_mode)!=0o600:raise RuntimeError('unexpected main key file permissions')
        if any(marker.encode() in file.read_bytes() for file in store.rglob('*') if file.is_file()):
            raise RuntimeError('fixture secret appeared as clear text in temporary store')
        if marker.encode() in log.read_bytes() or token.encode() in log.read_bytes():raise RuntimeError('fixture secret appeared in service log')
        result.update(keyMode='0600',cleartextAbsentFromStoreAndLog=True)
    output.write_text(json.dumps(result,indent=2)+'\n')


if __name__=='__main__':
    run(Path(sys.argv[1]).resolve(),Path(sys.argv[2]).resolve(),m3='--m3' in sys.argv[3:])
