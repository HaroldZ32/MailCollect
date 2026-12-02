import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { mkdir, readFile } from "node:fs/promises";
import { join, resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { attachment, inboxSubject, inboxText, mailboxUser, imapPassword, smtpPassword, startImap, startSmtp } from "./rust-smoke-mail.mjs";

const [serverBinary, scratch] = process.argv.slice(2).map((path) => resolve(path));
const token = "synthetic-rust-smoke-api-token";
const llmKey = "synthetic-rust-smoke-llm-key";
const credentials = [token, imapPassword, smtpPassword, llmKey];
const checkSecret = (text) => {
  for (const secret of credentials) assert(!text.includes(secret), "fixture credential leaked");
};
const id = (value, context) => {
  assert(typeof value === "string" && value.length > 0, `${context} missing id`);
  return value;
};
const timeout = 10_000;

async function startServer(launch) {
  const addressFile = join(scratch, `address-${launch}`);
  const child = spawn(serverBinary, [], {
    env: { ...process.env, MAILCOLLECT_TOKEN: token, MC_DATA_DIR: join(scratch, "data"),
      MC_BIND: "127.0.0.1:0", MC_ADDR_FILE: addressFile, NO_PROXY: "127.0.0.1,localhost", no_proxy: "127.0.0.1,localhost" },
    stdio: ["ignore", "pipe", "pipe"],
  });
  let logs = "";
  child.stdout.setEncoding("utf8").on("data", (data) => { logs += data; });
  child.stderr.setEncoding("utf8").on("data", (data) => { logs += data; });
  const closed = new Promise((finish) => {
    child.on("error", (error) => { logs += error.message; });
    child.on("close", finish);
  });
  async function close() {
    child.kill();
    const force = setTimeout(() => child.kill("SIGKILL"), 2_000);
    try { await closed; } finally { clearTimeout(force); }
    checkSecret(logs);
  }
  try {
    const deadline = Date.now() + timeout;
    for (;;) {
      assert(child.exitCode === null && child.signalCode === null, `server launch ${launch} exited before reporting its address`);
      const address = await readFile(addressFile, "utf8").catch((error) => {
        if (error.code !== "ENOENT") throw error;
        return "";
      });
      if (/^127\.0\.0\.1:[1-9]\d*$/.test(address)) return { base: `http://${address}`, close };
      assert(Date.now() < deadline, `server launch ${launch} never reported an address`);
      await sleep(20);
    }
  } catch (error) {
    await close();
    throw error;
  }
}

async function request(server, method, path, { expected = 200, body, anonymous = false, binary = false } = {}) {
  const headers = new Headers();
  if (!anonymous) headers.set("Authorization", `Bearer ${token}`);
  if (body !== undefined) headers.set("Content-Type", "application/json");
  const response = await fetch(`${server.base}/api${path}`, {
    method, headers, body: body === undefined ? undefined : JSON.stringify(body), signal: AbortSignal.timeout(timeout),
  });
  const bytes = Buffer.from(await response.arrayBuffer());
  const text = bytes.toString("utf8");
  checkSecret(text);
  const contentType = response.headers.get("content-type") ?? "";
  const json = /^application\/json\b/.test(contentType) ? JSON.parse(text) : undefined;
  const detail = json?.error?.message ?? json?.detail ?? "";
  assert.equal(response.status, expected, `${method} ${path} ${detail}`.trim());
  if (binary) return { bytes, headers: response.headers };
  assert(json !== undefined, `${method} ${path} must return JSON`);
  return json;
}

async function openEvents(server, cursor) {
  const abort = new AbortController();
  try {
    const headers = { Authorization: `Bearer ${token}` };
    if (cursor !== undefined) headers["Last-Event-ID"] = cursor;
    const response = await fetch(`${server.base}/api/events`, {
      headers, signal: AbortSignal.any([abort.signal, AbortSignal.timeout(45_000)]),
    });
    assert.equal(response.status, 200, "SSE handshake");
    assert.match(response.headers.get("content-type") ?? "", /^text\/event-stream\b/);
    const stream = response.body.getReader();
    const decoder = new TextDecoder();
    let pending = "";
    async function nextFrame() {
      while (!pending.includes("\n\n")) {
        const { done, value } = await stream.read();
        assert(!done, "SSE ended before the expected frame");
        pending += decoder.decode(value, { stream: true });
      }
      const end = pending.indexOf("\n\n");
      const raw = pending.slice(0, end);
      pending = pending.slice(end + 2);
      checkSecret(raw);
      return Object.fromEntries(raw.split("\n").filter((line) => !line.startsWith(":")).map((line) => {
        const separator = line.indexOf(":");
        assert(separator > 0, "SSE fields must be valid");
        return [line.slice(0, separator), line.slice(separator + 1).trimStart()];
      }));
    }
    assert.deepEqual(await nextFrame(), { retry: "3000" });
    assert.deepEqual(await nextFrame(), { event: "ready", data: "{}" });
    return { close: () => abort.abort(), async until(name, predicate = () => true) {
      for (;;) {
        const frame = await nextFrame();
        if (!frame.event) continue;
        const data = JSON.parse(frame.data);
        if (frame.event === name && predicate(data)) return { data, id: frame.id };
      }
    } };
  } catch (error) {
    abort.abort();
    throw error;
  }
}

async function mailboxFlow(server, imap, accountId, stream) {
  const list = await request(server, "GET", `/folders?accountId=${accountId}`);
  assert.deepEqual(list.items.map(({ path, role }) => [path, role]), [["INBOX", "inbox"], ["Sent", "sent"]]);
  id((await request(server, "POST", "/sync", { body: { accountId } })).jobId, "sync job");
  const first = await stream.until("sync", (event) => event.accountId === accountId);
  assert.equal(first.data.phase, "connect");
  const synced = await stream.until("sync", (event) => event.accountId === accountId && event.phase === "done");
  assert.equal(synced.data.stored, 2, "the first sync must persist both fixture messages");
  console.log("rust-smoke: loopback IMAP sync stored both messages and emitted terminal SSE");
  const page = await request(server, "GET", `/messages?accountId=${accountId}&limit=1`);
  assert.equal(page.items.length, 1);
  const cursor = id(page.nextCursor, "next mail page");
  const last = await request(server, "GET", `/messages?accountId=${accountId}&limit=1&cursor=${encodeURIComponent(cursor)}`);
  assert.equal(last.nextCursor, null);
  assert.equal(last.items.length, 1);
  assert.deepEqual([...page.items, ...last.items].map(({ subject }) => subject), ["Later fixture", inboxSubject]);
  const mailId = id(last.items[0].id, "fixture mail");
  const detail = await request(server, "GET", `/messages/${mailId}`);
  assert.equal(detail.message.subject, inboxSubject);
  assert(detail.body.text.includes(inboxText));
  assert.match(detail.body.html, /<p>[^<]+<\/p>/);
  assert.doesNotMatch(detail.body.html, /<script|onerror|javascript:/i);
  const downloaded = await request(server, "GET", `/messages/${mailId}/attachments`);
  assert.deepEqual(detail.attachments, downloaded.items);
  assert.deepEqual(downloaded.items.map(({ filename }) => filename), ["fixture.svg"]);
  const attachmentId = id(downloaded.items[0].id, "attachment");
  const download = await request(server, "GET", `/messages/${mailId}/attachments/${encodeURIComponent(attachmentId)}`, { binary: true });
  assert.deepEqual(download.bytes, attachment);
  assert.equal(download.headers.get("content-type"), "application/octet-stream");
  assert.equal(download.headers.get("x-content-type-options"), "nosniff");
  assert.equal(download.headers.get("cache-control"), "private, no-store");
  assert.equal(download.headers.get("content-length"), String(attachment.length));
  assert.match(download.headers.get("content-disposition"), /^attachment; filename="fixture\.svg"; filename\*=UTF-8''fixture\.svg$/);
  assert(imap.calls.includes("UID FETCH"), "mail content must come from the loopback IMAP fixture");
  assert.deepEqual(await request(server, "PATCH", `/messages/${mailId}`, { body: { isRead: true } }), { ok: true, warning: null });
  assert(imap.seen.has(1), "read status must reach IMAP");
  assert.equal((await request(server, "GET", `/messages/${mailId}`)).isRead, true);
  return mailId;
}

async function sendFlow(server, accountId, smtp, stream) {
  const message = { to: ["recipient@example.invalid"], subject: "Fixture delivery", bodyText: "plain fixture body" };
  const body = { accountId, ...message, draftId: "fixture-delivery-draft" };
  assert.equal((await request(server, "PUT", "/drafts", { body })).draft.id, body.draftId);
  const input = { accountId, message, draftId: body.draftId, idempotencyKey: "fixture-delivery" };
  const sent = await request(server, "POST", "/send", { body: input });
  assert.equal(sent.status, "sent");
  assert.equal(sent.error, null);
  id(sent.emailId, "local Sent mirror");
  const outboxId = id(sent.outboxId, "outbox row");
  const event = await stream.until("send", (data) => data.outboxId === outboxId && data.status === "sent");
  assert.equal(event.data.emailId, sent.emailId);
  assert.deepEqual(await request(server, "POST", "/send", { body: input }), sent);
  assert.equal(smtp.received.length, 1, "duplicate HTTP send must not deliver twice");
  assert.deepEqual(smtp.received[0].recipients, ["<recipient@example.invalid>"]);
  assert.match(smtp.received[0].message, /Subject: Fixture delivery\r\n/i);
  assert.match(smtp.received[0].message, /plain fixture body/);
  const outbox = await request(server, "GET", `/outbox?accountId=${accountId}&status=sent`);
  assert.deepEqual(outbox.items.map(({ id }) => id), [outboxId]);
  const queued = await request(server, "POST", "/outbox", { body: {
    accountId, message: { ...message, subject: "Queued fixture delivery" },
  } });
  const queueId = id(queued.item.id, "queued delivery");
  assert.equal(queued.item.status, "queued");
  const states = [];
  let queuedEvent;
  do {
    queuedEvent = await stream.until("send", (data) => data.outboxId === queueId);
    states.push(queuedEvent.data.status);
    assert(states.length <= 3, "unexpected number of queue events");
  } while (queuedEvent.data.status !== "sent" && queuedEvent.data.status !== "failed");
  assert.deepEqual(states, ["queued", "sending", "sent"]);
  assert.equal(smtp.received.length, 2, "outbox worker must deliver exactly one queued message");
  assert.match(smtp.received[1].message, /Subject: Queued fixture delivery\r\n/i);
  const retry = await request(server, "POST", `/outbox/${queueId}/retry`, { expected: 400 });
  assert.equal(retry.error.code, "invalid_input");
  assert.equal((await request(server, "GET", `/drafts/${body.draftId}`, { expected: 404 })).error.code, "not_found");
  const draftId = "fixture-persistent-draft";
  await request(server, "PUT", "/drafts", { body: { ...body, draftId, subject: "Persistent draft" } });
  return { outboxId, draftId, eventId: id(event.id, "send SSE event") };
}

await mkdir(scratch, { mode: 0o700 });
const imap = await startImap();
let smtp;
let server;
let events;
try {
  smtp = await startSmtp(scratch);
  server = await startServer(1);
  const health = await request(server, "GET", "/health", { anonymous: true });
  assert.equal(health.status, "ok");
  assert.equal(health.accountCount, 0);
  const { account } = await request(server, "POST", "/accounts", { expected: 201, body: {
    provider: "imap", email: mailboxUser, label: "Smoke fixture", secret: imapPassword,
    config: { host: "127.0.0.1", port: String(imap.port), tls: "false", retries: "0", timeoutMs: "3000", caFile: smtp.caFile },
    send: { smtpHost: "127.0.0.1", smtpPort: smtp.port, smtpSecure: true, smtpUser: mailboxUser, smtpPassword },
  } });
  const accountId = id(account.id, "account");
  assert.equal(account.hasSecret, true);
  assert.equal(account.hasSmtpPassword, true);
  console.log("rust-smoke: created account with separate loopback IMAP and TLS SMTP credentials");
  const { category } = await request(server, "POST", "/categories", { expected: 201, body: { name: "冒烟分类", enterTodo: false, broadcast: false } });
  const { rule } = await request(server, "POST", "/rules", { expected: 201, body: { name: "冒烟邮件主题", categoryId: category.id,
    tree: { kind: "field", field: "subject", op: "contains", value: "冒烟邮件" } } });
  const { config } = await request(server, "POST", "/llm/configs", { expected: 201, body: {
    label: "Loopback config fixture", protocol: "openai-compatible", baseUrl: `http://127.0.0.1:${imap.port}/v1`, model: "fixture", apiKey: llmKey,
  } });
  assert.equal(config.hasKey, true);
  events = await openEvents(server);
  const mailId = await mailboxFlow(server, imap, accountId, events);
  console.log("rust-smoke: IMAP sync, SSE progress, cursor, safe HTML and attachment bytes passed");
  const { jobId } = await request(server, "POST", "/rules/recompute", { expected: 202, body: { accountId } });
  const finished = await events.until("recompute", (data) => data.jobId === jobId && data.finished);
  assert.equal(finished.data.done, finished.data.total);
  const classified = await request(server, "GET", `/messages?accountId=${accountId}&categoryIds=${category.id}`);
  assert.deepEqual(classified.items.map(({ id }) => id), [mailId]);
  const { outboxId, draftId, eventId } = await sendFlow(server, accountId, smtp, events);
  // The queued sent event follows the local commit. Remote APPEND can finish later.
  const appendDeadline = performance.now() + 5_000;
  while (imap.sent.size < 2 && performance.now() < appendDeadline) await sleep(10);
  assert.equal(imap.sent.size, 2, "each delivered message has a remote Sent copy");
  assert.equal(smtp.received.length, 2, "waiting for Sent copies must not trigger redelivery");
  console.log("rust-smoke: SMTP delivery, idempotent send, outbox, draft and send SSE passed");
  events.close();
  await server.close();
  server = await startServer(2);
  events = await openEvents(server, eventId);
  assert.deepEqual(await events.until("resync"), { data: { reason: "epoch" }, id: undefined });
  assert.equal((await request(server, "GET", "/accounts")).items[0].id, accountId);
  const restoredMail = await request(server, "GET", `/messages/${mailId}`);
  assert.equal(restoredMail.message.subject, inboxSubject);
  assert.equal(restoredMail.isRead, true);
  assert.deepEqual(restoredMail.categoryIds, [category.id]);
  assert.equal((await request(server, "GET", `/drafts/${draftId}`)).draft.subject, "Persistent draft");
  const restoredOutbox = (await request(server, "GET", "/outbox")).items.find((item) => item.id === outboxId);
  assert.equal(restoredOutbox?.status, "sent");
  assert.equal((await request(server, "GET", "/categories")).items[0].id, category.id);
  assert.equal((await request(server, "GET", "/rules")).items[0].id, rule.id);
  assert.equal((await request(server, "GET", "/llm/configs")).items[0].id, config.id);
  console.log("rust-smoke: account, mail, draft, outbox, rule, category and LLM persistence passed after restart");
  assert.equal((await request(server, "POST", `/accounts/${accountId}/verify`)).ok, true, "verify persisted IMAP and SMTP credentials");
  console.log("rust-smoke: verified loopback IMAP and TLS SMTP account after restart");
} finally {
  events?.close();
  const results = await Promise.allSettled([server?.close(), imap.close(), smtp?.close()]);
  const failure = results.find(({ status }) => status === "rejected");
  if (failure) throw failure.reason;
}
