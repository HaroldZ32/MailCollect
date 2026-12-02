# MailCollect M3 增量 HTTP 契约

本页冻结 AC-M3-01 至 09 的新增正常入口及跨分线接线。M1/M2 的请求、响应、默认行为、SQLite 历史迁移和事件断言以原 [API 契约](API_CONTRACT.md) 及 [M2 补充线协议](M2_WIRE_ADDITIONS.md) 为准。扩展与主题分别使用 [EXTENSION_API.md](EXTENSION_API.md) 和 [THEMES.md](THEMES.md)。AC-M3-10 至 14 的交付和验收见末节。

应用仍是单用户本机版。iced 经 HTTP/SSE 访问持久数据，SQLite 只由服务端打开。新增路由继承 §1 的 bearer、错误信封、UTC 时间、IANA 时区、账号归属及脱敏要求。所有写入在回复前提交，显式异步或远端发送除外。不存在或不属于预期账号的对象返回 404 `not_found`，错误类型、非法导入、绝对上限和不支持的版本返回 400 `invalid_input`，当前状态不能执行、需重新读回或需用户解锁返回 409 `invalid_input`，实际邮箱/打印后端失败返回 §1.4 对应状态；内部错误为 500 `internal`。请求校验失败和事务回滚不发成功事件。JSON 字段为 camelCase，标识、游标和版本为不透明字符串，明确列出的可空字段返回 `null`，请求 PATCH 缺省字段保持原值。附件式下载使用 `Content-Disposition: attachment`、明确 MIME 和 `X-Content-Type-Options: nosniff`。所有新路径包括二进制下载均需 bearer，`?token=` 仍仅供 `/api/events`。

## 1. 密钥、签名与加解密（AC-M3-01/02）

以下 `:scheme` 只允许 `pgp`、`smime`。`KeyView` 为 `{id,scheme,identity:string[],fingerprint,label,hasPrivate:boolean,canSign:boolean,canEncrypt:boolean,expiresAt:string|null}`，其中 `identity` 为归一化邮箱、其余未标注字段为字符串。`fingerprint` 为大写连续十六进制，PGP 取完整指纹，S/MIME 取证书 DER 的 SHA-256。密钥用途由吊销/过期状态、算法策略和真实能力决定。单份密钥导入限 2 MiB。口令为 1–1024 UTF-8 字节，按原值使用。管理器显示公开元数据。私钥使用现有本机 AES-256-GCM 主密钥加密保存，主密钥文件沿用 C4 权限。原始口令仅供当前调用，私钥、口令与解锁上下文不进入 JSON 响应、事件、`change_log` 或诊断。

| 请求 | 成功响应 |
| --- | --- |
| `GET /api/keys/:scheme` | 200 `{items:KeyView[]}`，按完整指纹排序。 |
| `POST /api/keys/pgp/generate {label,email,passphrase}` | 201 `{key:KeyView}`，生成可签名和加密密钥，`passphrase` 必填且只写。 |
| `POST /api/keys/:scheme/import` | `multipart/form-data`，`file` 一份，可选只写 `passphrase` → 201 `{key}`。同指纹重复导入同等资料返回 200 `{key}`；同指纹新增可用私钥时原子更新并返回 200。PGP 接受 armoured/二进制 OpenPGP，S/MIME 接受 PEM 证书及其同文件配对私钥、DER 公共证书或单实体 PKCS#12。 |
| `GET /api/keys/:scheme/:id/export` | 200 公共材料，PGP `application/pgp-keys`、S/MIME `application/pkix-cert`。 |
| `POST /api/keys/:scheme/:id/export {passphrase}` | 200 受新口令保护的私钥容器（PGP 受保护密钥、S/MIME `application/x-pkcs12`）。仅限含私钥且已解锁的明确管理器动作。无未加密私钥导出路径。 |
| `POST /api/keys/:scheme/:id/unlock {passphrase}` / `POST /api/keys/:scheme/:id/lock {}` | 200 `{ok:true}`。错口令、缺私钥或不可用返回 409。解锁只存在于当前服务进程、本机授权边界内，空闲 5 分钟失效，停止服务或手动锁定立即失效。 |
| `DELETE /api/keys/:scheme/:id` | 200 `{ok:true}`。尚有未完成发件箱使用时返回 409，保留终态审计。 |
| `GET /api/messages/:id/security` | 200 `MailSecurity`，仅返回可从邮件结构及本地密钥得出的保护和验证状态。 |
| `POST /api/messages/:id/security/open {}` | 200 `{security:MailSecurity,body:MessageBody|null,attachments:AttachmentMeta[]}`。解锁才可解密；验证后 HTML 仍按 M2 净化。 |
| `GET /api/messages/:id/security/attachments/:attachmentId` | 200 解密后附件字节，只在当前解锁上下文仍有效、附件确属该邮件时提供。 |

`MailSecurity` 为 `{scheme:"none"|"pgp"|"smime",signature:"unsigned"|"valid"|"invalid"|"unknownSigner"|"rejectedAlgorithm",encryption:"none"|"locked"|"decrypted"|"missingKey"|"failed",signerFingerprint:string|null}`。坏签名、未知签名人及策略拒绝作为业务状态显示。缺密钥或解密失败的结果无 `body`、附件为空，仍可显示业务状态。签名验证不表示自动信任身份。没有私钥的情况下不会把密文送给阅读器、搜索索引或 LLM。解密结果只在内存和限权的临时工作区存在，锁定、过期或切换阅读上下文时废弃，下载显式由用户触发。Key Manager 不接受远程密钥查询，S/MIME 拒绝 MD5/SHA-1，不自动决定证书信任。

`OutgoingMessage` 仅新增可选 `security:{scheme:"pgp"|"smime",signKeyId?:string,encrypt:boolean,recipientKeys?:{email:string,keyId:string}[]}`，经原草稿、`POST /api/send` 和 outbox 往返；省略为原 M2 发信。`encrypt:true` 要求每个规范化 To/Cc/Bcc 地址有该方案可用的匹配公钥，明确选择优先，否则邮件地址只匹配一个可用公钥时自动选择，歧义或缺钥返回 409。禁止静默降级为明文。`signKeyId` 必须是发件账户的可签私钥并已解锁。选择和原发信幂等内容绑定。派发时先执行用户已确认的撰写内容及 M2 账号签名，然后对本次 MIME 快照签名/加密，再交给原发送路径。发件箱只存安全选择和不可包含口令的消息快照；重启后若需重解锁，等待用户解锁并显式重试。成功仍发原 `send`，不重新投递已接受的项目。Bcc 不写进可见正文或收件人明文头。

## 2. 本地日历与 iMIP（AC-M3-03/04）

```ts
type CalendarTime =
  | {allDay:true; start:string; end:string; timezone:string}
  | {allDay:false; start:string; end:string; timezone:string};
type Repeat = {freq:"DAILY"|"WEEKLY"|"MONTHLY"; count?:number; until?:string;
  byDay?:("MO"|"TU"|"WE"|"TH"|"FR"|"SA"|"SU")[]};
interface CalendarInput {
  kind: "event" | "task";
  title: string;
  description?: string | null;
  location?: string | null;
  time: CalendarTime;
  recurrence?: Repeat | null;
  reminderMinutes?: number[];
  completed?: boolean;
}
```

全天日期为严格 `YYYY-MM-DD`，结束日期排他；定时值为 RFC3339 并存为 UTC，`timezone` 是事件的有效 IANA 时区，用来展开本地日历重复。结束严格晚于开始。不存在的本地时间向后移到首个有效时刻，重复时刻取较早瞬间。`count`、`until` 互斥，`count` 为 1–1000，`until` 含当日/瞬间并与起点使用同类别。`BYDAY` 去重，按星期一至星期日排序，月度表示该月符合的全部星期，月日期不存在则跳过。未列出的重复属性拒绝，开始和结束的本地时间与时区关系跨 DST 保留。提醒为提前的整数分钟（0–10080，最多 5 项，去重）。`completed` 只用于日历任务且默认 `false`，独立于 §6 的邮件抽取任务。标题 trim 后 1–200 字符；说明最多 8 KiB，地点最多 2 KiB。`CalendarItem` 在输入规范化后增加 `id,uid,revision,createdAt,updatedAt`，并总是返回 `description,location,recurrence,reminderMinutes,completed`；事件的 `completed:null`。

| 请求 | 成功响应 |
| --- | --- |
| `GET /api/calendar?from=…&to=…` | 200 `{items:CalendarOccurrence[]}`，查询 `[from,to)` 与事件区间有交集的发生实例。RFC3339 绝对时间范围必填，跨度 ≤366 天，最多 2000 项，超限 400，建议缩小范围。发生实例按 `startAt,id,occurrenceId` 升序。 |
| `POST /api/calendar` | `CalendarInput` → 201 `{item:CalendarItem}`。 |
| `GET/PATCH/DELETE /api/calendar/:id` | 200 `{item}` 或删除 `{ok:true}`。PATCH 至少一项，日期整体替换，可空字段的 `null` 表示清除。 |
| `GET /api/invites?messageId=…` | 200 `{items:InviteView[]}`，只读与本地原件账号绑定的 `text/calendar` 邀请。 |
| `POST /api/invites/:id/respond {status:"accepted"\|"tentative"\|"declined",revision:string}` | 202 `{invite:InviteView,outboxId:string}`，在同一事务写答复、日历与普通发件箱。相同 `(inviteId,请求 revision,status)` 重放返回该次已提交结果和同一 outbox ID，优先于过期校验。 |

`CalendarOccurrence` 为 `{item:CalendarItem,occurrenceId:string,startAt:string,endAt:string}`，发生实例的起止为 RFC3339 UTC。实例 ID 对相同本地重复时间稳定。月/周/议程读取同一范围接口，日历和设置的 ICS 导入导出共用 §5。`InviteView` 为 `{id,accountId,messageId,uid,organizer,title,time,sequence,revision,response,eventId,actionable:boolean}`，`sequence` 为 0–2147483647 的整数，`response` 为 `pending|accepted|tentative|declined|cancelled`，`eventId` 为字符串或 `null`。`response` 表示邀请及已有答复状态，`actionable` 表示当前版本能否发起新的答复。同账号、组织者、UID 作为邀请身份，邮件可多次到达；同一/更旧 `SEQUENCE` 不回滚新版本或重复发送。支持 `METHOD:REQUEST`、`CANCEL` 与发出 `REPLY`，无冲突的 UID 更新重用日历项。直接从消息存储解析受限 ICS，不依据发件人文字或邮件主题猜测邀请身份。若新的邀请源被解析并持久化，`GET` 仅读回；邀请解析安排在正常邮件入库路径。取消更新状态并撤销日历及提醒，拒绝不保留日历项，接受和暂定写入。发件账号是原件账号，答复目标是组织者，经既有 MIME/outbox/`send`。重复答复使用持久台账，投递失败走现有 outbox 重试。

`actionable:true` 仅用于当前、未取消且能按 v1 表达并答复的 `REQUEST`。已取消、复杂 `RECURRENCE-ID` 例外及其它无法答复但能投影的排程均返回 `actionable:false`。例如尚未答复且使用不支持的重复例外仍可有 `response:"pending"`。iced 仍呈现邀请状态，按 `actionable` 决定展示或禁用答复操作。发起新答复时服务端在事务内重核最新 `revision` 和 `actionable`。旧版本、已取消或不可答复均返回 409 `invalid_input`，不写答复、日历、发件箱、变更日志或成功事件；非法 `status` 或 `revision` 类型仍为 400，同账号下找不到邀请为 404。先前已提交的精确重放仍按表中规则读回原收据。独立覆盖同为 `pending` 的可答复和不可答复投影，以及直接提交不可答复、过期或取消邀请时的错误与无副作用。

本地定时事件可通过以下请求创建。

```http
POST /api/calendar
Authorization: Bearer <token>
Content-Type: application/json

{"kind":"event","title":"Fixture review","time":{"allDay":false,"start":"2026-12-08T09:00:00Z","end":"2026-12-08T10:00:00Z","timezone":"Europe/London"},"recurrence":{"freq":"WEEKLY","count":3,"byDay":["TU"]},"reminderMinutes":[15]}
```

## 3. 服务端搜索代理（AC-M3-07）

`GET /api/search` 省略 `source`（或给 `source=local`）使用 M2 §15.5 原响应与游标。显式 `source=server&accountId=<id>` 选择一个账号，继承 M2 `q`、范围过滤、分页、排序和分面语义，`q` trim 后必须非空且 ≤256 字节。过滤和排序按本地同账号记录核对，远端查询不能扩大权限或把未匹配结果伪装成命中。

选用服务器源时，原 `{items,nextCursor,facets}` 额外包含 `source:"server"|"local"`、`fallback:null|"unsupported"|"unavailable"|"timeout"|"incomplete"`。范围沿用 M2 §15.5 的真实目录和搜索偏好。带 `folderId` 时只查该账号指定的合格目录。省略时查该账号下全部合格目录，按 M2 规则处理禁搜目录及 Trash/Junk 的显式允许。IMAP 在范围内每个真实目录执行 `SEARCH`/`UID SEARCH`。Graph 调用同账号 `$search`；带目录时在上游或本地完整结果中限定该目录，省略时覆盖账号范围。结果按原生身份映射为已有同账号本地 ID，去重。

一次查询共用 3 秒的远端截止时间及 1000 个候选上限，两者覆盖目录查询、Graph 后续页、汇总与核对。只有整个指定范围可证实完整时才标 `source:"server"` 并基于完整结果计算计数和分面。任一目录或后续页无法完成时丢弃本次全部远端结果，重新运行**同一账号和目录范围、相同筛选**的 M2 本地查询，返回 `source:"local"` 和稳定原因。`timeout` 表示超过总截止时间；`incomplete` 表示结果受上限截断、上游无法保证完整或有远端候选无法映射到本地副本；`unsupported` 表示无合格查询范围、提供方或请求条件不受支持（含不支持的 IMAP 字符集、POP3/EWS）；`unavailable` 表示上游拒绝、断线或账号认证故障。局部命中不与本地结果混合。UI 保留正常同步和刷新动作，不显示上游原文或凭据。未知账号或异账号目录为 404；应用 bearer 无效为 401，二者不降级。

服务器源成功场景使用有界内存快照，其中冻结排序键及分页前分面。游标绑定实际来源、规范化查询、筛选和账号，快照 TTL 120 秒，最多 32 项；游标无效/过期/范围或来源变化时从第一页开始。客户端显示「服务器搜索」或「本地索引」及可选降级原因。分别覆盖 IMAP 和 Graph 的单目录和账号全范围查询。跨两个合格目录的夹具验证全部目录命中和完整分面，并验证任何部分失败时的整条同范围本地回退。另覆盖 IMAP 字符集降级、Graph 后续页与总超时、POP3/EWS 回退、账号越界、去重，以及 M2 无 `source` 时的原响应形状和对未知账号筛选仍返回 200 空结果。真实服务覆盖按提供商手工记录。

```http
GET /api/search?source=server&accountId=<account-id>&q=project&limit=20
Authorization: Bearer <token>
```

例如 POP3 账号的空命中响应为 `{"items":[],"nextCursor":null,"facets":{"people":[],"folders":[],"dates":[]},"source":"local","fallback":"unsupported"}`。

## 4. 打印与 PDF（AC-M3-08）

`PrintDocument` 为 `{kind:"message",messageId:string}` 或 `{kind:"calendar",from:string,to:string,timezone:string}`，日历日期范围使用 §2 的绝对区间与范围上限。`GET /api/print/printers` 返回 200 `{items:{id:string,name:string,isDefault:boolean}[],systemAvailable:boolean}`。打印机 ID 由本机打印后端枚举并重新核对，客户端不传命令或文件路径。

| 请求 | 成功响应 |
| --- | --- |
| `POST /api/print/preview {document:PrintDocument}` | 200 `application/pdf` 下载字节，iced 在应用内预览。 |
| `POST /api/export/pdf {document:PrintDocument}` | 200 `application/pdf` 下载字节，与预览使用同一版面生成器。 |
| `POST /api/print {document:PrintDocument,printerId:string,copies:number,requestId:string}` | Linux CUPS 正式提交 → 202 `{jobId:string}`，`copies` 为 1–10。相同 `requestId` 和请求体在进程内重试复用已接受结果，异内容为 409；后台移除 10 分钟未使用的受理记录。 |

仅使用已净化内容、内建字体及本地可用附件元数据，远程资源始终不加载。预览与导出无打印副作用。采用 A4、12 mm 页边距、CJK 字体和分页页码，日历按所选时区输出。输出上限 200 页及 64 MiB，返回成功前校验。Linux 使用本地 CUPS 执行自动验收。Windows/macOS 走本机系统打印手工清单及 PDF 导出门禁，客户端可通过用户明确确认将此 PDF 交给系统打印。没有可用系统后端返回 409，可继续导出。远端确认失败或结果未知不给成功 ID，状态无法确认时要求用户先核查打印队列。临时 PDF 在完成、失败和取消后清理。

```http
POST /api/export/pdf
Authorization: Bearer <token>
Content-Type: application/json

{"document":{"kind":"message","messageId":"local-message-id"}}
```

## 5. 高级导入、导出、备份（AC-M3-09）

保持 M2 §15.7 EML 正常入口。新增上传均为 `multipart/form-data`，恰有 `file` 一份，mbox 同时要求 `accountId`，可给该账号唯一 `folderId`，缺省为本地 Inbox。下载使用由服务端生成的文件名。所有导入在临时空间完成完整格式和归属验证，再原子提交到现有实体和变更日志。处理按块流式运行，合法 100 MiB fixture 必须通过，不将整包或所有邮件保存在内存。单上传 2 GiB，单条 MIME/记录 32 MiB，单条联系人或日历文本 256 KiB。无 PST。

| 请求 | 成功响应 |
| --- | --- |
| `POST /api/io/mbox` | 201 `{imported:number,duplicates:number}`，全重复时 200。按文件顺序与账号范围导入，去重、来源、发送标记和 provider 隔离沿用 §15.7。 |
| `POST /api/io/mbox/export {messageIds:string[]}` | 200 `application/mbox`，首次出现次序去重；验证所有 ID，单次最多 10,000 封。采用 mboxrd，保留已存 RFC 5322 与可恢复字节并正确转义 `From `。 |
| `POST /api/io/vcard` / `GET /api/io/vcard` | 导入 201 `{imported,duplicates}`，全重复 200；导出 200 `text/vcard`。接受 UTF-8 vCard 3.0/4.0 的 `FN`、`EMAIL`，按邮件非破坏性去重，导出 4.0。 |
| `POST /api/io/ics` / `GET /api/io/ics` | 导入 201 `{imported,duplicates}`，全重复 200；导出 200 `text/calendar`。本地 VEVENT/VTODO 和 §2 重复范围，按 UID 去重并规范化时间；普通导入不触发邀请答复。 |
| `GET /api/io/profile` / `POST /api/io/profile` | 导出 200 `application/zip`；恢复 200 `{ok:true}`，恢复需额外表单字段 `confirm=true`，缺失返回 409。 |

`profile` ZIP v1 的根目录只有 `manifest.json`、`profile.json`、`settings.json`、`contacts.vcf`、`calendar.ics`、`rules.json`、`themes.json`。`manifest.json` 为 `{schemaVersion:1,files:{path:string,sha256:string,size:number}[]}`，列出余下六个文件，SHA-256 为小写十六进制。档案和公开偏好使用现有 HTTP 字段，联系人、日历文件同上述导出；`rules.json` 为 `{categories:Category[],mailRules:Rule[],taskRules:TaskRule[],seedMarkers:string[]}`，`themes.json` 为 `ThemeManifestV1[]`。包含自定义主题定义和选择。联系组作为 vCard 4.0 的 `KIND:group` 与 `MEMBER:urn:uuid:…` 导入/导出，联系人按其 `UID` 新旧映射还原成员，外部普通 vCard 导入也可用 `MEMBER:mailto:…` 但须唯一可解析。恢复合并已知设置，档案冲突按用户确认替换。分类按现有名称唯一性重用；规则比对作用域、名称、重新绑定的分类 ID 和 AST，完全一致才复用，只有名称相同而内容不同的拒绝。联系人按规范化邮箱唯一映射，日历按 UID；同一自然键发生歧义或内容冲突时返回 409，已有未列出的本地实体保留。种子标记只接受当前已定义的邮件种子初始化/删除标记，导入空库时在种子初始化前恢复，合并时不删除现有行。未知字段、悬挂引用及损坏摘要在提交前拒绝。相同包重复恢复无重复写入。ZIP 拒绝非列举文件、重复条目、链接、可执行路径、非普通相对路径和加密条目；压缩后及展开均受 2 GiB 总限制。备份不包含任何邮箱/LLM 凭据、主密钥、密钥库私密材料、账号连接、原邮件/附件、待发邮件、扩展模块、扩展授权或远程图片例外。恢复不接触 M1 前的旧 `.data/`，不替换原始 SQLite 文件。

## 6. 事件与持久化

M3 业务帧仍由 `GET /api/events` 单一流发出，遵守 §9 和 M2 补充线协议。所有新增帧使用进程 `<epoch>:<seq>`，可按 `Last-Event-ID` 重放。遇到 `resync` 重读当前视图；旧客户端忽略未知事件。未列出的副作用由现有 `send` 等事件或显式复读处理。

| 新事件 | `data` JSON 形状 | 用途 |
| --- | --- | --- |
| `keys-changed` | `{scheme:"pgp"\|"smime",keyId:string}` | 密钥生成/导入更新/删除提交后重读管理列表。 |
| `calendar-changed` | `{itemId:string}` | 已提交日历事件/任务的实际变更或删除，包含邀请联动的日历项。客户端重读当前范围。 |
| `invite-changed` | `{inviteId:string,messageId:string}` | 上游邀请更新、取消或用户答复提交后刷新该原件的邀请投影。 |
| `calendar-reminder` | `{itemId:string,occurrenceId:string,reminderId:string,reminderAt:string}` | 本地截止时刻到达；提醒 ID 按发生实例和分钟偏移确定，客户端对该 ID 去重，重放/重连不再次发系统提示。 |
| `extensions-changed` | `{extensionId:string}` | 安装、启停、授权变化、卸载后重读扩展及 hooks。 |
| `themes-changed` | `{activeId:string}` | 主题目录/选择提交后重读主题与激活标识。 |

批量导入成功后按实际变更实体各发相应失效（纯重复不发）。事件只传标识，`change_log` 在同事务写入最小必要元数据，不记明文私钥、收件人列表、邮件正文、模块、包字节、解密结果或打印内容。M3 `lock`/`unlock` 与打印查询可为进程内状态；持久变更均有日志。错误路径只给可读脱敏提示，跟踪查因不得读取用户凭据。

## 7. 迁移与分线入口

M2 基线迁移 0001–0006 原样保留。下表是分配给集成者的迁移槽，各作者只提交自己的 SQL、回滚 fixture 和有限共享接线；同一工作树只由集成者串行登记。拒绝倒序、覆盖旧版本和把应用私有数据读自旧 TS 库。

| 迁移/分线 | 写入边界和正常入口 |
| --- | --- |
| `0007_message_security.sql` | 密钥库加密元数据、密钥归属/用途和安全发件选择；Key Manager、阅读器的验证/解密与撰写加密选择。复用当前 `mc-mail::pgp/smime`、`mc-store::repos::keys`、附属 keys 路由和现有 outbox。 |
| `0008_calendar_invites.sql` | 本地事件、日历任务、UID/邀请台账及提醒送达去重；日历页、阅读器邀请动作、ICS 导入导出、普通 outbox 回复。复用 `mc-mail::ics/imip`、`mc-store::repos::calendar` 和现有 calendar 路由。 |
| `0009_extensions.sql` | 安装模块摘要、版本、清单、启用状态及明确授权；设置/扩展管理页、已有工具栏、邮件列表和撰写动作经 HTTP 接入 `mc-ext`。 |
| `0010_themes.sql` | 已校验主题清单；继续使用公开设置 `themeId`，设置页和 iced 语义 token 取相同激活版本。 |
| 搜索、打印及高级 I/O | 复用 M2 搜索索引、PDF 进程内作业与既有邮件、联系人、规则和日历实体，无独立迁移。实际新增数据约束须由集成者单独分配后验证旧库前滚。 |

每个有迁移的分线独立验证真实 M2 数据库前滚、重启读回、失败回滚和旧序号不变。HTTP/共享 serde 注册、SSE 枚举和 iced 根消息接线由集成者合并。先接通响应类型、服务路由及真实界面入口，再做跨功能场景，UI 不直接引用 `mc-store` 或扩展运行时。服务器无新插件/桌面二进制 IPC。依赖更新锁定在 `Cargo.lock` 并单独记录；预留旧 build 工作流时，在现有 Rust CI 上追加平台打包，跨功能验收用回环传输、合成密钥/证书、合成邀请、可控搜索/打印后端、合法与损坏的导入夹具，比较真实 HTTP 和窗口状态。

AC-M3-10 使用 cargo-packager 生成 Linux、Windows、macOS 安装包，记录版本、图标和数据目录，Linux 做独立安装/启动冒烟，其他平台按 `docs/manual-verification-rust.md` 验收。AC-M3-11 报告机器、环境及样本数，实测 10,000 封列表滚动/选择 p95、1,000 任务甘特拖动/缩放每次 ≤500 ms、冷启动 <5 s。AC-M3-12 保留秘密/HTML/密钥负例，扩展只跑安全合成探针，`cargo deny check licenses advisories` 不含阻断项。AC-M3-13 重跑全部 M1/M2 A/B 及契约，M3 的阶段缺席断言保留在归档 M1/M2。AC-M3-14 的真实邮箱、证书、LLM、各平台 IME/系统通知/打印只用独立手工清单。最终证据路径为 `evidence/m3/`，索引 `docs/rust/EVIDENCE_M3.md`。
