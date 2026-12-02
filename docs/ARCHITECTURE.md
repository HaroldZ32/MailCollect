# MailCollect architecture

English · [简体中文](ARCHITECTURE-CN.md) · [User guide](USER_GUIDE.md) · [Build](rust/BUILD.md)

## Processes and data flow

The installed `mailcollect` launcher locks the user data directory for the session, creates a session token and starts `mc-server` on an OS-assigned loopback port. The server reports its address through a temporary startup file. The launcher passes the address and token to `mc-app` and stops its own server when the window exits. All desktop business requests use authenticated HTTP. Server-sent events (SSE) report progress and changes. [Launcher](../packaging/launcher/src/main.rs) · [HTTP/SSE contract](rust/API_CONTRACT.md)

```mermaid
flowchart LR
    Launcher[mailcollect launcher] --> App[mc-app desktop]
    Launcher --> Server[mc-server]
    App -->|Bearer-authenticated HTTP| Server
    Server -->|SSE| App
    Server <-->|mc-mail| Mail[Mail services]
    Server -->|mc-store| DB[(Local SQLite)]
    Server --> Pipeline[mc-rules and mc-pipeline]
    Pipeline -->|mc-llm| Model[Configured model endpoint]
    Server --> Ext[mc-ext Wasm host]
    Server --> PDF[mc-print PDF generation]
```

| Component | Responsibility |
| --- | --- |
| `mc-app` and `mc-shared` | The iced client owns views, input and local presentation. `mc-shared` owns wire and domain types used on both sides. |
| `mc-server` and `mc-store` | The service owns API auth, account-scoped reads and background jobs. The store owns SQLite, forward migrations, the local full-text index and credential encryption. |
| `mc-mail` | IMAP, POP3, SMTP, Graph and EWS adapters, MIME, message security and calendar mail formats. |
| `mc-rules`, `mc-pipeline`, `mc-llm` | Rule evaluation, task evidence and date handling, and adapters for the configured model protocol. |
| `mc-ext` and `mc-print` | The extension host applies grants and resource budgets. The print renderer produces the PDF used for preview, export and platform printing. |

## From upstream mail to a task

1. The sync worker reads the provider using the account's state and saves deduplicated messages and incremental sync progress locally. Account-specific failures can put that account offline while its previously synced messages remain available. [Sync worker](../crates/mc-server/src/workers/sync.rs) · [Account state events](rust/M2_ACCOUNT_STATE_EVENT.md)
2. The extraction worker evaluates configured rules, checks broadcast and same-day duplicate signals and sends eligible messages to the default model. It checks evidence against the cleaned text and resolves date phrases against the message timestamp and profile time zone. The task retains the source message and quote for review. Retry deduplication uses the source message and task title. [Extraction](../crates/mc-pipeline/src/extract.rs) · [Task persistence](../crates/mc-store/src/repos/todos.rs)
3. Business writes append to `change_log` in the same SQLite transaction. Committed changes emit SSE notifications and the client reads the relevant views again. The stream can replay a bounded set of events for the current server process. On restart or a gap outside the replay window, the client refreshes its active views after a `resync` signal. This local log is reserved for future sync work. The shipped app has a single-user, single-device data model. [SSE and persistence](rust/M3_API.md#6-事件与持久化) · [Replay and reconnect](rust/M2_WIRE_ADDITIONS.md#鉴权重连和向后兼容)

## Sending, recovery and limits

- Compose submits a message snapshot to the outbox. The service uses idempotency keys to bind repeated submissions to the same content. The outbox worker sends via the configured provider path, uses backoff for retryable failures and records delivery state. Protected delivery may require unlocking the local private key after restart. [Send contract](rust/API_CONTRACT.md#8-草稿发件箱与发送) · [Protected send](rust/M3_API.md#1-密钥签名与加解密ac-m3-0102)
- Local search uses SQLite's full-text index. Remote search queries one IMAP or Graph account and maps hits back to that account's local records. An unsupported, unavailable, incomplete or timed-out remote search falls back to a local query with the same scope. [Search contract](rust/M3_API.md#3-服务端搜索代理ac-m3-07)
- Profile ZIP restore validates the archive before committing the merge. Local repository migrations run forward on existing Rust data. The historical Electron data directory requires a separate migration path. [Archive contract](rust/M3_API.md#5-高级导入导出备份ac-m3-09)
- Before copying or restoring the entire SQLite data directory, quit the installed app and wait for the launcher and its server to exit. Stop any standalone `mc-server` using that directory too. The write-ahead log (WAL) can contain committed transactions absent from the main database file. Copy or restore the offline directory as one consistent set, including any remaining SQLite side files and the matching `secret.key`. Restrict backup access to authorized users because it contains mail data and the key used to decrypt stored credentials. [SQLite setup](../crates/mc-store/src/db.rs) · [Data locations](manual-verification-rust.md)

## Trust boundaries

- Loopback and the session token protect the desktop API. The operating-system account protects SQLite and the data directory. AES-256-GCM protects stored credentials and private keys using the local master key. Graph token caches are account-specific and encrypted. A full local data-directory copy includes sensitive files and needs the same access controls as the original. [Credential storage](../crates/mc-store/src/crypto.rs) · [Graph cache](../crates/mc-server/src/routes/accounts/graph.rs)
- The reader sanitizes HTML and blocks remote images by default. The app fetches only resources permitted by current message, sender or site policy. Print rendering uses local content and skips remote resources. Mail and model requests cross the boundary to their respective endpoints. [Remote content contract](rust/API_CONTRACT.md#156-远程内容与撰写t103t105ac-m2-1112) · [Printing](rust/PRINT.md)
- Extensions are core Wasm modules with no WASI imports, filesystem, process or network access. The service dispatches only granted hooks. Each receives bounded input and can return only the declared UI result. A compose transform requires user confirmation before its result changes the draft. [Extension ABI and grants](rust/EXTENSION_API.md) · [Theme format](rust/THEMES.md)
