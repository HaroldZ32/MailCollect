// Run from the repository root: node crates/mc-server/tests/http/compose-eml.mjs <mc-server>
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { mkdtemp, readFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { setTimeout as wait } from 'node:timers/promises';
import { startImap, startSmtp, inboxSubject, mailboxUser, imapPassword, smtpPassword } from '../../../../scripts/fixtures/rust-smoke-mail.mjs';

const binary = resolve(process.argv[2]);
const prefix = resolve(tmpdir(),'mc-compose-eml-');
const scratch = await mkdtemp(prefix);
const token = randomUUID();
const dbPath = join(scratch,'data','mailcollect.sqlite');
let server;
let imap;
let smtp;
let base;
let launch = 0;

async function startServer() {
  const addressPath = join(scratch,`address-${++launch}`);
  const child = spawn(binary,[],{stdio:'ignore',env:{...process.env,MC_DATA_DIR:join(scratch,'data'),MC_BIND:'127.0.0.1:0',MC_ADDR_FILE:addressPath,MAILCOLLECT_TOKEN:token}});
  server = {child,closed:once(child,'close')};
  for (let i=0;i<150;i++) {
    const address = await readFile(addressPath,'utf8').catch(()=>null);
    if (address && /^127\.0\.0\.1:\d+$/.test(address)) { base = `http://${address}/api`; return; }
    assert.equal(child.exitCode,null);
    await wait(20);
  }
  assert.fail('server never reported loopback address');
}
async function stopServer() {
  if (!server) return;
  const {child,closed} = server;
  server = undefined;
  child.kill();
  await closed;
}
async function api(method,path,status,body,auth=true) {
  const headers = new Headers();
  if (auth) headers.set('Authorization',`Bearer ${token}`);
  if (body !== undefined && !(body instanceof FormData)) headers.set('Content-Type','application/json');
  const result = await fetch(`${base}${path}`,{method,headers,signal:AbortSignal.timeout(9000),body:body instanceof FormData ? body : body === undefined ? undefined : JSON.stringify(body)});
  const bytes = Buffer.from(await result.arrayBuffer());
  if (status === null) assert([200,201].includes(result.status));
  else assert.equal(result.status,status,`${method} ${path}: ${bytes.toString('utf8',0,300)}`);
  const json = result.headers.get('content-type')?.startsWith('application/json') ? JSON.parse(bytes) : undefined;
  if (result.status>=400) assert.deepEqual(Object.keys(json),['error']);
  assert(!bytes.includes(token),'API token echoed');
  return {json,bytes,headers:result.headers,status: result.status};
}
const get = (path,status=200) => api('GET',path,status);
const makeEml = (subject) => Buffer.from([
  'From: Fixture <fixture@example.invalid>', 'To: Me <me@example.invalid>', 'Message-ID: <stable@example.invalid>',
  'Date: Fri, 27 Nov 2026 12:00:00 +0000',`Subject: ${subject}`, 'X-Private-Header: retained only raw', 'MIME-Version: 1.0',
  'Content-Type: multipart/mixed; boundary="outer-fixture"','','--outer-fixture',
  'Content-Type: multipart/alternative; boundary="alt-fixture"','','--alt-fixture','Content-Type: text/plain; charset=utf-8','','Plain fixture body',
  '--alt-fixture','Content-Type: text/html; charset=utf-8','','<p>HTML <strong>fixture</strong></p><img src="https://fixture.invalid/pixel"><script>active</script>',
  '--alt-fixture--','--outer-fixture','Content-Type: application/octet-stream','Content-Disposition: attachment; filename="fixture.bin"',
  'Content-Transfer-Encoding: base64','','AA0Kgf8=','--outer-fixture','Content-Type: image/png','Content-ID: <image>','Content-Disposition: inline; filename="image.png"',
  'Content-Transfer-Encoding: base64','','AQID','--outer-fixture--','',
].join('\r\n'));
const upload = (account, files, status, folder) => {
  const form = new FormData();
  form.set('accountId',account);
  if (folder) form.set('folderId',folder);
  files.forEach((bytes,index)=>form.append('files',new Blob([bytes],{type:'message/rfc822'}),`fixture-${index}.eml`));
  return api('POST','/io/eml',status,form);
};
async function createAccount(label,email,config,send) {
  return (await api('POST','/accounts',201,{provider:'imap',label,email,config,secret:imapPassword,send})).json.account;
}
function db(callback) {
  const connection=new DatabaseSync(dbPath);
  try { return callback(connection); } finally { connection.close(); }
}
function rawFor(id) {
  return db((conn)=>conn.prepare('SELECT content FROM message_mime WHERE message_id=?').get(id)?.content);
}
async function eventual(read) {
  for (let i=0;i<100;i++) { const result=await read(); if (result) return result; await wait(50); }
  assert.fail('expected state never appeared');
}
function checkDownload(response,mime) {
  assert.equal(response.headers.get('content-type'),mime);
  assert.equal(response.headers.get('x-content-type-options'),'nosniff');
  assert.equal(response.headers.get('cache-control'),'private, no-store');
  assert.match(response.headers.get('content-disposition'),/^attachment; filename=/);
}

try {
  await startServer();
  const receiver = await createAccount('offline A','offline-a@example.invalid',{}, {signatureHtml:'<strong>HTML A</strong><img src="https://fixture.invalid/pixel">'});
  const another = await createAccount('offline B','offline-b@example.invalid',{}, {signature:'Text B'});
  assert.equal(receiver.send,null);
  assert.equal(receiver.signatureHtml,'<strong>HTML A</strong>');
  assert.equal(another.signatureHtml,undefined);
  await api('PATCH',`/accounts/${receiver.id}`,400,{send:{signatureHtml:'x'.repeat(16*1024+1)}});
  await api('PATCH',`/accounts/${receiver.id}`,200,{enabled:false,config:{host:'127.0.0.1'}});
  await api('PATCH',`/accounts/${another.id}`,200,{enabled:false});
  const accountById = async (id) => (await get('/accounts')).json.items.find((item)=>item.id===id);
  assert.equal((await accountById(receiver.id)).signatureHtml,'<strong>HTML A</strong>');
  const firstMime=makeEml('Offline imported original');
  const nextMime=makeEml('Same Message-ID, distinct bytes');
  await get('/messages/unknown/eml',404);
  await api('POST','/io/eml/export',401,{ids:['unknown']},false);
  assert.equal((await upload(receiver.id,[firstMime,Buffer.from('not mail')],400)).json.error.code,'invalid_input');
  assert.equal((await get(`/messages?accountId=${receiver.id}`)).json.items.length,0);
  const malformed = Buffer.from('From: <me@example.invalid>\r\nContent-Type: application/octet-stream\r\nContent-Transfer-Encoding: base64\r\n\r\n===INVALID!==');
  await upload(receiver.id,[firstMime,malformed],400);
  const {items:[one,duplicate,two]} = (await upload(receiver.id,[firstMime,firstMime,nextMime],201)).json;
  assert.deepEqual(duplicate,{...one,duplicate:true});
  assert.notEqual(one.id,two.id);
  const [{id:other,folderId:foreign}] = (await upload(another.id,[firstMime],201)).json.items;
  assert.notEqual(other,one.id);
  const concurrent = makeEml('Concurrent original');
  const imports = await Promise.all([upload(another.id,[concurrent],null),upload(another.id,[concurrent],null)]);
  assert.deepEqual(imports.map((result)=>result.status).sort(),[200,201]);
  assert.equal(imports[0].json.items[0].id,imports[1].json.items[0].id);
  await upload(receiver.id,[firstMime],404,foreign);
  await upload('unknown',[firstMime],404);
  const target = db((conn)=>{
    conn.prepare("INSERT INTO folders(id,account_id,path,name,role,created_at,updated_at) VALUES('fixture-archive',?,'Archive','Archive','archive','2026-01-01','2026-01-01')").run(receiver.id);
    return 'fixture-archive';
  });
  const beforeMove=(await upload(receiver.id,[firstMime],200,target)).json.items[0];
  assert.deepEqual(beforeMove,{...one,duplicate:true});
  await api('POST',`/messages/${one.id}/move`,404,{folder:foreign});
  await api('POST',`/messages/${one.id}/move`,200,{folder:target});
  assert.equal((await upload(receiver.id,[firstMime],200)).json.items[0].folderId,target);
  await api('PATCH',`/messages/${one.id}`,200,{isRead:true});
  const list=(await get(`/messages?accountId=${receiver.id}&folder=Archive`)).json.items;
  assert.equal(list[0].source,'localEml');
  assert.equal(list[0].isRead,true);
  const detail=(await get(`/messages/${one.id}/local`)).json;
  assert.equal(detail.body.text.trim(),'Plain fixture body');
  assert.match(detail.body.html,/<strong>fixture<\/strong>/);
  assert.doesNotMatch(detail.body.html,/fixture\.invalid|script|active/);
  assert.equal(detail.attachments.length,1);
  const attachment=detail.attachments[0];
  const bytes=await get(`/messages/${one.id}/local/attachments/${attachment.id}`);
  checkDownload(bytes,'application/octet-stream');
  assert.deepEqual(bytes.bytes,Buffer.from([0,13,10,129,255]));
  await get(`/messages/${other}/local/attachments/${attachment.id}`,404);
  await get(`/messages/${one.id}/attachments`,502);
  const exact=await get(`/messages/${one.id}/eml`);
  checkDownload(exact,'message/rfc822');
  assert.equal(exact.headers.get('x-mailcollect-eml-source'),'original');
  assert.deepEqual(exact.bytes,firstMime);
  const batch=await api('POST','/io/eml/export',200,{ids:[two.id,one.id,two.id]});
  const multipart=batch.bytes.toString();
  assert.match(batch.headers.get('content-type'),/^multipart\/mixed; boundary=/);
  assert.equal((multipart.match(/X-MailCollect-Eml-Source: original/g)||[]).length,2);
  assert(multipart.indexOf('Subject: Same Message-ID')<multipart.indexOf('Subject: Offline imported'));
  assert(multipart.includes(firstMime.toString()) && multipart.includes(nextMime.toString()));
  await api('POST','/io/eml/export',404,{ids:[one.id,'absent']});
  const changes = (await get('/sync/changes?limit=2000')).bytes.toString();
  assert.doesNotMatch(changes,/X-Private-Header|retained only raw|AA0Kgf8=/);
  console.log('PASS atomic multipart validation, account isolation, concurrent/digest dedupe, local moves, attachment bytes, exact export and no raw changelog');

  imap=await startImap();
  smtp=await startSmtp(scratch);
  const config={host:'127.0.0.1',port:String(imap.port),tls:'false',retries:'0',timeoutMs:'1200',caFile:smtp.caFile};
  const settings={smtpHost:'127.0.0.1',smtpPort:smtp.port,smtpSecure:true,smtpUser:mailboxUser,smtpPassword};
  const alpha=await createAccount('Sender A',mailboxUser,config,{...settings,signature:'Alpha text',signatureHtml:'<em>Alpha markup</em>'});
  const beta=await createAccount('Sender B','beta@example.invalid',config,{...settings,signatureHtml:'<strong>Beta markup</strong>'});
  await api('POST','/sync',200,{accountId:alpha.id});
  const provider=await eventual(async()=> (await get(`/messages?accountId=${alpha.id}`)).json.items.find((item)=>item.subject===inboxSubject));
  await get(`/messages/${provider.id}/local`,404);
  const original=await eventual(()=>rawFor(provider.id));
  const secondProvider=await eventual(async()=> (await get(`/messages?accountId=${alpha.id}`)).json.items.find((item)=>item.id!==provider.id));
  const secondOriginal=await eventual(()=>rawFor(secondProvider.id));
  assert.deepEqual((await get(`/messages/${provider.id}/eml`)).bytes,Buffer.from(original));
  db((conn)=>conn.prepare('DELETE FROM message_mime WHERE message_id=?').run(provider.id));
  assert.deepEqual((await get(`/messages/${provider.id}/eml`)).bytes,Buffer.from(original));
  const draft = (await api('PUT','/drafts',200,{draftId:'fixture-draft',accountId:alpha.id,bodyHtml:'<p>Draft HTML</p>'})).json.draft;
  assert.equal(draft.bodyText,'');
  const emptied = (await api('PUT','/drafts',200,{draftId:'fixture-empty',accountId:alpha.id,bodyHtml:'<p>HTML only</p>',bodyText:''})).json.draft;
  assert.equal(emptied.bodyText,'');
  const send = (accountId,subject,includeSignature) => api('POST','/send',200,{accountId,idempotencyKey:subject,message:{to:['recipient@example.invalid'],subject,bodyText:'Plain message',bodyHtml:'<p>HTML message</p>',includeSignature}});
  const first=(await send(alpha.id,'Signature one',true)).json;
  assert.equal(first.status,'sent');
  assert.deepEqual((await send(alpha.id,'Signature one',true)).json,first);
  assert.equal((await send(beta.id,'Signature two',true)).json.status,'sent');
  assert.equal((await send(beta.id,'Signature off',false)).json.status,'sent');
  assert.equal(smtp.received.length,3);
  assert.match(smtp.received[0].message,/Alpha text/);
  assert.match(smtp.received[0].message,/<em>Alpha markup<\/em>/);
  assert.doesNotMatch(smtp.received[0].message,/Beta markup/);
  assert.match(smtp.received[1].message,/<strong>Beta markup<\/strong>/);
  assert.doesNotMatch(smtp.received[1].message,/Alpha text/);
  assert.doesNotMatch(smtp.received[2].message,/Beta markup|Alpha text/);
  const queued=(await api('POST','/send',200,{accountId:receiver.id,queueOnly:true,message:{to:['recipient@example.invalid'],bodyHtml:'<p>queued HTML</p>'}})).json;
  const item=(await get(`/outbox?accountId=${receiver.id}`)).json.items.find((item)=>item.id===queued.outboxId);
  assert.equal(item.message.bodyText,'');
  assert.equal(item.message.bodyHtml,'<p>queued HTML</p>');
  assert.equal(item.message.includeSignature,true);
  await api('PATCH',`/accounts/${beta.id}`,200,{send:{smtpPassword:'synthetic-wrong-password',signatureHtml:'<strong>Old queued signature</strong>'}});
  const queuedSnapshot = {to:['recipient@example.invalid'],subject:'Retry signature',bodyText:'Original text',bodyHtml:'<p>Original HTML</p>'};
  const retryId=(await api('POST','/outbox',200,{accountId:beta.id,message:queuedSnapshot})).json.item.id;
  const outbox = async ()=>(await get(`/outbox?accountId=${beta.id}`)).json.items.find((item)=>item.id===retryId);
  await eventual(async()=> (await outbox())?.status==='failed');
  assert.equal(smtp.received.length,3);
  await api('PATCH',`/accounts/${beta.id}`,200,{send:{smtpPassword,signatureHtml:'<em>Changed queued signature</em>'}});
  await api('POST',`/outbox/${retryId}/retry`,200);
  await eventual(async()=> (await outbox())?.status==='sent');
  assert.equal(smtp.received.length,4);
  assert.match(smtp.received[3].message,/<em>Changed queued signature<\/em>/);
  assert.doesNotMatch(smtp.received[3].message,/Old queued signature/);
  assert.equal((await outbox()).message.bodyHtml,queuedSnapshot.bodyHtml);
  await api('POST',`/outbox/${retryId}/retry`,400);
  assert.equal(smtp.received.length,4);
  console.log('PASS provider retention and legacy fetch, two live SMTP signatures, disabled signature, idempotency, live retry with changed signature and M1 draft/outbox empty body');

  await api('PATCH',`/accounts/${alpha.id}`,200,{enabled:false});
  await api('PATCH',`/accounts/${beta.id}`,200,{enabled:false});
  await stopServer();
  await imap.close(); imap=undefined;
  await startServer();
  assert.deepEqual((await get(`/messages/${one.id}/eml`)).bytes,firstMime);
  assert.equal((await get(`/messages/${one.id}/local`)).json.isRead,true);
  assert.equal((await accountById(receiver.id)).signatureHtml,'<strong>HTML A</strong>');
  assert.equal((await get(`/drafts/${draft.id}`)).json.draft.bodyText,'');
  assert.equal((await get(`/messages/${provider.id}/eml`,502)).json.error.code,'upstream_error');
  const unavailableBatch = await api('POST','/io/eml/export',502,{ids:[one.id,provider.id]});
  assert.equal(unavailableBatch.json.error.code,'upstream_error');
  assert.doesNotMatch(unavailableBatch.bytes.toString(),/multipart|Offline imported original/);
  assert.deepEqual((await get(`/messages/${secondProvider.id}/eml`)).bytes,Buffer.from(secondOriginal));
  await api('PATCH',`/accounts/${receiver.id}`,200,{send:{signatureHtml:null}});
  assert.equal((await accountById(receiver.id)).signatureHtml,undefined);
  await api('DELETE',`/accounts/${receiver.id}`,200);
  await get(`/messages/${one.id}/eml`,404);
  assert.notEqual((await get(`/messages/${other}/local`)).json.message.id,one.id);
  console.log('PASS restart, typed unavailable legacy export, explicit signature clear and account deletion cascade');
} finally {
  await stopServer();
  if (imap) await imap.close();
  if (smtp) await smtp.close();
  assert(scratch.startsWith(prefix)&&scratch.length>prefix.length);
  await rm(scratch,{recursive:true,force:true});
}
