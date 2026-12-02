import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { once } from "node:events";
import { readFileSync } from "node:fs";
import { createServer } from "node:net";
import { join } from "node:path";
import { createServer as createTlsServer } from "node:tls";

export const attachment = Buffer.from([0, 13, 10, 0x7f, 0x80, 0xff]);
export const inboxSubject = "冒烟邮件：待办样例";
export const inboxText = "请在周五前提交测试报告。";
export const mailboxUser = "fixture@example.invalid";
export const imapPassword = "synthetic-imap-fixture-password";
export const smtpPassword = "synthetic-smtp-fixture-password";

function mimeMessage(subject, uid) {
  const body = (text) => Buffer.from(text).toString("base64");
  return Buffer.from([
    `From: Fixture Sender <sender@example.invalid>`, `To: ${mailboxUser}`,
    `Date: ${uid + 10} Nov 2026 10:00:00 +0800`,
    `Message-ID: <fixture-${uid}@example.invalid>`,
    `Subject: =?UTF-8?B?${body(subject)}?=`, "MIME-Version: 1.0",
    'Content-Type: multipart/mixed; boundary="fixture-mixed"', "", "--fixture-mixed",
    'Content-Type: multipart/alternative; boundary="fixture-alternative"', "", "--fixture-alternative",
    "Content-Type: text/plain; charset=UTF-8", "Content-Transfer-Encoding: base64", "", body(inboxText),
    "--fixture-alternative", "Content-Type: text/html; charset=UTF-8", "Content-Transfer-Encoding: base64", "",
    body(`<p>${inboxText}</p><script>window.bad=true</script><img src="cid:pixel" onerror="bad()"><a href="javascript:bad()">link</a>`),
    "--fixture-alternative--", "--fixture-mixed",
    'Content-Type: image/png; name="pixel.png"', 'Content-Disposition: inline; filename="pixel.png"',
    "Content-ID: <pixel>", "Content-Transfer-Encoding: base64", "", "AQID", "--fixture-mixed",
    'Content-Type: image/svg+xml; name="fixture.svg"', 'Content-Disposition: attachment; filename="fixture.svg"',
    "Content-Transfer-Encoding: base64", "", attachment.toString("base64"), "--fixture-mixed--", "",
  ].join("\r\n"));
}

async function serve(server, event, accept) {
  const sockets = new Set();
  server.on("connection", (socket) => {
    sockets.add(socket);
    socket.on("error", () => socket.destroy());
    socket.on("close", () => sockets.delete(socket));
    socket.setTimeout(25_000, () => socket.destroy());
  });
  server.on(event, accept);
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  return {
    port: server.address().port,
    async close() {
      for (const socket of sockets) socket.destroy();
      await new Promise((resolve, reject) => server.close((error) => error ? reject(error) : resolve()));
    },
  };
}

function readCommands(socket, onLine) {
  let pending = Buffer.alloc(0);
  let literal = null;
  socket.on("data", (chunk) => {
    pending = Buffer.concat([pending, chunk]);
    for (;;) {
      if (literal) {
        if (pending.length < literal.size + 2) return;
        literal.receive(pending.subarray(0, literal.size));
        pending = pending.subarray(literal.size + 2);
        literal = null;
      }
      const end = pending.indexOf("\r\n");
      if (end === -1) return;
      const line = pending.toString("utf8", 0, end);
      pending = pending.subarray(end + 2);
      literal = onLine(line);
    }
  });
}

export async function startImap({ subjects = [inboxSubject, "Later fixture"] } = {}) {
  const inbox = new Map(subjects.map((subject, index) => [index + 1, mimeMessage(subject, index + 1)]));
  const sent = new Map();
  const folders = new Map([["INBOX", inbox], ["Sent", sent]]);
  const readFlags = new Map([[inbox, new Set()], [sent, new Set()]]);
  const calls = [];
  const listener = await serve(createServer(), "connection", (socket) => {
    let folder = inbox;
    let idleTag = null;
    let authenticated = false;
    const write = (line) => socket.write(`${line}\r\n`);
    write("* OK fixture IMAP ready");
    readCommands(socket, (line) => {
      if (line === "DONE" && idleTag) {
        write(`${idleTag} OK IDLE completed`);
        idleTag = null;
        return;
      }
      const [tag, raw, ...args] = line.split(" ");
      const command = raw?.toUpperCase();
      const done = () => write(`${tag} OK ${command} completed`);
      calls.push(command === "UID" ? `UID ${args[0]}` : command);
      if (!authenticated && !["CAPABILITY", "LOGIN", "LOGOUT"].includes(command)) {
        write(`${tag} NO authentication required`);
        return;
      }
      switch (command) {
        case "CAPABILITY": write("* CAPABILITY IMAP4rev1 IDLE UIDPLUS SPECIAL-USE"); done(); break;
        case "LOGIN":
          authenticated = args.map((value) => value.replaceAll('"', "")).join(" ") === `${mailboxUser} ${imapPassword}`;
          if (authenticated) done(); else write(`${tag} NO [AUTHENTICATIONFAILED] rejected fixture login`);
          break;
        case "LIST":
          write('* LIST (\\HasNoChildren) "/" "INBOX"');
          write('* LIST (\\HasNoChildren \\Sent) "/" "Sent"');
          done(); break;
        case "STATUS": {
          const name = args[0].replaceAll('"', "");
          const mailbox = folders.get(name);
          const size = mailbox?.size ?? 0;
          const unread = size - (readFlags.get(mailbox)?.size ?? 0);
          write(`* STATUS "${name}" (MESSAGES ${size} UNSEEN ${unread})`);
          done(); break;
        }
        case "SELECT": case "EXAMINE":
          folder = folders.get(args[0].replaceAll('"', ""));
          if (!folder) { write(`${tag} NO unknown mailbox`); break; }
          write("* FLAGS (\\Seen \\Deleted)");
          write(`* ${folder.size} EXISTS`);
          write("* 0 RECENT");
          write("* OK [UIDVALIDITY 41] stable fixture epoch");
          write(`* OK [UIDNEXT ${folder.size + 1}] next fixture UID`);
          write(`${tag} OK [READ-WRITE] mailbox selected`);
          break;
        case "UID": {
          if (!folder) { write(`${tag} NO no selected mailbox`); break; }
          const [operation, set, range] = args;
          const read = readFlags.get(folder);
          const max = Math.max(0, ...folder.keys());
          if (operation === "SEARCH") {
            const first = set === "UID" ? Math.min(Number.parseInt(range, 10), max) : 1;
            const matches = [...folder.keys()].filter((uid) => uid >= first);
            write(["* SEARCH", ...matches].join(" "));
          } else if (operation === "FETCH") {
            for (const uid of set.split(",").map(Number)) {
              const data = folder.get(uid);
              if (!data) continue;
              const flags = read.has(uid) ? "\\Seen" : "";
              socket.write(`* ${uid} FETCH (UID ${uid} FLAGS (${flags}) INTERNALDATE "12-Nov-2026 02:00:00 +0000" BODY[] {${data.length}}\r\n`);
              socket.write(data);
              write(")");
            }
          } else if (operation === "STORE") {
            const uid = Number(set);
            if (args[2].startsWith("+")) read.add(uid); else read.delete(uid);
          } else { write(`${tag} BAD unsupported UID command`); break; }
          done(); break;
        }
        case "APPEND": {
          const size = /\{(\d+)\}$/.exec(line)?.[1];
          if (!size) { write(`${tag} BAD missing APPEND literal`); break; }
          write("+ ready for literal");
          return { size: Number(size), receive(bytes) {
            const uid = sent.size + 1;
            sent.set(uid, bytes);
            write(`${tag} OK [APPENDUID 41 ${uid}] appended`);
          } };
        }
        case "IDLE": idleTag = tag; write("+ idling"); break;
        case "LOGOUT": write("* BYE fixture closing"); done(); socket.end(); break;
        case "NOOP": done(); break;
        default: write(`${tag} BAD unsupported fixture command`);
      }
    });
  });
  return { ...listener, calls, sent, seen: readFlags.get(inbox) };
}

export async function startSmtp(scratch) {
  const caFile = join(scratch, "fixture-cert.pem");
  const key = execFileSync("openssl", ["req", "-new", "-newkey", "rsa:2048", "-nodes", "-x509",
    "-days", "1", "-subj", "/CN=localhost", "-addext", "subjectAltName=IP:127.0.0.1",
    "-addext", "basicConstraints=critical,CA:FALSE", "-keyout", "-", "-out", caFile], {
    stdio: ["ignore", "pipe", "ignore"], timeout: 5_000,
  });
  const received = [];
  const expected = Buffer.from(`\0${mailboxUser}\0${smtpPassword}`).toString("base64");
  const listener = await serve(createTlsServer({ key, cert: readFileSync(caFile) }), "secureConnection", (socket) => {
    let authenticated = false;
    let body = null;
    let recipients = [];
    const write = (line) => socket.write(`${line}\r\n`);
    write("220 fixture SMTP ready");
    readCommands(socket, (line) => {
      if (body !== null) {
        if (line === ".") {
          received.push({ recipients, message: body.join("\r\n") });
          body = null;
          write("250 2.0.0 accepted");
        } else body.push(line.startsWith("..") ? line.slice(1) : line);
      } else if (line.startsWith("EHLO ")) {
        write("250-fixture.local\r\n250 AUTH PLAIN");
      } else if (line.startsWith("AUTH PLAIN ")) {
        authenticated = line.slice(11) === expected;
        write(authenticated ? "235 2.7.0 authenticated" : "535 5.7.8 rejected fixture login");
      } else if (line === "QUIT") {
        write("221 2.0.0 closing");
        socket.end();
      } else if (!authenticated) {
        write("530 5.7.0 authentication required");
      } else if (line.startsWith("MAIL FROM:")) {
        recipients = [];
        write("250 2.1.0 sender ok");
      } else if (line.startsWith("RCPT TO:")) {
        recipients.push(line.slice("RCPT TO:".length));
        write("250 2.1.5 recipient ok");
      } else if (line === "DATA") {
        body = [];
        write("354 send message");
      } else {
        write("500 unsupported fixture command");
      }
    });
  });
  assert.equal(key.includes(Buffer.from("PRIVATE KEY")), true, "generate an in-memory TLS fixture key");
  return { ...listener, caFile, received };
}
