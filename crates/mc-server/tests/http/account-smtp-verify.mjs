import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readFile, rm } from "node:fs/promises";
import { createServer } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { setTimeout as delay } from "node:timers/promises";
import { createServer as createTlsServer } from "node:tls";
import { fileURLToPath } from "node:url";

const binary = process.argv[2];
assert.ok(binary, "pass the built mc-server binary path");
const host = "127.0.0.1";
const user = "smtp-verify@example.invalid";
const inbound = "synthetic-inbound-verify-password";
const outbound = "synthetic-outbound-verify-password";
const invalid = "synthetic-invalid-verify-password";
const token = "synthetic-account-verify-api-token";
const certificates = new URL("../../../mc-mail/src/smtp/testdata/", import.meta.url);
const caFile = fileURLToPath(new URL("ca.pem", certificates));
const smtpAttempts = [];
const imapAttempts = [];
let expectedSmtpPassword = outbound;

function commands(socket, greeting, handle) {
  socket.on("error", () => socket.destroy());
  socket.setTimeout(5_000, () => socket.destroy());
  const write = (line) => socket.write(`${line}\r\n`);
  write(greeting);
  const lines = createInterface({ input: socket, crlfDelay: Infinity });
  lines.on("line", (line) => handle(line, write));
}

const imap = createServer((socket) => commands(socket, "* OK fixture IMAP ready", (line, write) => {
  const [tag, command, ...args] = line.split(" ");
  switch (command?.toUpperCase()) {
    case "LOGIN": {
      const accepted = args.map((arg) => arg.replaceAll('"', "")).join(" ") === `${user} ${inbound}`;
      imapAttempts.push(accepted);
      write(`${tag} ${accepted ? "OK authenticated" : "NO [AUTHENTICATIONFAILED] rejected"}`);
      break;
    }
    case "CAPABILITY": write(`* CAPABILITY IMAP4rev1\r\n${tag} OK capability`); break;
    case "LOGOUT": write(`* BYE closing\r\n${tag} OK logout`); socket.end(); break;
    default: write(`${tag} BAD unsupported fixture command`);
  }
}));

const smtp = createTlsServer({
  cert: await readFile(new URL("server.pem", certificates)),
  key: await readFile(new URL("server-key.pem", certificates)),
}, (socket) => commands(socket, "220 fixture SMTP ready", (line, write) => {
  if (line.startsWith("EHLO ")) {
    write("250-fixture.local\r\n250 AUTH PLAIN");
  } else if (line.startsWith("AUTH PLAIN ")) {
    const [authorizationId, username, password] = Buffer.from(line.slice(11), "base64").toString().split("\0");
    const accepted = authorizationId === "" && username === user && password === expectedSmtpPassword;
    const kind = password === inbound ? "inbound" : password === outbound ? "outbound" : "invalid";
    smtpAttempts.push({ kind, accepted });
    write(accepted ? "235 2.7.0 authenticated" : `535 5.7.8 rejected ${password} and ${inbound}`);
  } else if (line === "QUIT") {
    write("221 2.0.0 closing");
    socket.end();
  } else {
    write("500 unsupported fixture command");
  }
}));

async function listen(server) {
  server.listen(0, host);
  await once(server, "listening");
  return server.address().port;
}

const scratch = await mkdtemp(join(tmpdir(), "mailcollect-account-verify-"));
const addrFile = join(scratch, "addr");
let server;
try {
  const [imapPort, smtpPort] = await Promise.all([listen(imap), listen(smtp)]);
  server = spawn(binary, [], {
    env: { ...process.env, MC_BIND: `${host}:0`, MC_DATA_DIR: scratch, MC_ADDR_FILE: addrFile, MAILCOLLECT_TOKEN: token },
    stdio: "ignore",
  });
  const exit = once(server, "exit");
  await Promise.race([exit.then(() => { throw new Error("mc-server exited before publishing its address"); }), (async () => {
    for (let attempt = 0; attempt < 100; attempt += 1) {
      try { return await readFile(addrFile, "utf8"); }
      catch (error) { if (error.code !== "ENOENT") throw error; }
      await delay(25);
    }
    throw new Error("mc-server did not publish its address");
  })()]);
  const addr = await readFile(addrFile, "utf8");
  const call = async (method, path, input) => {
    const response = await fetch(`http://${addr}/api/accounts${path}`, {
      method,
      headers: { authorization: `Bearer ${token}`, "content-type": "application/json" },
      body: input === undefined ? undefined : JSON.stringify(input),
      signal: AbortSignal.timeout(6_000),
    });
    const text = await response.text();
    assert.ok([inbound, outbound, invalid, token].every((value) => !text.includes(value)), "response has no fixture credentials");
    return { status: response.status, body: JSON.parse(text) };
  };
  const { status, body } = await call("POST", "", {
    provider: "imap", email: user, secret: inbound,
    config: { host, port: String(imapPort), tls: "0", timeoutMs: "2500", retries: "0", caFile },
    send: { smtpHost: host, smtpPort, smtpSecure: true, smtpUser: user, smtpPassword: outbound },
  });
  assert.equal(status, 201);
  const path = `/${body.account.id}`;

  for (const scenario of [
    { name: "dedicated", password: null, kind: "outbound", ok: true },
    { name: "invalid dedicated", password: invalid, kind: "invalid", ok: false },
    { name: "inbound fallback", password: "", kind: "inbound", ok: true },
  ]) {
    if (scenario.password !== null) {
      assert.equal((await call("PATCH", path, { send: { smtpPassword: scenario.password } })).status, 200);
    }
    if (scenario.kind === "inbound") expectedSmtpPassword = inbound;
    const imapStart = imapAttempts.length;
    const smtpStart = smtpAttempts.length;
    const result = await call("POST", `${path}/verify`);
    assert.deepEqual(imapAttempts.slice(imapStart), [true], `${scenario.name}: IMAP accepted the inbound credential`);
    assert.deepEqual(smtpAttempts.slice(smtpStart), [{ kind: scenario.kind, accepted: scenario.ok }], `${scenario.name}: SMTP credential and outcome`);
    assert.equal(result.status, scenario.ok ? 200 : 400, scenario.name);
    assert.deepEqual(Object.keys(result.body).sort(), ["detail", "ok"], scenario.name);
    assert.equal(result.body.ok, scenario.ok, scenario.name);
    assert.match(result.body.detail, /^收信：.+；发信：.+$/, scenario.name);
    process.stdout.write(`account SMTP verification (${scenario.name}): ${result.status}\n`);
  }
} finally {
  if (server?.pid && server.exitCode === null && server.signalCode === null) {
    const exited = once(server, "exit");
    server.kill();
    await exited;
  }
  await Promise.all([imap, smtp].filter((listener) => listener.listening).map((listener) => new Promise((resolve) => listener.close(resolve))));
  await rm(scratch, { recursive: true, force: true });
}
