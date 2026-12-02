# MailCollect user guide

English · [简体中文](USER_GUIDE-CN.md) · [Install](../README.md#install) · [Architecture](ARCHITECTURE.md)

## Connect a mailbox

1. Open MailCollect from the installed shortcut or application menu. In **个人档案** (Profile), save your name, common aliases, email addresses and IANA time zone, such as `Europe/London`. The default is `Asia/Shanghai`. You can revisit the setup later from **设置** (Settings).
2. Add an account under **邮箱账号** (Mail accounts). Use connection details from your mail provider or administrator.

   | Account | Setup |
   | --- | --- |
   | IMAP or POP3 | Enter the incoming host and TLS mode, port, login name and password or provider-issued app password. For sending, open **设置 → 邮箱账号 → 编辑** and enter the separate SMTP settings. |
   | Microsoft Graph | Use a Microsoft Entra public-client app registration with device-code flow enabled. Enter the application client ID and use `common` for personal Outlook.com accounts. The current desktop form requires an entry in its shared password field. Use a non-secret placeholder for Graph and enter the device code on Microsoft's sign-in page when prompted by **验证** (Verify). Review the delegated mail permissions shown there. |
   | On-premises Exchange | Enter the HTTPS EWS URL and the Basic or NTLMv2 credentials approved by your administrator. **探测服务器** (Discover server) can help with Exchange. It may direct an Exchange Online account to Graph. |

3. Save, use **验证** (Verify) on the saved account and open **收件箱** (Inbox). You can manually request a sync from **搜索** (Search) by choosing the account and using **同步邮箱** (Sync mailbox). Background sync status and the last sync time appear in the account settings. [Graph setup and permission details](manual-verification-graph-personal.md) · [Exchange setup](manual-verification-exchange-onprem.md)

## From a message to a scheduled task

1. In **规则** (Rules), review the mail classification rules and the categories allowed into task extraction. In **设置 → LLM 供应商**, choose a protocol, enter the gateway URL, model and API key, then test the connection and save. Check that the intended provider is the default. Basic mail use can start with the model step skipped.
2. Send yourself a test message from a second account with a direct request and a date, such as “Li Ming, please send the checklist by Friday at 17:00.” Use a name saved in your profile. Once the mail syncs, the background worker classifies it and submits eligible content to the configured model. Broadcast and same-day duplicate signals can produce reminders instead of extracted tasks.
3. In **待办** (Tasks), open **待确认** (Awaiting review) and compare the proposed task with its source message and evidence quote. Confirm or reject it and correct the dates when needed. In **时间线** (Timeline), dated tasks appear according to the active filters. Use the Gantt view to adjust their schedule, or select **含待确认** to include candidates. The **日历** (Calendar) page handles local events, calendar tasks and invitations separately.

If a task is missing, check that the message synced, the profile identity matches the request, and the matching category is eligible. Verify the default model and wait for the background retry after fixing a provider error. Review broadcast reminders independently of the task list. [Task and sync contract](rust/API_CONTRACT.md#6-任务同步与抽取)

## Read, search and send

- Use Inbox to switch accounts or folders, open a thread, and read a message. **搜索** starts with **本地索引** (Local index). Select an IMAP or Graph account to use **服务器搜索** (Server search). If a provider fails, the query exceeds its budget, or a hit has no local copy, the app labels the local fallback. Sync that account and search again if you expect newer mail. [Search limits](rust/M3_API.md#3-服务端搜索代理ac-m3-07)
- From **撰写** (Compose), verify the sending account, recipients and attachments before sending. Check **发件箱** (Outbox) for the delivery status and use its retry control when the app offers it. If delivery is uncertain, check the provider's Sent folder before resending.
- For OpenPGP or S/MIME, use **密钥** (Keys) to import the appropriate keys or certificates. Verify the correspondent's fingerprint independently. Unlock your own private key when needed, then choose signing or encryption in Compose. Encryption needs a matching key for every recipient. If a restarted session needs the private key again, unlock it and retry the queued item. [Key formats and behavior](rust/M3_API.md#1-密钥签名与加解密ac-m3-0102)
- Use **打印预览** (Print preview) in the reader to preview or save a PDF. If the OS printer or CUPS queue is unavailable, save the PDF and print it with a local viewer. [Printing](rust/PRINT.md)

## Privacy and recovery

- Keep remote images blocked unless you trust the sender or site. The reader can set an exception for a message, sender or site. Serving an allowed image can reveal your IP address and when you opened it. Review or revoke exceptions in **设置 → 通用设置** (Settings → General).
- Account operations exchange data with their mail provider. When a model provider is configured, extraction can send eligible cleaned body text, subject, sender and recipient fields, and profile identity to that endpoint. Use an approved endpoint if you handle private mail. In **扩展** (Extensions), grant capabilities only to modules you trust. Mail columns can receive row metadata, and a compose transform can receive the current draft text and subject when you invoke it. [Extension permissions](rust/EXTENSION_API.md)
- In **设置 → 导入与备份** (Settings → Import & backup), use mbox for the selected account's inbox messages, vCard for contacts and ICS for calendar data. The profile ZIP holds profile settings, contacts, calendar, rules and themes. A confirmed restore merges supported records and can replace the profile and the preferences included in the backup. Export mail and key material separately as needed. The profile ZIP excludes mailbox connections, credentials, original messages and attachments, queued mail, private keys, extensions and remote-image exceptions. PST import and automatic migration of the historical Electron `.data/` directory are outside the supported formats. [Archive contents](rust/M3_API.md#5-高级导入导出备份ac-m3-09)
- If an account goes offline, keep the local cache and check the account status, credentials, network and provider TLS settings. Verify again or repeat device-code sign-in if access was revoked. If the app cannot start, check that its data directory is writable and close any existing MailCollect session using the same directory.
- Before copying or restoring the full SQLite data directory, quit MailCollect and stop any standalone `mc-server` process using that directory. Wait for the launcher, the server it started and any standalone server to exit. SQLite's write-ahead log (WAL) can hold committed changes that have yet to reach the main database file. Copy or restore the entire stopped directory as one set, including any SQLite side files and the matching `secret.key`. Keep the backup accessible only to authorized users. It contains mail data and the key that protects stored credentials. [Default data paths and recovery checks](manual-verification-rust.md)
