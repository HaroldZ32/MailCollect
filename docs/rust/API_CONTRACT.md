# MailCollect Rust/iced — HTTP/SSE API 契约（冻结）

- **版本**：v1.0（FROZEN） · 2026-11-12
- **状态**：冻结。M1 验收（AC-M1-02 / C1）以本文件为准。任何与 v1.1 参考实现的有意偏离，必须在
  [§10 有意差异](#10-有意差异deliberate-differences) 中列出并给出理由；未列出的偏离视为缺陷。
- **范围**：Rust 服务端（`mc-server`）对 iced 客户端（`mc-app`）暴露的本地 HTTP/JSON + SSE 契约。
  这是 UI ↔ 服务端之间的**唯一**传输；不得新增 WebSocket、gRPC、业务 IPC 或文件轮询通道。
- **冻结来源**（按优先级）：
  1. `packages/shared/src/api.ts` — FROZEN wire DTO 与端点注释；
  2. `packages/shared/src/domain.ts` — FROZEN domain DTO；
  3. `packages/shared/src/rules.ts` — 规则 AST（`RuleTree`，由 rules-ast 车道单独移植）；
  4. `apps/server/src/app.ts`、`apps/server/src/routes/{accounts,mail,rules,send,errors}.ts`
     — v1.1 参考实现的实际行为；
  5. `.mpd/cellwork/cell-20261112T013402072Z/requirements.md` — C1/C3/C6、AC-M1-02/03。
- **读者**：`shared-types`、`server-core`、`server-routes-*`、`server-sse`、`contract-tests`、
  `app-net` 的实现者与验证者。
- **规范用语**：MUST / MUST NOT / SHOULD / MAY 按 RFC 2119 语义使用。

---

## 目录

1. [通用约定](#1-通用约定)
2. [端点索引（一行一个端点）](#2-端点索引一行一个端点)
3. [健康、档案、引导与设置](#3-健康档案引导与设置)
4. [账号与 LLM 配置](#4-账号与-llm-配置)
5. [文件夹、邮件与附件](#5-文件夹邮件与附件)
6. [任务、同步与抽取](#6-任务同步与抽取)
7. [分类与规则](#7-分类与规则)
8. [草稿、发件箱与发送](#8-草稿发件箱与发送)
9. [SSE 事件流](#9-sse-事件流)
10. [有意差异（Deliberate Differences）](#10-有意差异deliberate-differences)
11. [参考实现边界与契约澄清](#11-参考实现边界与契约澄清)
12. [M2/M3 预留端点（非 M1 冻结面）](#12-m2m3-预留端点非-m1-冻结面)
13. [契约测试清单（AC-M1-02）](#13-契约测试清单ac-m1-02)
14. [明确不做 / 未决](#14-明确不做--未决)

---

## 1. 通用约定

### 1.1 传输与地址

| 项 | 约定 |
|---|---|
| Base URL | `http://127.0.0.1:<port>` |
| 路径前缀 | `/api`（常量 `API_PREFIX`） |
| 绑定 | 仅回环地址；不启用 TLS（本机信任边界） |
| 端口 | 由 `server-core` 启动时确定（配置或随机）；客户端经本地握手（环境/CLI/启动输出）获得，不属于 HTTP 契约 |
| 编码 | JSON 一律 UTF-8；请求/响应 `Content-Type: application/json` |
| 版本 | 无 URL 版本段；契约破坏性变更必须升本文档版本并记录在 §10 |

客户端 MUST NOT 假设服务端是长驻进程的外部依赖：服务端可由 iced 客户端拉起，也可连接已运行的实例；
两种方式使用同一契约。

### 1.2 标识与时间

- 所有 `id` 字段是**不透明非空字符串**。客户端 MUST NOT 解析其结构，也 MUST NOT 假设它是 UUID。
  （邮件 id 可能由 IMAP UID、POP3 UIDL、Graph message id 派生。）
- 时间戳为 RFC 3339 / ISO 8601 字符串。服务端落库的邮件时间（`sentAt`）规范化为 UTC `Z`；
  服务端生成的时间（`createdAt`、`updatedAt`、`savedAt`、`sentAt` 等）均为 UTC `Z`。
  客户端 MUST 按 RFC 3339 解析，不能按字符串字面量做跨时区排序。
- 布尔值只用 JSON `true` / `false`；`null` 与“字段缺省”语义不同（缺省 = 未提供/未变更，
  `null` = 显式清空，仅在类型声明允许处出现）。
- 未知响应字段客户端 MUST 忽略（前向兼容）；未知请求字段服务端 SHOULD 忽略，
  除非该端点明确声明会拒绝（见各端点说明）。

### 1.3 鉴权与 401

除 `GET /api/health` 外，所有 `/api/*` 请求 MUST 携带：

```
Authorization: Bearer <token>
```

- `token` 每次服务端启动生成（可由环境变量覆盖），服务端 MUST 用常量时间比较。
  token MUST NOT 写入磁盘、日志、响应体或错误消息。
- **唯一例外**：`GET /api/events`（SSE）。由于浏览器 `EventSource` 无法设置请求头，
  该端点允许在**没有** `Authorization` 头时改用 `?token=<token>` 查询参数。
  - `Authorization` 头携带 Bearer token 时只认头（错误的 Bearer token → 401，不回退）；
    头缺失或不是 `Bearer ` 形态时才读取查询参数。
  - 其它端点 MUST NOT 接受查询参数形式的 token。
  - 该例外的信任边界是：只绑定 127.0.0.1 + 每次启动随机 token + 仅 SSE 路径。
- 缺少或错误的 token → **401**：

```json
{ "error": { "code": "unauthorized", "message": "缺少或错误的访问令牌" } }
```

- 适配器认证失败（IMAP/SMTP/EWS/Graph）同样映射为 **401**，但错误码与消息来自该操作，
  客户端应以“重新登录/检查密码”呈现（见 §5、§8）。
- `GET /api/health` 无鉴权；这是唯一的免鉴权端点。
- CORS：Rust 服务端面向非浏览器客户端，M1 **不要求** CORS 响应头，`OPTIONS` 可以返回 404。
  未来 Web 前端接入时以新增方式加 CORS，不改变本契约（见 §10 D5）。

### 1.4 错误形状与状态码

所有**失败**响应（除 §1.4.2 列出的非信封成功形状）使用同一个错误信封：

```ts
type ApiErrorCode =
  | "unauthorized"     // 401
  | "not_found"        // 404
  | "invalid_input"    // 400，或 409（冲突/需二次确认）
  | "upstream_error"   // 502（邮件服务器/协议/上游不可用）
  | "internal";        // 500

interface ApiErrorBody {
  error: { code: ApiErrorCode; message: string };
}
```

- 响应体 MUST 恰好是 `{ "error": { "code": ..., "message": ... } }`；不增加顶层字段。
- `message` 是人类可读文本（中文），**不是**协议。客户端 MUST 依据 HTTP 状态码 + `code` 分支，
  MUST NOT 对 `message` 做字符串匹配。
- `message` MUST NOT 包含密码、token、client secret、LLM key 或带内嵌凭据的 URL；
  服务端在出站前必须做脱敏（redaction）。
- 状态码映射：

| HTTP | code | 何时 |
|---|---|---|
| 200 | — | 读取成功；多数写操作成功 |
| 201 | — | 新建资源（账号、分类、规则、LLM 配置） |
| 202 | — | 已受理的后台动作（`accounts/:id/login`、`rules/recompute`） |
| 400 | `invalid_input` | 请求体/查询参数不合法（含 JSON 语法错误、类型错误、枚举错误、AST 校验失败） |
| 401 | `unauthorized` | 缺失/错误 token；邮件适配器认证失败 |
| 404 | `not_found` | 资源不存在；**未知 `/api/*` 路径或方法** |
| 409 | `invalid_input` | 冲突（分类重名、删除非空分类未带 `confirm=true`） |
| 502 | `upstream_error` | 邮件服务器/协议/附件通道不可用、不可重试的投递失败 |
| 500 | `internal` | 未预期内部错误（消息不得含 SQL/堆栈/凭据） |

- 未知路径或方法 MUST 返回 404 错误信封（不是 HTML，也不是 405 空体）。
- 请求体为空、`null`、或不是 JSON 对象时：按端点要求返回 400 `invalid_input`；
  唯二例外是 `POST /api/extract` 与 `POST /api/rules/recompute`（空体合法，见各节）。

#### 1.4.1 非信封成功形状（明确冻结）

以下成功响应**不是** `data` 包装，也不是错误信封，客户端按原样解析：

| 端点 | 成功体 |
|---|---|
| `GET /api/onboarding`、`PUT /api/onboarding` | `InitState` 本体 |
| `POST /api/accounts/discover` | `DiscoverAccountResponse` 本体（失败也是 200 + `ok:false`） |
| `POST /api/accounts/:id/autodiscover` | `AutodiscoverResponse` 本体（失败也是 200 + `ok:false`） |
| `POST /api/accounts/:id/verify` | `VerifyAccountResponse` 本体；`ok:false` 时 HTTP 400，但**不是**错误信封 |
| `POST /api/llm/test` | `LlmTestResponse` 本体；连接/鉴权/超时失败是 200 + `ok:false, detail`，**不是** 502 |
| `GET /api/rules/recompute/:jobId` | `RecomputeProgress` 本体 |
| `GET /api/messages/:id/attachments/:attachmentId` | 二进制字节 + 响应头（非 JSON） |

这些端点的“业务失败”用 200/400 + `{ok:false, detail}` 表达；只有鉴权失败、路径不存在、
请求参数结构错误才使用错误信封。

#### 1.4.2 服务端副作用与 SSE

写操作可能产生 SSE 事件（任务、分类、重算、发送状态等）。HTTP 响应成功**不**代表后台
副作用已经完成；客户端 MUST 以 SSE 事件或后续读取作为最终状态（见 §9）。

### 1.5 分页与游标

M1 只有两个分页/增量端点：

| 端点 | 分页方式 | 默认 | 上限 |
|---|---|---|---|
| `GET /api/messages` | `limit` + 不透明 `cursor` | 50 | 200 |
| `GET /api/sync/changes` | `since` + `limit` | 500 | 2000 |

- `limit`：合法的正数先**向下取整**再夹到 `[1, 上限]`（`1.5 → 1`，`0.5 → 0 → 夹到 1`，
  `999 → 上限`）；`<= 0` 或非数字（`NaN`）才视为未提供、使用默认值。不返回 400。
- `cursor` 是服务端生成的**不透明**字符串，客户端 MUST 原样回传，MUST NOT 解析或构造。
  - 参考实现编码为 `base64url("<sentAt>|<id>")`，但这不是协议，Rust 实现可以不同。
  - 非法/损坏的 `cursor` MUST 被忽略（按第一页处理），不得 500。
  - 更换任一筛选条件（`accountId`、`folder`、`categoryIds`、`search`、`unreadOnly`）后，
    客户端 MUST 丢弃旧游标；跨筛选复用游标的结果未定义。
- `GET /api/messages` 的页序冻结为 **`sentAt DESC, id DESC`**。游标是 `(sentAt, id)` 键集分页：
  并发新增邮件不会造成重复或漏页（新邮件只出现在第一页头部）。
- `nextCursor: null` 表示没有更多页。
- `GET /api/sync/changes` 的 `since` 是**排他**下界（只返回 `seq > since`），`limit` 默认 500、
  范围 1..2000；返回按 `seq ASC`，`head` 是当前最大 `seq`（空库为 0）。客户端用最后一条 `seq`
  或 `head` 作为下次 `since`。无 `nextCursor`。
- 其余列表端点（tasks/folders/drafts/outbox/rules/categories/accounts）在 M1 **不分页**，
  返回完整列表；排序见各节。客户端必须按返回顺序渲染（或自行稳定排序），不能假设可截断。

### 1.6 安全不变量（全端点适用）

- 任何响应、SSE `data`、错误 `message` MUST NOT 出现：账号密码、SMTP/EWS 密码、Graph token、
  LLM API key、client secret、带 `user:pass` 的 URL。
- `AccountView.hasSecret` / `hasSmtpPassword` / `LlmConfigView.hasKey` 只表达“是否已存”，
  MUST NOT 反推或返回明文。
- 附件按字节下载，服务端 MUST NOT 执行或渲染附件内容；下载响应必须带
  `Content-Disposition: attachment` 与 `X-Content-Type-Options: nosniff`（见 §5.6）。
- 邮件 HTML 由服务端净化（白名单）后才进入 `body.html`；客户端 MUST NOT 默认加载远程资源
  （图片/样式/字体等），除非用户明确放行（M1 默认阻断，M2 放行 UI）。

---

## 2. 端点索引（一行一个端点）

约定：`Bearer` 表示按 §1.3 鉴权；`—` 表示无请求体；“错误”列只列**该端点特有**的错误，
通用 401（除 health 外）与 404（路径不存在）不再重复。“AC”列省略 `AC-` 前缀。
分页/游标参数见 §1.5；各列表端点的排序、过滤与游标语义见对应章节。

### 2.1 基础

| # | 方法 | 路径 | 请求 | 成功 | 响应 | 特有错误 | AC |
|---|---|---|---|---|---|---|---|
| 1 | GET | `/api/health` | —（**免鉴权**） | 200 | `HealthResponse` | — | M1-02/03 |
| 2 | GET | `/api/profile` | — | 200 | `{profile: UserProfile\|null}` | — | M1-02/08 |
| 3 | PUT | `/api/profile` | `UpsertProfileInput` | 200 | `{profile: UserProfile}` | 400 姓名必填 | M1-02/08 |
| 4 | GET | `/api/onboarding` | — | 200 | `InitState` | — | M1-02/08 |
| 5 | PUT | `/api/onboarding` | `UpdateOnboardingInput` | 200 | `InitState` | 400 字段类型 | M1-02/08 |
| 6 | GET | `/api/settings` | — | 200 | `{settings: AppSettings}` | — | M1-02 |
| 7 | PUT | `/api/settings` | `Partial<AppSettings>` | 200 | `{settings: AppSettings}` | 400 非法键/类型 | M1-02 |

### 2.2 账号与 LLM

| # | 方法 | 路径 | 请求 | 成功 | 响应 | 特有错误 | AC |
|---|---|---|---|---|---|---|---|
| 8 | GET | `/api/accounts` | — | 200 | `{items: AccountView[]}` | — | M1-02 |
| 9 | POST | `/api/accounts` | `CreateAccountInput` | 201 | `{account: AccountView}` | 400 校验失败 | M1-02/08 |
| 10 | PATCH | `/api/accounts/:id` | `UpdateAccountInput` | 200 | `{account: AccountView}` | 400 校验失败；404 账号不存在 | M1-02/08 |
| 11 | DELETE | `/api/accounts/:id` | — | 200 | `{ok: true}` | 404 账号不存在 | M1-02/08 |
| 12 | POST | `/api/accounts/discover` | `DiscoverAccountInput` | 200 | `DiscoverAccountResponse` | 400 输入非法 | M1-02/08 |
| 13 | POST | `/api/accounts/:id/autodiscover` | — | 200 | `AutodiscoverResponse` | 404 账号不存在 | M1-02/08 |
| 14 | POST | `/api/accounts/:id/verify` | — | 200 / 400 | `VerifyAccountResponse` | 400 `ok:false`（非信封；账号不存在也走这里） | M1-02/08 |
| 15 | POST | `/api/accounts/:id/login` | — | 202 | `{ok: true}` + SSE | 404 账号不存在 | M1-02/06 |
| 16 | POST | `/api/llm/test` | `LlmTestInput` | 200 | `LlmTestResponse` | 400 输入非法 | M1-15 |
| 17 | GET | `/api/llm/configs` | — | 200 | `{items: LlmConfigView[]}` | — | M1-15 |
| 18 | POST | `/api/llm/configs` | `LlmConfigInput` | 201 | `{config: LlmConfigView}` | 400 baseUrl/model 必填 | M1-15 |
| 19 | POST | `/api/llm/configs/:id/default` | — | 200 | `{ok: true}` | 404 配置不存在 | M1-15 |
| 20 | DELETE | `/api/llm/configs/:id` | — | 200 | `{ok: true}` | 404 配置不存在 | M1-15 |

### 2.3 文件夹、邮件与附件

| # | 方法 | 路径 | 请求 | 成功 | 响应 | 特有错误 | AC |
|---|---|---|---|---|---|---|---|
| 21 | GET | `/api/folders?accountId=` | — | 200 | `{items: Folder[]}` | 400 `accountId` 必填；404 账号不存在 | M1-02/09 |
| 22 | GET | `/api/messages?…` | 查询参数 | 200 | `MessageListResponse` | —（非法 `limit`/`cursor` 按 §1.5 忽略，不 400） | M1-02/09/11 |
| 23 | GET | `/api/messages/:id` | — | 200 | `MessageDetailResponse` | 404 邮件不存在 | M1-02/09 |
| 24 | GET | `/api/messages/:id/attachments` | — | 200 | `AttachmentListResponse` | 404 邮件不存在；502 上游不可用 | M1-02/09 |
| 25 | GET | `/api/messages/:id/attachments/:attachmentId` | — | 200 | 二进制 + 头 | 404 邮件/附件不存在；502 上游不可用 | M1-02/09/10 |
| 26 | PATCH | `/api/messages/:id` | `UpdateMessageInput` | 200 | `{ok: true; warning: string\|null}` | 400 `isRead` 非布尔；404 邮件/状态不存在；401/502 服务器失败 | M1-02/09 |
| 27 | POST | `/api/messages/:id/move` | `MoveMessageInput` | 200 | `{ok: true; folder: string; warning: string\|null}` | 400 `folder` 必填；404；401/502 | M1-02/09 |
| 28 | DELETE | `/api/messages/:id?permanent=` | — | 200 | `{ok: true; folder: string\|null; warning: string\|null}` | 404；401/502 | M1-02/09 |

### 2.4 任务、同步与抽取

| # | 方法 | 路径 | 请求 | 成功 | 响应 | 特有错误 | AC |
|---|---|---|---|---|---|---|---|
| 29 | GET | `/api/tasks?…` | 查询参数 | 200 | `TaskListResponse` | 400 非法 `status`（见 §6.1） | M1-02/17 |
| 30 | PATCH | `/api/tasks/:id` | `UpdateTaskInput` | 200 | `{task: Task}` | 400 字段非法；404 待办不存在 | M1-17 |
| 31 | POST | `/api/tasks/bulk` | `BulkDecisionInput` | 200 | `{items: Task[]}` | 400 字段非法 | M1-17 |
| 32 | POST | `/api/sync` | `SyncRequest` | 200 | `SyncResponse` | 404 账号不存在 | M1-02/03/04 |
| 33 | POST | `/api/extract` | `ExtractRequest`（可空，见 §6.5） | 200 | `{ok: true}` | — | M1-02/16 |
| 34 | GET | `/api/sync/changes?since=&limit=` | 查询参数 | 200 | `SyncChangesResponse` | — | M1-21 |

### 2.5 分类与规则

| # | 方法 | 路径 | 请求 | 成功 | 响应 | 特有错误 | AC |
|---|---|---|---|---|---|---|---|
| 35 | GET | `/api/categories` | — | 200 | `{items: Category[]}` | — | M1-02/12 |
| 36 | POST | `/api/categories` | `CreateCategoryInput` | 201 | `{category: Category}` | 400 名称非法/`未分类`；409 重名 | M1-12 |
| 37 | PATCH | `/api/categories/:id` | `UpdateCategoryInput` | 200 | `{category: Category}` | 400 `未分类`只读/字段非法；404；409 重名 | M1-12 |
| 38 | DELETE | `/api/categories/:id?confirm=` | — | 200 | `{ok: true}` | 400 `未分类`只读；404；409 非空未确认 | M1-12 |
| 39 | GET | `/api/rules` | — | 200 | `{items: Rule[]}` | — | M1-02/12 |
| 40 | POST | `/api/rules` | `CreateRuleInput` | 201 | `{rule: Rule}` | 400 AST/字段非法；404 目标分类不存在 | M1-12/13 |
| 41 | PATCH | `/api/rules/:id` | `UpdateRuleInput` | 200 | `{rule: Rule}` | 400 AST/字段非法；404 规则/分类不存在 | M1-12/13 |
| 42 | DELETE | `/api/rules/:id` | — | 200 | `{ok: true}` | 404 规则不存在 | M1-12 |
| 43 | POST | `/api/rules/reorder` | `ReorderRulesInput` | 200 | `{items: Rule[]}` | 404 任一 id 不存在 | M1-12 |
| 44 | POST | `/api/rules/recompute` | `RecomputeRequest`（可空） | 202 | `RecomputeResponse` | 400 请求体非法 | M1-12 |
| 45 | GET | `/api/rules/recompute/:jobId` | — | 200 | `RecomputeProgress` | 404 作业不存在 | M1-12 |

### 2.6 草稿、发件箱与发送

| # | 方法 | 路径 | 请求 | 成功 | 响应 | 特有错误 | AC |
|---|---|---|---|---|---|---|---|
| 46 | GET | `/api/drafts?accountId=` | — | 200 | `{items: Draft[]}` | 404 账号不存在（带过滤时） | M1-02/09 |
| 47 | GET | `/api/drafts/:id` | — | 200 | `{draft: Draft}` | 404 草稿不存在 | M1-02/09 |
| 48 | PUT | `/api/drafts` | `SaveDraftInput` | 200 | `{draft: Draft}` | 400 字段非法；404 账号不存在 | M1-02/09 |
| 49 | DELETE | `/api/drafts/:id` | — | 200 | `{ok: true}` | 404 草稿不存在 | M1-02/09 |
| 50 | GET | `/api/outbox?…` | 查询参数 | 200 | `{items: OutboxItem[]}` | 400 `status` 非法；404 账号不存在 | M1-02/09 |
| 51 | POST | `/api/outbox` | `{accountId, message}` | 200 | `{item: OutboxItem}` | 400 字段非法；404 账号不存在 | M1-02/09 |
| 52 | POST | `/api/outbox/:id/retry` | — | 200 | `{item: OutboxItem}` | 400 已发送/发送中；404 条目不存在 | M1-02/09 |
| 53 | DELETE | `/api/outbox/:id` | — | 200 | `{item: OutboxItem}`（删除前快照） | 400 发送中；404 条目不存在 | M1-02/09 |
| 54 | POST | `/api/send` | `SendMessageInput` | 200 | `SendMessageResponse` | 400 字段非法；401 适配器认证失败；404 账号/被回复邮件不存在；502 不可重试投递失败 | M1-02/09 |

### 2.7 SSE

| # | 方法 | 路径 | 请求 | 成功 | 响应 | 特有错误 | AC |
|---|---|---|---|---|---|---|---|
| 55 | GET | `/api/events` | `Authorization` 或 `?token=`；可选 `Last-Event-ID` | 200 | `text/event-stream` | 401 | M1-02/03 |

> **已废弃（有意不实现）**：`GET /api/emails`、`GET /api/emails/:id`。见 §10 D1。
> 对这两个路径的请求按未知路径处理，返回 404 `not_found`。

---

## 3. 健康、档案、引导与设置

### 3.1 `GET /api/health` — 免鉴权

```ts
interface HealthResponse {
  ok: true;
  status: "ok";          // 兼容 rust-smoke 的既有断言，固定字面量 "ok"（§10 D12）
  version: string;      // mc-server 的 crate 版本，如 "0.1.0"
  dbPath: string;       // 固定字面量 "sqlite"（不是真实路径，勿解析）
  hasProfile: boolean;  // user_profile 是否已存在
  accountCount: number; // 账号总数
}
```

- 200；无鉴权；不触发任何数据库写。
- `status` 与 `dbPath` 都是冻结的兼容字段：`scripts/rust-smoke.sh` 断言响应包含
  `"status":"ok"`，而 v1.1 客户端要求 `ok` / `version` / `hasProfile` / `accountCount`。
  两个字段都必须输出（§10 D12）。
- `dbPath` 保持 v1.1 的线格式字面量 `"sqlite"`，避免客户端把本地路径当契约（§10 D10）。
- 启动 smoke 用它判断服务端就绪。

### 3.2 `GET /api/profile` / `PUT /api/profile`

```ts
interface UserProfile {
  id: string;
  displayName: string;
  aliases: string[];   // 姓名变体
  emails: string[];    // 属于本人的邮箱地址
  timezone: string;    // IANA，如 "Asia/Shanghai"
  createdAt: string;
  updatedAt: string;
}

interface UpsertProfileInput {
  displayName: string;
  aliases: string[];
  emails: string[];
  timezone: string;
}
```

- `GET` → 200 `{ profile: UserProfile | null }`；未建档时 `profile: null`。
- `PUT`：
  - `displayName` trim 后必须非空，否则 400 `invalid_input`（“姓名必填”）。
  - `aliases` / `emails` 非数组或含假值项时按空数组/过滤处理（参考行为为过滤掉空串）。
  - `timezone` 缺省/空串 → `"Asia/Shanghai"`。
  - 200 `{ profile: UserProfile }`；重复 PUT 幂等。
  - 副作用：保存档案可能触发“点名给我”种子规则的重新展开（由规则车道实现，
    不影响本响应形状）。

### 3.3 `GET /api/onboarding` / `PUT /api/onboarding`

```ts
interface InitState { completed: boolean; skipped: boolean; }

interface UpdateOnboardingInput {
  completed?: boolean;
  skipped?: boolean;
}
```

- `GET` → 200 `InitState` 本体（未初始化 = `{completed:false, skipped:false}`）。
- `PUT` 是**部分更新**：未出现的字段保持不变；出现时必须为布尔，否则 400。
- 200 `InitState` 本体。
- 副作用：首次 `completed=true` 或 `skipped=true` 时，服务端幂等播种两条种子规则
  （“点名给我”“群发/通知”）；删除后不重播由 tombstone 保证。该副作用不改变响应形状。

### 3.4 `GET /api/settings` / `PUT /api/settings`（新增，见 §10 D2）

服务端持久化的应用偏好。iced 客户端不直接读写 SQLite，因此所有需要跨重启保存的
UI 偏好必须走这里。

```ts
interface AppSettings {
  schemaVersion: 1;
  themeId: string;                          // 默认 "default"；M3 主题 id
  notificationsEnabled: boolean;            // 默认 true（M2 使用）
  notificationSound: boolean;               // 默认 true（M2 使用）
  remoteContentDefault: "block" | "allow";  // 默认 "block"；M2 放行策略的全局默认
  htmlComposeDefault: boolean;              // 默认 false（M2 使用）
}
```

- `GET` → 200 `{ settings: AppSettings }`；服务端 MUST 把缺省键补成默认值后返回完整对象。
- `PUT`：请求体是 `AppSettings` 的**部分对象**（允许 `{}`）：
  - 出现的键必须是上表已知键，类型/枚举必须合法，否则 400 `invalid_input`。
  - `schemaVersion` 是只读输出字段：请求中出现即 400（避免客户端伪造迁移）。
  - 未出现的键保持不变；返回合并后的完整 `{ settings }`。
  - 客户端 MUST NOT 在 settings 中放任何凭据；服务端 SHOULD 拒绝值看起来像密钥的键（可选加固）。
- 并发写按最后写入生效（last-write-wins）；M1 单客户端。
- M2/M3 新增偏好键属于**新增**，不改变本端点形状（见 §12）。

---

## 4. 账号与 LLM 配置

### 4.1 账号 DTO

```ts
type MailProvider = "imap" | "pop3" | "graph" | "ews";
type MailAuthMode = "password" | "ntlm" | "oauth2" | "device-code";

interface AccountSendInput {
  smtpHost?: string;
  smtpPort?: number;          // 整数 1..65535
  smtpSecure?: boolean;
  smtpUser?: string;
  smtpPassword?: string;      // 唯一合法密文字段；加密存储，永不返回
  ewsUrl?: string;            // http(s)，禁止内嵌 user:pass；EWS 建议 https
  authMode?: MailAuthMode;
  signature?: string;         // ≤ 2000 字符；null 表示清除
  displayName?: string;       // ≤ 200 字符；null 表示清除
}

interface CreateAccountInput {
  provider: MailProvider;
  label: string;              // 空/缺省 → 用 email
  email: string;              // 必填
  config: Record<string, string>;  // 非密连接设置（host/port/tls/mailbox/user/clientId…）
  secret: string;             // 收信密码/令牌；Graph 可为空串
  send?: AccountSendInput;
}

interface UpdateAccountInput {
  label?: string;
  enabled?: boolean;
  config?: Record<string, string>;
  send?: AccountSendInput;
  secret?: string;            // 轮换收信密码/令牌
}

interface AccountSendConfig {
  smtpHost: string | null;
  smtpPort: number | null;
  smtpSecure: boolean;
  smtpUser: string | null;
  ewsUrl: string | null;
  authMode: MailAuthMode;
  signature?: string | null;
  displayName?: string | null;
}

interface AccountView {
  id: string;
  provider: MailProvider;
  label: string;
  email: string;
  enabled: boolean;
  hasSecret: boolean;                 // 只表达是否已存，永不回显
  lastSyncAt: string | null;
  createdAt: string;
  send?: AccountSendConfig | null;    // 无发信连接时为 null
  hasSmtpPassword?: boolean;
  signature?: string | null;
  displayName?: string | null;
}
```

### 4.2 账号端点行为

**`GET /api/accounts`** → 200 `{items: AccountView[]}`，按 `createdAt ASC`。
`config` 不返回；`secret` 永不返回。

**`POST /api/accounts`** → 201 `{account: AccountView}`。
校验失败返回 400 `invalid_input`，`message` 只描述问题、不回显值：

- `provider` 必须是 `imap|pop3|graph|ews`；`email` trim 后非空。
- `config` 必须是 `string → string` 的对象（值不能是数字/布尔）；缺省为 `{}`。
- `send` 出现时按 §4.1 类型校验（端口整数、authMode 枚举、签名/显示名长度）。
- **明文凭据拒绝**：`config` 中出现 `password`、`passwd`、`pwd`、`smtpPassword`、
  `ewsPassword`、`secret`、`clientSecret`、`refreshToken`、`accessToken` 任一键 → 400；
  凭据只能走 `secret` / `send.smtpPassword`。
- `ewsUrl` 必须是合法 http(s) URL，不能含用户名/密码；`http:` 会被拒绝（建议 https）。
- 配了 `smtpUser` 但没 `smtpHost` → 400。
- `ews` 账号：`config.ewsUrl` 必填，`authMode` 只允许 `password|ntlm`。
- `graph` 账号：`config.clientId` 必填（400，文案提示用户自备 Azure clientId）；
  服务端可派生 `config.cachePath`（客户端无需提供，`config` 不返回）。
- `send.signature` / `send.displayName` 同时可由 `config.signature` / `config.displayName`
  直填；两者同时出现时以 `send` 为准。显式 `null` = 清除（内部落成空串，读回 `null`）。

**`PATCH /api/accounts/:id`** → 200 `{account: AccountView}`；未出现字段保持不变。
- 不存在 → 404 `not_found`。
- `label` 出现时必须 trim 后非空，否则 400；`enabled` 必须布尔。
- `config` 出现时整体替换（不是浅合并）；`send` 出现时按字段合并到发信配置。
- `secret` 出现时轮换加密密文（允许空串，表示清除）。
- 与 POST 共用同一套发信/身份校验（明文凭据、端口、authMode、ewsUrl userinfo、长度上限）。

**`DELETE /api/accounts/:id`** → 200 `{ok: true}`；不存在 → 404。
级联删除该账号的邮件、文件夹、标签、任务、草稿、发件箱、游标、广播判定与加密密文，
每一行仍写入 `change_log`（同步缝）。

### 4.3 发现/自动发现/验证/登录

**`POST /api/accounts/discover`**（创建账号前探测）

```ts
type AutodiscoverKind = "exchange-online" | "exchange-onprem" | "unknown";

interface DiscoverAccountInput {
  email: string;             // 必填
  secret?: string;           // 仅用于探测；只写不读
  providerHint?: MailProvider;
}

interface DiscoverAccountResponse {
  ok: boolean;
  kind: AutodiscoverKind;
  provider: MailProvider | null;
  config: Record<string, string>;   // 可直接填回创建表单的非密配置
  send: AccountSendConfig | null;   // 候选发信配置
  detail: string;                   // 可读原因；失败也是 200
}
```

- 200 无论探测成功与否；只有请求结构非法（`email` 空、`providerHint` 非法）才 400。
- `providerHint=imap|pop3` → `ok:false, kind:"unknown"`，提示手工填写（无标准发现协议）。
- `providerHint=graph` → `ok:true, kind:"exchange-online", provider:"graph"`，
  `send.authMode="device-code"`。
- 无 hint → Autodiscover；识别 Office 365 → `provider:"graph"`；本地 Exchange → `provider:"ews"`；
  失败 → `ok:false, kind:"unknown"`，向导仍可手填。
- `detail` 已脱敏；`config`/`send` 不含凭据。

**`POST /api/accounts/:id/autodiscover`**（已存在账号重探测）

```ts
interface AutodiscoverResponse {
  ok: boolean;
  kind: AutodiscoverKind;
  ewsUrl: string | null;        // 已去凭据，只回 scheme+host+path
  authMode: MailAuthMode | null;
  detail: string;
}
```

- 200 无论探测成功与否；账号不存在 → 404 错误信封。
- 返回的 `ewsUrl` MUST 已去除 `user:pass`；`detail` 已脱敏且不含 `secret`。

**`POST /api/accounts/:id/verify`**

```ts
interface VerifyAccountResponse { ok: boolean; detail: string; }
```

- 验证收信 + 发信（若配了发信通道）。
- `ok:true` → 200；`ok:false` → 400。**两者都是本体响应，不是错误信封。**
- 账号不存在 → 400 `{ok:false, detail:"账号不存在"}`（保持 v1 语义，不是 404 信封）。
- `detail` 形如 `收信：…；发信：…`，已脱敏；Graph 账号追加 `Mail.Send` 权限提示。
- 验证失败不是鉴权失败：不要返回 401，除非内部适配器明确报 auth。

**`POST /api/accounts/:id/login`**（Graph 设备码 / 交互式登录）

- 账号存在 → **202** `{ok: true}`，立即返回；登录在后台进行。
- 账号不存在 → 404 错误信封。
- 进度只通过 SSE：
  - `device-code`：0..n 次，携带 `userCode`、`verificationUri`、`expiresInSeconds` 等；
  - `device-login`：恰好一次终态，`{accountId, ok, detail}`；失败原因已脱敏。
- 账号类型不支持交互式登录（如 IMAP）→ 异步发 `device-login {ok:false, detail:"…不支持…"}`，
  HTTP 仍是 202。

### 4.4 LLM 配置

```ts
type LlmProtocol = "openai-compatible" | "anthropic-messages";

interface LlmTestInput {
  protocol: LlmProtocol;
  baseUrl: string;
  model: string;
  apiKey?: string;        // 只写不读，不落盘
}

interface LlmTestResponse {
  ok: boolean;
  latencyMs: number;
  detail: string;         // 已脱敏
}

interface LlmConfigInput {
  label: string;
  protocol: LlmProtocol;
  baseUrl: string;
  model: string;
  apiKey?: string;        // 只写不读；空/缺省 = 该配置不存 key，永不回显
  temperature?: number;   // 默认 0.2
  maxTokens?: number;     // 默认 2048
  isDefault?: boolean;    // 默认：库中无配置时 true，否则 false
}

interface LlmConfigView {
  id: string;
  label: string;
  protocol: LlmProtocol;
  baseUrl: string;
  model: string;
  hasKey: boolean;
  isDefault: boolean;
}
```

- **`POST /api/llm/test`** → 200 `LlmTestResponse`。连接/鉴权/超时失败用 `ok:false, detail` 表达，
  **不是** 502；只有请求结构非法才 400。
- **`GET /api/llm/configs`** → 200 `{items: LlmConfigView[]}`；按 `isDefault DESC, createdAt ASC`；
  永不返回 key。
- **`POST /api/llm/configs`** → 201 `{config: LlmConfigView}`。`baseUrl` / `model` 必填（400）。
  每次调用创建**新**配置（没有 PATCH 更新端点；改配置 = 删除后重建）。
  `isDefault:true` 会清除其它默认；第一条配置自动成为默认。
  服务端固定 `timeoutMs=60000`（不在输入类型中）。
- **`POST /api/llm/configs/:id/default`** → 200 `{ok:true}`；不存在 → 404。
- **`DELETE /api/llm/configs/:id`** → 200 `{ok:true}`；不存在 → 404。
- key 加密存储；`LlmTestInput.apiKey` 只用于本次探测，不落库。

---

## 5. 文件夹、邮件与附件

### 5.1 `GET /api/folders?accountId=` — 文件夹列表

```ts
type FolderRole = "inbox" | "sent" | "drafts" | "trash" | "archive" | "junk" | "other";

interface Folder {
  accountId: string;
  path: string;   // 服务器原生路径/id，展示路径
  role: FolderRole;
  unread: number; // 服务器报告的未读数
}
```

- `accountId` 必填（缺省/空 → 400 `invalid_input`）；账号不存在 → 404。
- 200 `{items: Folder[]}`，按 `path ASC`。
- 若本地尚无文件夹快照，服务端会向服务器拉取一次并落库（同步器随后覆盖）。
  适配器错误映射为 401（认证）或 502（协议/上游）。
- `path` 是不透明展示路径；角色名解析只在服务端进行（见 §5.2）。

### 5.2 `GET /api/messages` — 邮件列表（分页）

查询参数（全部可选）：

| 参数 | 类型 | 语义 |
|---|---|---|
| `accountId` | string | 账号过滤；省略 = 所有账号 |
| `folder` | string | 文件夹路径或角色名；省略 = `INBOX` |
| `categoryIds` | string | 分类多选，**ANY** 语义（命中任一即显示）；可重复传参或用逗号分隔，服务端去重 |
| `search` | string | 本地搜索：主题/发件人/正文；ASCII 大小写不敏感、CJK 子串；`%`/`_` 按字面量 |
| `unreadOnly` | `"1"`/`"true"` | 仅未读；其它值视为 false |
| `limit` | number | 默认 50，范围 1..200（见 §1.5） |
| `cursor` | string | 不透明游标 |

`folder` 解析规则（冻结）：

1. **仅在提供 `accountId` 时**按角色名解析；没有 `accountId` 时 `folder` 只按字面量路径查询
   （省略 = `INBOX`），不做跨账号角色解析。
2. 先按精确 `path` 匹配该账号的本地文件夹；
3. 再按角色名（`inbox|sent|drafts|trash|archive|junk|other`，大小写不敏感）匹配；
   匹配不到时 `inbox` 回落字面量 `INBOX`，其它角色回落请求原值；
4. 最后按 `path` 大小写不敏感匹配；再匹配不到则按字面量查询（可能返回空列表）。

响应：

```ts
interface MessageListQuery {
  accountId?: string;
  folder?: string;
  categoryIds?: string[];
  search?: string;
  unreadOnly?: boolean;
  limit?: number;
  cursor?: string;
}

interface MessageListItem {
  id: string;
  accountId: string;
  folder: string;
  fromName: string | null;
  fromEmail: string;
  subject: string;
  snippet: string;        // 纯文本预览：折叠空白、按码点截断到 160 字符 + "…"
  sentAt: string;         // UTC Z
  isRead: boolean;
  hasAttachments: boolean;
  categoryIds: string[];  // 空数组 = 未分类
}

interface MessageListResponse {
  items: MessageListItem[];
  nextCursor: string | null;
}
```

- 200；未知 `accountId` 不返回 404，按过滤结果为空处理（参考行为）。
- 页序 `sentAt DESC, id DESC`；同一封邮件在翻页中 MUST NOT 重复或消失（游标语义见 §1.5）。
- 未知 `folder` 返回 200 空列表（不 404）。

### 5.3 `GET /api/messages/:id` — 邮件详情

```ts
interface RawEmail {
  id: string;
  accountId: string;
  uid: string;                    // 服务器侧身份（IMAP uid / POP3 UIDL / Graph id）
  messageId: string;
  threadId: string | null;
  fromName: string | null;
  fromEmail: string;
  to: string[];
  cc: string[];
  subject: string;
  sentAt: string;                 // UTC Z（服务端规范化）
  bodyText: string;               // 纯文本；已剥离引文/签名
  hasAttachments: boolean;
  headers: Record<string, string>; // 仅管道允许的头部；键名大小写由解析器决定，按不区分大小写读取
  createdAt: string;
}

interface MessageBody {
  text: string;        // 完整落库纯文本（引文/签名已剥离；不是列表 snippet）
  html: string | null; // 已白名单净化；无 HTML 时 null
}

interface AttachmentMeta {
  id: string;
  filename: string;
  mimeType: string;
  size: number;        // 字节
}

interface MessageDetailResponse {
  message: RawEmail;
  body: MessageBody;
  attachments: AttachmentMeta[];  // 已排除 inline 附件
  folder: string;
  isRead: boolean;
  categoryIds: string[];
}
```

- 不存在 → 404 `not_found`。
- `body.html` MUST 已经过服务端白名单净化：移除 `script`/`iframe`/`style`/`svg`/`object`/`embed`
  等可执行/可加载标签及其内容、所有 `on*` 事件属性、`style`/`id`/`class` 属性；
  URL 属性只允许 `http` / `https` / `mailto` / `cid`（相对 URL 允许），其余整条删除。
- 远程资源（`<img src="http…">` 等）可以保留在净化后的 HTML 中，但**客户端默认 MUST NOT 加载**；
  加载策略属于 UI 安全边界（M1 阻断，M2 放行 UI）。
- 正文/附件来自服务器：若适配器不可用或远程读取失败，服务端 MUST 降级为本地 `bodyText`
  与 `html:null`，并发一条 `error` SSE；**不得**因此返回 502/500。200 仍返回本地内容。
- `attachments` 只含非 inline 附件；附件元数据来自服务器读取，本地模式可能为空数组。

### 5.4 `GET /api/messages/:id/attachments` — 附件列表

- 200 `{items: AttachmentMeta[]}`；排除 inline 附件。
- 邮件不存在 → 404；邮件已移动导致服务器定位不可知、无可用连接、协议不支持读取附件
  → 502 `upstream_error`（附件列表是服务器内容，不做本地降级）。
- 适配器认证失败 → 401。

### 5.5 `GET /api/messages/:id/attachments/:attachmentId` — 附件字节

- 成功 200，**非 JSON**。响应头 MUST 满足：

| 头 | 值 |
|---|---|
| `Content-Type` | 白名单 MIME（`application/pdf`、常见图片/Office/zip/text 等）；不在白名单（含 `text/html`、`image/svg+xml`）一律 `application/octet-stream` |
| `Content-Disposition` | `attachment; filename="<ASCII 回退名>"; filename*=UTF-8''<RFC 5987 编码原名>` |
| `Content-Length` | 实际字节数 |
| `Cache-Control` | `private, no-store` |
| `X-Content-Type-Options` | `nosniff` |

- 不得设置 `inline`；不得把附件内容当页面渲染。
- 邮件不存在 → 404；`attachmentId` 不属于该邮件 → 404 `not_found`；
  服务器定位不可知/无连接/协议不支持按附件下载 → 502；认证失败 → 401。

### 5.6 `PATCH /api/messages/:id` — 已读/未读

```ts
interface UpdateMessageInput { isRead?: boolean; }
```

- `isRead` 必须是布尔，否则 400 `invalid_input`；邮件/本地状态不存在 → 404。
- 200 `{ok: true, warning: string | null}`。
- 行为：先尝试服务器旗标（若适配器支持）；服务器失败 → 401/502，**本地状态不更新**；
  服务器定位不可知（移动后未重同步）→ `warning` 提示“只更新了本地已读状态”，本地照常更新。
- 本地更新后同步调整文件夹未读数；成功不单独发任务事件。

### 5.7 `POST /api/messages/:id/move` — 移动/归档

```ts
interface MoveMessageInput { folder: string; }
```

- `folder` trim 后必须非空（400）；按 §5.2 规则解析角色名/路径。
- 200 `{ok: true, folder: <解析后的目标路径>, warning: string | null}`。
- 行为：服务器支持 move 时先移动；移动失败 → 401/502，**本地不移动**；
  服务器已移动但新定位不可知 → `warning` 要求重新同步（本地仍移动并标记 `unresolved`）；
  协议不支持 move（如 POP3）→ 只做本地移动 + `warning`/`unresolved`。
- 邮件不存在 → 404。

### 5.8 `DELETE /api/messages/:id?permanent=` — 删除/归档到回收站

- `permanent` 取 `"1"` / `"true"` 时为永久删除；其它值 = 软删除。
- 200 `{ok: true, folder: string | null, warning: string | null}`：
  - 软删除：若存在 `role=trash` 且不是当前文件夹 → 本地移入回收站，`folder=回收站路径`；
    否则本地删除，`folder=null`；
  - 永久删除：本地删除，`folder=null`。
- 服务器删除失败 → 401/502，本地不变；服务器定位不可知 → 本地照做 + `warning`。
- 邮件/本地状态不存在 → 404。

### 5.9 已读/移动/删除的状态一致性（冻结）

- 服务器成功、本地写失败：返回 500（极少见，SQLite 写失败）；客户端下次同步收敛。
- 服务器失败、本地不写：保证 UI 不会显示服务器未接受的状态（除 `warning` 降级路径）。
- 所有路径更新都会写 `change_log`（同步缝）。

---

## 6. 任务、同步与抽取

### 6.1 `GET /api/tasks` — 待办列表

查询参数：`status`、`from`、`to`、`includeBroadcast`。

| 参数 | 语义 |
|---|---|
| `status` | `candidate\|confirmed\|dismissed\|done`；非法值 →（冻结）400 `invalid_input` |
| `from` / `to` | RFC 3339；按 `COALESCE(dueAt, windowStart, createdAt)` 的闭区间过滤 |
| `includeBroadcast` | 仅字面量 `"false"` 关闭（排除 `origin="broadcast"`）；其它值 = true |

响应：

```ts
type TaskOwner = "me" | "other" | "unassigned" | "everyone";
type TaskKind = "action" | "deadline" | "window";
type TaskStatus = "candidate" | "confirmed" | "dismissed" | "done";

interface TaskTime {
  phrase: string | null;      // 模型逐字短语
  dueAt: string | null;       // 代码解析后的 UTC
  windowStart: string | null;
  windowEnd: string | null;
  timezone: string;           // 解析所用 IANA 时区
  confidence: number;
}

interface Task {
  id: string;
  userId: string;
  title: string;
  detail: string | null;
  owner: TaskOwner;
  ownerName: string | null;
  kind: TaskKind;
  status: TaskStatus;
  origin: "personal" | "broadcast" | "uncertain";
  confidence: number;
  evidenceQuote: string;      // 原文逐字证据
  sourceEmailId: string;
  threadId: string | null;
  time: TaskTime | null;
  createdAt: string;
  updatedAt: string;
}

interface TaskCounts { candidate: number; confirmed: number; dismissed: number; done: number; }

interface TaskListResponse {
  items: Task[];
  counts: TaskCounts;         // 全库计数，不受查询过滤影响
}
```

- 200；**不分页**；排序：`COALESCE(dueAt, windowStart, createdAt) ASC, createdAt ASC`。
- `counts` 统计全部任务，不是当前筛选结果。

### 6.2 `PATCH /api/tasks/:id` — 更新待办

```ts
interface UpdateTaskInput {
  title?: string;
  detail?: string | null;
  status?: TaskStatus;
  dueAt?: string | null;
  windowStart?: string | null;
  windowEnd?: string | null;
}
```

- 未出现字段不变；`null` 清空可空字段；`status` 必须是枚举值，否则 400。
- 200 `{task: Task}`；不存在 → 404 `not_found`。
- 成功发 `task` SSE 事件（完整 `Task`）。
- 空对象 `{}` 合法：返回当前任务，不写库。

### 6.3 `POST /api/tasks/bulk` — 批量确认/忽略

```ts
interface BulkDecisionInput {
  ids: string[];
  listId?: string | null;
  decision: "confirm" | "dismiss";
}
```

- `ids` 必须是字符串数组，`decision` 必须是枚举，否则 400。
- `confirm` → 任务状态置 `confirmed`；`dismiss` → `dismissed`。
- `listId` 出现（非空）时，服务端把该 List-Id 的群发决定持久化
  （`confirm→always_task`、`dismiss→always_ignore`），供之后同列表邮件复用。
- 200 `{items: Task[]}`（只含实际更新到的任务）；每个更新发一条 `task` SSE。
- 空 `ids` 合法 → `{items: []}`。

### 6.4 `POST /api/sync` — 触发同步

```ts
interface SyncRequest { accountId: string; full?: boolean; }
interface SyncResponse { jobId: string; }
```

- `accountId` 必须存在，否则 404 `not_found`。
- 200 `{jobId}`；**立即返回**，同步在后台进行；进度只通过 SSE `sync` 事件（按 `accountId` 关联）。
- `full:true` = 忽略已存游标从头同步。
- `jobId` 是**不透明**字符串；M1 没有 `GET /api/sync/:jobId` 轮询端点（见 §10 D6）。
- 重复触发不会产生重复邮件（游标语义由适配器保证，见邮件车道）。

### 6.5 `POST /api/extract` — 触发待办抽取

```ts
interface ExtractRequest {
  accountId?: string;
  emailIds?: string[];
}
```

- 请求体可省略（`{}` 或空体均合法）；200 `{ok: true}`。
- **M1 冻结行为**：按“待抽取队列”处理（最多 50 封/批），`accountId` / `emailIds`
  字段被接受但**不改变**本轮目标（参考实现即如此，见 §11 R3；§10 D8）。
- 进度通过 SSE：`classification`（打标）、`task`（新建）、`extract`（批次进度/结束）。
- 失败通过 SSE `error` 事件报告；HTTP 已经返回 200，不会改状态码。

### 6.6 `GET /api/sync/changes?since=&limit=` — 变更流（同步缝）

```ts
type ChangeOp = "insert" | "update" | "delete";

interface ChangeLogRow {
  seq: number;
  entity: string;
  entityId: string;
  rev: string;
  deviceId: string;
  op: ChangeOp;
  payload: string;   // JSON 字符串（delete 为墓碑）
  ts: string;
}

interface SyncChangesResponse {
  head: number;
  items: ChangeLogRow[];
}
```

- 200；`since` 排他（默认 0）；`limit` 默认 500、1..2000；`items` 按 `seq ASC`。
- `head` 是当前最大 `seq`（空库 0）。
- 这是保留的云同步缝；M1 只做本地实现。客户端不得依赖 `payload` 内部结构。

---

## 7. 分类与规则

### 7.1 分类

```ts
interface Category {
  id: string;
  name: string;        // 唯一（trim 后精确比较）
  enterTodo: boolean;  // true 且 broadcast=false → 允许进入 LLM 抽取
  broadcast: boolean;  // true → 只进群发提醒卡片，不抽取
}
```

- “未分类”是**计算态**，不是数据库行：
  - `id = "__uncategorized__"`，`name = "未分类"`；
  - 创建/改名成它、以它为目标、PATCH/DELETE 它 → 400 `invalid_input`；
  - `GET /api/categories` 不返回它；UI 自行合成。
- `GET` → 200 `{items: Category[]}`，按 `createdAt ASC, id ASC`。
- `POST` → 201 `{category}`；`name` trim 后不能为空、不能等于“未分类”；重名 → 409
  `invalid_input`（`code` 仍是 `invalid_input`，HTTP 409）。
- `PATCH` → 200 `{category}`；未出现字段不变；重名 → 409；不存在 → 404。
- `DELETE ?confirm=true|1`：
  - 若该分类下还有规则或邮件标签，且没有 `confirm` → **409** `invalid_input`，
    `message` 给出将连带删除的规则/标签数量；
  - 带确认 → 级联删除该分类的规则与标签，200 `{ok:true}`；
  - 不存在 → 404。
- 分类写操作会调度一轮规则重算（异步副作用，不影响响应）。

### 7.2 规则

```ts
interface Rule {
  id: string;
  name: string;
  categoryId: string;
  tree: RuleTree;      // 见 packages/shared/src/rules.ts（rules-ast 车道冻结）
  enabled: boolean;
  order: number;
}

interface CreateRuleInput {
  name: string;
  categoryId: string;
  tree: RuleTree;
  enabled?: boolean;   // 默认 true
  order?: number;      // 默认追加到末尾
}

interface UpdateRuleInput {
  name?: string;
  categoryId?: string;
  tree?: RuleTree;
  enabled?: boolean;
  order?: number;
}

interface ReorderRulesInput { ids: string[]; }  // 按展示顺序
```

`RuleTree` 节点（v1.1 冻结点；`rules-ast` 任务负责完整移植与序列化）：

```ts
type RuleValue = string | number | boolean | string[] | { from: string; to: string };
type RuleNode = RuleTree;

type RuleTree =
  | { kind: "field"; field: RuleField; op: RuleOperator; value?: RuleValue; which?: "sent" | "received" }
  | { kind: "semantic"; expr: string }
  | { kind: "and"; children: RuleNode[] }
  | { kind: "or"; children: RuleNode[] }
  | { kind: "not"; child: RuleNode };
```

- `RuleField` / `RuleOperator` 的完整枚举与 `date` 字段的 `sent|received` 语义以
  `packages/shared/src/rules.ts` 为准（rules-ast / rules-date 任务移植）；
  本端点只要求 `tree` 是合法 AST。

- 逻辑嵌套深度 ≤ 8（叶子不计）；空 `children`、未知 `kind`、未知字段/操作符、
  操作符与值类型不匹配 → 400 `invalid_input`，消息给出 `path:code` 形式的校验问题。
- `GET /api/rules` → 200 `{items: Rule[]}`，按 `order ASC, createdAt ASC, id ASC`；
  包含两条种子规则（首次引导后创建，可编辑/删除；删除后不再重播）。
- `POST /api/rules` → 201 `{rule}`：
  - `name` trim 后非空；
  - `categoryId` 必须存在且不能是“未分类”（目标分类不存在 → 404；未分类 → 400）；
  - `tree` 必填并通过 AST 校验；
  - 默认 `enabled=true`；`order` 缺省追加到末尾。
- `PATCH /api/rules/:id` → 200 `{rule}`；未出现字段不变；目标分类/规则不存在 → 404；
  AST/字段非法 → 400。
- `DELETE /api/rules/:id` → 200 `{ok:true}`；不存在 → 404；删除种子“点名给我”会写 tombstone。
- `POST /api/rules/reorder` → 200 `{items: Rule[]}`：`ids` 按展示顺序重排；任一 id 不存在 → 404；
  重复 id 去重。
- 所有规则/分类写操作会调度重算（见 §7.3）。

### 7.3 重算

```ts
interface RecomputeRequest {
  accountId?: string;
  emailIds?: string[];
}

interface RecomputeProgress {
  jobId: string;
  done: number;
  total: number;
  finished: boolean;
}

type RecomputeResponse = { jobId: string };
```

- `POST /api/rules/recompute`：
  - 请求体可省略（`{}` 或空体 = 重算全部已存邮件）；
  - 200 的替代：**202** `{jobId}`（已受理）；
  - `accountId` / `emailIds` 作为过滤条件生效（参考实现支持）。
- `GET /api/rules/recompute/:jobId` → 200 `RecomputeProgress` 本体；未知 job → 404。
- `done` 单调不减；`finished:true` 每 job 恰好一次；结束后标签与当前规则一致（幂等）。
- 进度与分类结果通过 SSE `recompute` / `classification` 推送。
- 重算串行排队；重算期间的规则变更会再排一轮。M1 无取消端点。

---

## 8. 草稿、发件箱与发送

### 8.1 共用消息 DTO

```ts
interface AttachmentPayload {
  filename: string;
  mimeType: string;
  size: number;        // 解码后字节数（客户端应如实填写）
  dataBase64: string;  // 标准 base64
}

type ComposeMode = "new" | "reply" | "forward";

interface OutgoingMessage {
  mode: ComposeMode;
  to: string[];
  cc: string[];
  bcc: string[];
  subject: string;
  bodyText: string;
  bodyHtml: string | null;
  attachments: AttachmentPayload[];
  includeSignature: boolean;   // 默认 true
  replyToEmailId: string | null;
}

interface Draft extends OutgoingMessage {
  id: string;
  accountId: string;
  savedAt: string;
}

interface OutboxItem {
  id: string;
  accountId: string;
  message: OutgoingMessage;    // 入队快照
  status: OutboxStatus;
  attempts: number;
  nextAttemptAt: string | null;
  lastError: string | null;
  createdAt: string;
  updatedAt: string;
  sentAt: string | null;
}

type OutboxStatus = "queued" | "sending" | "failed" | "sent";
```

`message` 校验（草稿与发件共用同一套收窄逻辑）：

- `to`/`cc`/`bcc` 必须是字符串数组（缺省 = `[]`），每项 trim 后去空。
- `mode` 缺省 `"new"`；只能是 `new|reply|forward`。
- `subject`、`bodyText` 必须是字符串（缺省 `""`）；`bodyHtml` 必须是字符串或 `null`。
- `attachments` 每项必须含 `filename`(string)、`mimeType`(string)、`size`(number)、
  `dataBase64`(string)。
- `includeSignature` 必须是布尔（缺省 `true`）。
- `replyToEmailId` 必须是字符串或 `null`（空串按 `null`）。
- 发送（`/api/send`、`POST /api/outbox`）要求：To+Cc+Bcc 至少一个收件人，且每个地址包含 `@`；
  草稿保存**不要求**收件人（允许空草稿）。
- 附件字节按原样进入 JSON（base64）；服务端 MUST NOT 执行附件内容。

### 8.2 草稿

- **`GET /api/drafts?accountId=`** → 200 `{items: Draft[]}`，排序 `savedAt DESC, id ASC`；
  `accountId` 可省略（全部账号）；带未知账号过滤 → 404。
- **`GET /api/drafts/:id`** → 200 `{draft: Draft}`；不存在 → 404。
- **`PUT /api/drafts`**（`SaveDraftInput = OutgoingMessage & {accountId, draftId?}`）：
  - `accountId` 必填且必须存在（400/404）；
  - `draftId` 是客户端生成的稳定身份；upsert 键 = `(accountId, draftId)`：
    - 带 `draftId` 且已存在 → 覆盖（`Draft.id === draftId`）；
    - 带 `draftId` 但不存在 → 以该 id 创建；
    - 省略 `draftId` → 服务端新建并返回新 id，客户端必须回填到后续自动保存（兼容路径）；
  - 200 `{draft: Draft}`（创建与覆盖都是 200，不用 201）；
  - 冲突策略：单用户单设备 last-write-wins；
  - 发送成功或 DELETE 后该键失效；重启后同键可恢复。
- **`DELETE /api/drafts/:id`** → 200 `{ok:true}`；不存在 → 404。

### 8.3 发件箱

- **`GET /api/outbox?accountId=&status=`** → 200 `{items: OutboxItem[]}`：
  - 排序 `createdAt ASC, id ASC`；
  - `status` 必须是 `queued|sending|failed|sent`，否则 400；
  - 带未知账号过滤 → 404。
- **`POST /api/outbox`**（`{accountId, message}`）：
  - 账号必须存在（404）；`message` 按发送规则校验（含收件人；`replyToEmailId` **不**校验存在性）；
  - 200 `{item: OutboxItem}`（`status:"queued"`）；立即发 `send` SSE (`queued`) 并唤醒 worker。
- **`POST /api/outbox/:id/retry`**：
  - 不存在 → 404；`sent` → 400（不能重试）；`sending` → 400（稍后）；
  - 其它状态重置为 `queued`，200 `{item}`，发 `send` (`queued`)。
- **`DELETE /api/outbox/:id`**：
  - 不存在 → 404；`sending` → 400；
  - 删除并 200 `{item: <删除前快照>}`；不发 SSE。
- **后台状态机（影响 SSE 语义）**：
  - 认领 `queued|failed` 且到期的行 → `sending`（`attempts+1`），发 `send` (`sending`)；
  - 成功 → `sent`，发 `send` (`sent`)；
  - 失败 → `failed`，记录 `lastError`（脱敏、截断 ≤500 字符）与 `nextAttemptAt`；
    可重试失败退避 ≥30 秒、按尝试次数翻倍、上限 30 分钟；不可重试失败“停泊”
    （很长退避），等用户手动重试；
  - 进程重启把残留 `sending` 拉回 `queued`（重启恢复）。

### 8.4 `POST /api/send` — 单封发送

```ts
interface SendMessageInput {
  accountId: string;
  message: OutgoingMessage;
  draftId?: string | null;         // 成功后删除该草稿
  queueOnly?: boolean;             // 直接入队（离线）
  idempotencyKey?: string;         // 新增冻结字段，见 §10 D4；缺省回退 draftId
}

type SendStatus = "sent" | "queued" | "failed";

interface SendMessageResponse {
  status: SendStatus;
  outboxId: string | null;
  emailId: string | null;
  error: string | null;            // failed 时的可读原因；永不包含凭据
}
```

- `accountId` 必须存在（404）；`message` 按发送规则校验（400）；
  当 `mode != "new"` 且 `replyToEmailId != null` 时，被回复/转发的邮件必须存在（404）。
- **在线直发**：
  - 成功 → 200 `{status:"sent", outboxId:<审计行>, emailId:<本地 Sent 镜像 id>, error:null}`，
    删除草稿（若有），发 `send` (`sent`)；
  - 可重试失败（断网/限流等）→ 入队，200 `{status:"queued", outboxId, emailId:null, error:null}`，
    发 `send` (`queued`)；
  - 不可重试失败（auth/protocol/not_configured/unsupported）→ 先落一条 `failed` 发件箱行并
    发 `send` (`failed`)，然后返回错误信封：认证 → 401，其它上游 → 502。
- **`queueOnly:true`** → 直接入队，200 `{status:"queued", ...}`，删除草稿，发 `send` (`queued`)。
- `SendMessageResponse.status` 的 `"failed"` 只出现在 SSE 与发件箱行；
  200 响应只会是 `sent` 或 `queued`（失败走错误信封）。
- 幂等（§10 D4）：
  - 键 = `${accountId}::${idempotencyKey ?? draftId}`；无键 = 不去重；
  - 台账为**进程内**内存：TTL 10 分钟、最多 200 条；重启即失效；
  - 同键 + 相同 `message` JSON → 复用上次结果（`sent` 直接回成功；`sending` 返回
    `queued` 但不再投递；`queued/failed` 重置该 outbox 行并重新排队），**不会重复投递**；
  - 同键 + 内容变化：若旧行已 `sent` → 400（请新建一封）；若 `sending` → 502（稍后）；
    若 `queued/failed` 从未投递 → 删除旧行并按新内容发送；
  - 旧 outbox 行已被用户删除 → 台账失效，按新发送处理。

---

## 9. SSE 事件流

### 9.1 连接与帧格式

`GET /api/events`：

- 鉴权：`Authorization: Bearer` 或（仅此路径）`?token=`（§1.3）。
- 成功 200，响应头：

| 头 | 值 |
|---|---|
| `Content-Type` | `text/event-stream` |
| `Cache-Control` | `no-cache` |
| `Connection` | `keep-alive`（HTTP/1.1 默认可省略；客户端不得依赖该头） |
| `X-Accel-Buffering` | `no` |

- 每个帧（field 顺序不强制，但 MUST 合法）：

```
event: <name>
id: <epoch>:<seq>
data: <单行紧凑 JSON>

```

- `data` MUST 是**单行** UTF-8 JSON（不得用多行 `data:`）；客户端按 JSON 解析。
- `retry` 字段在连接开始时写出一次：`retry: 3000\n\n`（毫秒），先于 `ready`。
- 心跳：连接空闲（无业务事件）超过 **15 秒**时服务端 MUST 发送注释帧 `: hb\n\n`
  （以 `:` 开头的行，客户端忽略）。心跳不占用 `id`。
- `ready` 是第一个**事件帧**：`event: ready`，`data: {}`，**不带 `id`**。
- 连接保持到客户端断开或服务端关闭；服务端 MUST NOT 因空闲主动断流。

### 9.2 事件名与载荷（冻结）

事件名 MUST 是下表中的字符串；载荷字段 MUST 按类型出现（`data` 是 JSON 对象）：

| 事件 | `data` 形状 | 语义 | 终态 |
|---|---|---|---|
| `ready` | `{}` | 流已建立；首帧，无 `id` | — |
| `sync` | `SyncProgress` | 账号同步进度 | `done` 是正常终态；`error` 可能是范围失败（非终态，见 §9.3） |
| `task` | `Task` | 任务新建/更新 | 每任务可多次，最后一次状态为准 |
| `email` | `{id, accountId, subject}` | 新邮件落库（M1 可选，见 §10 D9） | — |
| `extract` | `{done, total}` | 抽取批次进度；`done=total` 为结束 | 最后一次 `done=total` |
| `error` | `{message}` | 可读错误提示（已脱敏） | 无顺序保证 |
| `device-code` | `{accountId, userCode, verificationUri, message, expiresInSeconds}` | Graph 设备码展示 | 可重复 |
| `device-login` | `{accountId, ok, detail}` | 登录终态 | 每次登录一次 |
| `classification` | `{emailId, accountId, categoryIds: string[]}` | 单封邮件标签全量替换结果 | 每封可多次 |
| `recompute` | `RecomputeProgress` | 重算进度 | `finished:true` 一次 |
| `send` | `SendEventData` | 发件箱状态变化 | 每 outboxId 一个终态 |
| `resync` | `{reason: "epoch"\|"gap"\|"invalid"}` | 无法补齐遗漏事件，客户端必须全量刷新 | 控制帧，无 `id` |

```ts
interface SyncProgress {
  accountId: string;
  phase: "connect" | "fetch" | "store" | "extract" | "done" | "error";
  fetched: number;
  stored: number;
  message?: string;
}

interface ClassificationEventData {
  emailId: string;
  accountId: string;
  categoryIds: string[];   // 空数组 = 未分类
}

interface SendEventData {
  outboxId: string;
  accountId: string;
  status: "queued" | "sending" | "failed" | "sent";
  emailId: string | null;  // transport 接受后的本地 Sent 镜像 id
  error: string | null;    // 已脱敏；永不包含凭据
}
```

### 9.3 事件 ID 与顺序（冻结）

- `id` 格式：`"<epoch>:<seq>"`：
  - `epoch` 是服务端进程启动时随机生成的 UUID（不透明）；
  - `seq` 是十进制 `u64`，从 1 开始，**全进程全局单调递增**，跨连接共享同一序列。
- 同一连接内业务事件的 `id.seq` MUST 严格递增；事件按服务端 publish 顺序写出。
- 因果顺序保证（可测）：
  1. `ready` 先于任何业务事件；
  2. **同步**：同一轮 `sync` 的第一条是 `connect`，正常终态是 `done`；
     `error` 既可能是**范围级失败**（如某个文件夹拉取失败，`message` 给出 scope，
     同步继续并最终仍发 `done`），也可能是整轮中止的终态（不再有 `done`）；
     `fetched` / `stored` 在同一轮内单调不减；新的一轮以新的 `connect` 开始；
  3. **抽取**：同一封邮件的 `classification`（若有）先于由它产生的 `task`；
     批次结束的 `extract` 在最后一条 `task` 之后；`done` 单调不减；
  4. **重算**：`recompute.done` 单调不减；`finished:true` 前会先发该 job 的
     `classification` 事件（若有标签变化）；`finished:true` 恰好一次；
  5. **发送**：同一 `outboxId` 的事件按投递尝试组织：
     - 在线直发成功可能只发 `sent`（没有 `sending`）；
     - 队列路径先发 `queued`，每次尝试以 `sending` 开始，以 `sent` 或 `failed` 结束；
     - 可重试的 `failed` **不是终态**：退避后允许再次 `sending`（同一 id 可出现
       `sending → failed → sending → …`）；`failed` 只表示该次尝试失败；
     - `sent` 是唯一严格终态：一旦发出，该 `outboxId` 不再有事件；
     - UI 必须把 `failed` 当作“可重试/可手动重试”，不能当成最终结果；
  6. **设备码登录**：`device-code`（0..n 次）先于该次登录的 `device-login`；
     `device-login` 每次登录 POST 恰好一次；
  7. `task` / `classification` / `send` / `recompute` 之间允许多账号、多作业交错；
     客户端 MUST 按实体 id 归并，不能假设全局串行。
- `error` 是提示性事件，可随时出现，不参与上述顺序保证。
- 投递语义是 **at-least-once**：断线边界上客户端可能收到重复事件（同 `id` 或同终态）。
  事件处理 MUST 幂等（按 `emailId`/`outboxId`/`task.id`/`jobId` 覆盖状态）。
- 同一连接内 MUST NOT 重复 `id`；重放帧保留原始 `id`，顺序与首次发送一致。

### 9.4 断线重连、心跳与重放（冻结）

客户端重连时按优先级携带最后收到的业务事件 `id`：

1. 请求头 `Last-Event-ID: <epoch>:<seq>`（iced 客户端首选）；
2. 查询参数 `?lastEventId=<epoch>:<seq>`（EventSource 兼容路径）。

服务端行为：

| 客户端提供 | 服务端行为 |
|---|---|
| 无 / 空 | 不重放，直接 `retry → ready →` 新事件 |
| 合法 id，同一 epoch，`seq >= 缓冲下界` | `retry → ready →` 按 `id.seq ASC` 重放 `seq+1..head` 的业务事件 → 实时事件 |
| 合法 id，同一 epoch，`seq` 已被缓冲淘汰 | `retry → ready → resync {reason:"gap"}` → 实时事件 |
| 不同 epoch（服务端重启） | `retry → ready → resync {reason:"epoch"}` → 实时事件 |
| 非法格式 / `seq > head` | `retry → ready → resync {reason:"invalid"}` → 实时事件 |

> `缓冲下界` = 缓冲区中最老事件的 `seq`；`seq = 0` 等价于“没有 id”。重放只针对**业务事件**，
> 不重放 `ready` / `resync` / 心跳。

- 重放缓冲：每进程保留最近 **1024** 条业务事件（含 `id` 与完整帧）；超过容量按 FIFO 淘汰。
  缓冲只覆盖进程生命周期；重启后靠 `resync` 让客户端全量刷新。
- `resync` 是控制事件，**不带 `id`**；客户端收到后 MUST：
  1. 重新拉取当前列表/文件夹/任务等必要状态（按当前视图）；
  2. 继续应用后续实时事件；
  3. 不得把 `resync` 当作错误弹窗（可作为“已刷新”提示）。
- 心跳只用于保持连接与探测死链；客户端 MUST 忽略 `:` 注释行。
- 客户端重连退避：参考 `retry: 3000`，建议 3s 起、指数退避至 30s、加抖动；
  连续 401 不得无限重试（应提示 token 失效）。
- 服务端在流建立前发现鉴权失败 → 直接 401 JSON 错误信封（不是 SSE 帧）。

### 9.5 SSE 安全

- SSE `data` MUST NOT 包含凭据或完整邮件正文；`error.message` 必须脱敏。
- 事件只携带 UI 更新所需的最小字段；完整对象通过 REST 读取。

---

## 10. 有意差异（Deliberate Differences）

> 本节是验收的一部分：每条差异都必须有理由、影响面与回退方式。未列出的行为差异按缺陷处理。

### D1 — 删除旧版 `/api/emails` 别名（破坏性，已批准）

- **差异**：Rust 服务端不实现 `GET /api/emails`、`GET /api/emails/:id`；请求返回 404。
- **理由**：这是 v1（React 前端）的旧列表接口；v1.1 的 UI 面是 `/api/messages`（文件夹、
  分类筛选、HTML 详情、附件都在那边）。AC-M1-02 的端点清单也不含 `emails`。保留两套
  列表会让游标/排序/字段两处漂移。
- **影响**：只有旧版 Web UI 会受影响；本期客户端是 iced，不使用该路径。
- **回退**：若未来需要兼容旧 Web，只能以新增端点方式恢复，不改变 `/api/messages`。

### D2 — 新增 `/api/settings`（新增性）

- **差异**：新增 `GET/PUT /api/settings` 与 `AppSettings`（§3.4）。
- **理由**：Rust 版只有服务端拥有 SQLite；iced 客户端不直接读写数据库，但主题/通知/
  远程内容默认策略等偏好在 M2/M3 必须跨重启持久化且可被未来 Web/移动复用。v1.1 把这些
  放在浏览器 localStorage，Rust 版没有等价物。
- **影响**：纯新增；不影响任何现有端点。M1 只冻结信封与初始键，M2/M3 只允许加键。

### D3 — SSE 可靠性层（新增性，线格式扩展）

- **差异**：在 v1.1 的裸 `event/data` 之上新增：
  - 每个业务帧的 `id: <epoch>:<seq>`；
  - `retry: 3000`；
  - 空闲 15s 的 `: hb` 心跳；
  - `Last-Event-ID` / `?lastEventId=` 重连重放（最近 1024 条）；
  - 无法补齐时的新控制事件 `resync`。
- **理由**：v1.1 的 SSE 断线即丢事件（没有 id、没有缓冲、没有心跳），而 C1 与 AC-M1-03
  明确要求“SSE 断线重连、事件顺序、幂等由契约测试覆盖”。这些字段是 SSE 标准机制，
  不认识它们的客户端会忽略；事件名与载荷不变。
- **影响**：客户端若忽略 `id`/`retry`/注释行，行为与 v1.1 等价；实现重连的客户端获得
  at-least-once 语义。`resync` 是新增事件名，只可能出现在实现了重放的连接上。

### D4 — `POST /api/send` 的 `idempotencyKey` 正式化（新增性）

- **差异**：`SendMessageInput` 增加可选 `idempotencyKey?: string`，并冻结台账语义
  （§8.4）。v1.1 服务端已实现该字段（键回退到 `draftId`），但 `api.ts` 未声明。
- **理由**：网络抖动下的重试不能重复发信；这是发送链路（AC-M1-03/09）的必要能力，
  且与 v1.1 实际行为一致。
- **影响**：可选字段；不传时行为与 v1.1 完全相同。台账是进程内内存，重启丢失——
  客户端对“已 sent”的重试仍可能重复投递，M1 不承诺跨重启幂等。

### D5 — 服务端只做 API，不托管静态 UI、不要求 CORS（破坏性，设计决定）

- **差异**：Rust 服务端不提供 React 构建产物的静态文件服务；除 `/api/*` 外的路径
  一律返回 404 JSON 错误信封。不发送 CORS 头，`OPTIONS` 可以 404。
- **理由**：交付形态是 iced 桌面客户端，服务端只绑定 127.0.0.1 提供 API；没有浏览器
  同源请求。保留静态服务只会扩大攻击面并引入 SPA fallback 的 404 语义歧义。
- **影响**：依赖“打开 http://127.0.0.1:port 使用 Web UI”的用法不再可用（本期不交付 Web）。
- **回退**：未来 Web 前端作为一个**新增**静态层接入，不改 API 契约。

### D6 — `jobId` 明确为不透明（澄清性）

- **差异**：`/api/sync` 与 `/api/rules/recompute` 返回的 `jobId` 不承诺格式；
  M1 不提供 `GET /api/sync/:jobId` 轮询端点。
- **理由**：v1.1 的 `jobId` 是 `sync-<accountId>-<timestamp>` 但没有任何客户端解析它；
  把它冻结成格式会限制 Rust 实现（例如用 UUID）。
- **影响**：客户端只把它当字符串、按 `accountId` 关联 SSE `sync` 事件。

### D7 — 输入校验严格化（澄清性/加固）

- **差异**：请求体 JSON 语法错误、类型错误、枚举错误、未知任务状态等一律返回
  400 `invalid_input`；v1.1 的少数处理器对语法错误会落成 500。
- **理由**：AC-M1-02 要求错误形状等价且可测；500 不是合法契约响应。
- **影响**：只影响畸形请求；合法请求行为不变。

### D8 — `/api/extract` 的过滤字段在 M1 不生效（澄清性）

- **差异**：`ExtractRequest.accountId` / `emailIds` 被接受（类型上）但 M1 仍按
  “待抽取队列（≤50 封）”执行，与 v1.1 参考实现一致。
- **理由**：v1.1 的抽取是“队列 + 批次 + 同日同文去重”的确定性后处理，按任意 id 子集
  抽取会破坏批次去重语义；AC-M1-16 也不要求子集抽取。
- **影响**：客户端不要依赖过滤；需要重抽取某封时走 `rules/recompute`（打标）或后续
  M2 的新端点。

### D9 — `email` SSE 事件保留但 M1 可选发送（澄清性）

- **差异**：`{type:"email"}` 保留在事件联合中；v1.1 参考实现没有实际发送点。
  Rust M1 可以在“新邮件落库”后发送（用于未读徽标/通知），但不是 M1 契约测试的必需项；
  若发送，载荷 MUST 为 `{id, accountId, subject}`。
- **理由**：M2 的通知需要它；M1 不让它成为门禁，避免与同步车道的进度事件耦合。

### D10 — `dbPath` 字面量保持 `"sqlite"`（澄清性）

- **差异**：`HealthResponse.dbPath` 不返回真实文件路径，固定 `"sqlite"`。
- **理由**：v1.1 实际就返回该字面量；路径属于本机实现细节，返回它会泄漏目录结构且
  与 Rust 数据目录策略（可被环境变量覆盖）冲突。
- **影响**：客户端不得把 `dbPath` 当路径使用。

### D11 — 把参考实现的“事实上端点”纳入契约（新增性）

- **差异**：以下端点在 v1.1 服务端存在但 `api.ts` 没有完整类型，本契约将其冻结：
  `GET /api/drafts/:id`、`POST /api/accounts/:id/login`、`PATCH /api/messages/:id` 的
  `{ok, warning}` 响应、`POST /api/messages/:id/move` 与 `DELETE /api/messages/:id` 的
  `{ok, folder, warning}`、`POST /api/tasks/bulk` 的 `{items}`。
- **理由**：客户端需要它们；不冻结就会由各实现自行发明形状。
- **影响**：纯新增类型；线格式与 v1.1 实际一致。

### D12 — health 增加 `status:"ok"` 兼容字段（新增性）

- **差异**：`HealthResponse` 在 v1.1 的 `ok/version/dbPath/hasProfile/accountCount` 之外，
  增加固定字段 `status: "ok"`。
- **理由**：已冻结的 `scripts/rust-smoke.sh`（foundation 任务）断言 `/api/health` 响应体包含
  `"status":"ok"`；该脚本属于 foundation 的写域，后续车道不得改门禁脚本。
  在服务端响应中同时输出 `ok:true` 与 `status:"ok"` 是唯一不修改门禁的兼容方式。
- **影响**：纯新增字段；v1.1 客户端忽略它。不允许删除/改名 `status`，否则 Rust smoke 门禁失败。

---

## 11. 参考实现边界与契约澄清

这些不是“差异”，而是冻结时明确下来的边界，避免实现者按猜测补语义：

- **R1 — 业务失败 vs 传输失败**：`verify`、`discover`、`autodiscover`、`llm/test`
  的业务失败用 200/400 + `{ok:false, detail}`；只有鉴权/路由/参数结构错误用错误信封。
- **R2 — 本地降级**：`GET /api/messages/:id` 的正文/附件读取失败降级为本地纯文本 + `error`
  SSE，仍 200；附件列表/下载不降级，502。
- **R3 — 抽取批次**：见 D8；`POST /api/extract` 总是处理待抽取队列，HTTP 立即 200。
- **R4 — 分类删除**：非空分类必须 `?confirm=true|1`，否则 409；`message` 里给出数量。
- **R5 — “未分类”计算态**：`__uncategorized__` 不可写；列表不返回。
- **R6 — `tasks.counts`**：全库计数，与 `status`/`from`/`to`/`includeBroadcast` 过滤无关。
- **R7 — 时间排序**：列表按 `sentAt`（UTC 规范化后）排序；客户端不要用原始 Date 头排序。
- **R8 — 搜索**：`/api/messages?search=` 是本地 SQLite 搜索，`%`/`_` 按字面量；
  全局 FTS、分面、跨文件夹搜索是 M2（`/api/search`，见 §12）。
- **R9 — 已读/移动/删除的 warning**：服务器定位不可知（移动后未重同步）时，本地照做并
  返回 `warning`；客户端应显示“需要重新同步”的提示，不应当成失败。
- **R10 — 附件 inline 过滤**：列表/详情只暴露非 inline 附件；正文内嵌图片属于 HTML
  `cid:` 引用，不进入附件区（M1 默认不加载远程/内嵌资源）。
- **R11 — 未知账号的列表过滤**：`GET /api/messages` 不校验账号存在性，未知 `accountId`
  返回空结果；`folders`、`drafts`、`outbox` 会显式 404。`GET /api/tasks` 没有账号参数。
- **R12 — 幂等台账**：只在进程内、只对 `POST /api/send` 生效；`POST /api/outbox` 不去重。
- **R13 — 账号 `config` 只写不读**：`AccountView` 不包含 `config`；发信配置只以
  `AccountSendConfig` 视图返回（不含密码）。
- **R14 — 前后端时区**：服务端按 profile 的 IANA 时区做规则日期解析与展示转换；
  客户端只做展示，不重新解释规则。
- **R15 — `rule.tree` 线格式 vs 存储格式**：HTTP 线上的 `rule.tree` 是 §7.2 定义的
  **裸 v1.1 规则节点联合**（与 `packages/shared/src/rules.ts` 一致）。`{"version":N,"root":…}`
  版本信封是**服务端存储层**的迁移/版本化表示，MUST NOT 出现在任何 API 响应中；
  服务端在输入侧接受该信封并按版本 N 处理（裸节点视为 version 1）。
  理由：C3 要求 AST 版本升级不触发 DB schema 迁移，同时 HTTP 契约保持与既有客户端兼容。
  影响/回退：线格式无变化；未来 AST 版本升级只扩展存储信封，除非节点联合本身改变——
  那种情况必须新增一条有意差异（§10）并升契约版本。

---

## 12. M2/M3 预留端点（非 M1 冻结面）

以下是 split 中后续里程碑需要的路由模块。它们**不属于 M1 契约测试**，本文件只冻结
“新增性规则”，具体形状由各自任务在实现前补充到本文档（追加章节，不修改 M1 形状）：

| 里程碑 | 预留路径/模块 | 说明 |
|---|---|---|
| M2 | `/api/views` | 统一文件夹视图（All/Unified/Unread/Favorite/Recent） |
| M2 | `/api/threads` 或 `/api/messages?threadId=` | 会话线程（References/In-Reply-To） |
| M2 | `/api/contacts` | 本地地址簿 CRUD + 自动补全 |
| M2 | `/api/search` | 全局 FTS + 分面 + Trash/Spam 默认排除 |
| M2 | `/api/folders` 的 POST/PATCH/DELETE | 文件夹 CRUD/拖拽移动（M1 只有 GET） |
| M2 | `/api/messages/:id/spam`、`/api/senders/block` | 垃圾标记/阻止发件人 |
| M2 | `/api/messages/:id/flag`、`/api/messages/bulk` | 旗标/星标与批量已读、移动、删除、归档（M1 只有单封 PATCH/move/delete） |
| M2 | `/api/io/eml`、`/api/messages/:id/eml` | 单封/多封 `.eml` 导入与导出 |
| M2 | `/api/settings` 的远程内容放行键/例外表 | 远程内容 allowlist（按消息/站点/发件人） |
| M3 | `/api/calendar`、`/api/invites` | 本地日历 + ICS + iMIP |
| M3 | `/api/print`、`/api/export/pdf` | 打印预览/PDF 导出 |
| M3 | `/api/keys/pgp`、`/api/keys/smime` | OpenPGP / S-MIME 密钥、证书与口令（加密存储，永不回显） |
| M3 | `/api/io/*` | mbox/vCard/ICS/ZIP 导入导出 |
| M3 | `/api/extensions`、`/api/themes` | WASM 扩展/主题 |
| M3 | `/api/search` 的服务端代理参数 | IMAP SEARCH / Graph `$search` + 本地回退 |

**新增性规则（M1 起持续有效）**：

1. 不得修改 M1 已有路径的方法、状态码、错误形状、字段类型或语义；
2. 新增字段必须可选（客户端忽略未知字段）；
3. 新增端点必须使用新路径或新子路径；
4. 任何破坏性变更必须升本文档版本，并在 §10 记录理由与迁移方式；
5. 新端点的契约测试随该任务提交，不回溯要求 M1 测试通过。

---

## 13. 契约测试清单（AC-M1-02）

`crates/mc-server/tests/contract.rs` 至少覆盖以下断言（真实 axum 实例 + 随机端口 + 临时数据目录）：

### 13.1 鉴权

- [ ] 无 token 请求每个受保护端点 → 401 信封（`code:"unauthorized"`）；
- [ ] 错误 token → 401；`Bearer` 前缀缺失/大小写错误 → 401；
- [ ] `GET /api/health` 无 token → 200；
- [ ] `GET /api/events?token=<正确>` → 200 `text/event-stream`；
- [ ] `GET /api/events?token=<错误>` 且无头 → 401 JSON；
- [ ] 非 SSE 端点（如 `/api/profile?token=…`）不接受查询 token → 401。

### 13.2 路由与错误形状

- [ ] 未知 `/api/*` 路径和方法 → 404 `not_found` 信封；
- [ ] 已废弃的 `GET /api/emails`、`GET /api/emails/:id` → 404（§10 D1）；
- [ ] 畸形 JSON → 400 `invalid_input`（不 500）；
- [ ] 各类 400/404/409/502 的响应体严格等于 `{error:{code,message}}`；
- [ ] `verify`/`discover`/`autodiscover` 的业务失败是 200/400 + `{ok,detail}` 本体；
- [ ] 所有错误 `message` 不含测试用 secret 子串。

### 13.3 端点逐项

- [ ] `GET /api/health` 字段齐全（`ok/status/version/dbPath/hasProfile/accountCount`），
      且响应体包含 `"status":"ok"`（rust-smoke 断言）；
- [ ] profile 单例建档/回读（`profile:null` → PUT → GET）；onboarding 部分更新；
- [ ] settings GET 返回全量默认值；PUT 部分更新合并；未知键 400；
- [ ] accounts CRUD：201/200/404；`AccountView` 不含 `config`/`secret`；secret 不回显；
- [ ] discover/autodiscover/verify/login 的状态码与 SSE 终态；
- [ ] LLM：test 200 `{ok,...}`；configs 201/list 无 key；default/delete 404；
- [ ] folders：400 缺 `accountId`、404 未知账号；
- [ ] messages 列表：limit 默认/夹取、cursor 翻页无重复、筛选组合、排序；
- [ ] message 详情：404、HTML 净化（script/onerror/javascript: 被移除）、inline 过滤；
- [ ] 附件列表/下载：状态码、MIME 白名单、`Content-Disposition`/`nosniff`、404；
- [ ] PATCH/move/delete 的响应与 `warning`；服务器失败不落本地；
- [ ] tasks：过滤/排序/counts 全库、PATCH 事件、bulk 决定持久化；
- [ ] sync/extract 的 200/404 与 SSE 进度；
- [ ] sync/changes：since 排他、limit 夹取、head、seq 升序；
- [ ] categories：201/409/400（未分类）/确认删除；
- [ ] rules：201/200/404/400（AST 深度 >8、坏节点、未知分类）；reorder；recompute 202/404；
- [ ] drafts：upsert 键、覆盖、缺省 id、删除、未知账号 404；
- [ ] outbox：列表过滤、POST 入队、retry 状态限制、delete 快照；
- [ ] send：queueOnly/直发/sent/queued/不可重试错误码；草稿清理；幂等键不重复投递。

### 13.4 SSE

- [ ] 事件名集合与 §9.2 一致；`ready` 首帧、`data:{}`、无 `id`；
- [ ] 业务帧都有合法 `id`，同一连接 `seq` 严格递增；
- [ ] 空闲 15s 内收到 heartbeat 注释行（测试可用缩短的注入时钟）；
- [ ] 断线后带 `Last-Event-ID` 重连 → 按序重放缺失事件；
- [ ] 旧/非法 id → `resync`，且之后事件 id 继续递增；
- [ ] 同一 outboxId：`sent` 后不再有事件；可重试 `failed` 后允许再次 `sending`；
- [ ] 首次 `sync` 是 `connect`；正常终态 `done`；范围级 `error` 后仍能收到 `done`；
- [ ] 抽取/重算的因果顺序（classification → task / finished）；
- [ ] SSE `data` 不含 secret 子串。

### 13.5 分页

- [ ] 空库：`items: []`、`nextCursor: null`；
- [ ] 满页/半页/最后一页；跨页无重复/遗漏；
- [ ] 非法 limit（0、-1、NaN）→ 默认 50；limit=999 → 200 条；
- [ ] 非法 cursor 被忽略（第一页），不 500。

---

## 14. 明确不做 / 未决

- 不做 UI 静态托管、CORS、WebSocket、gRPC、业务 IPC、文件轮询（§10 D5、§1.1）。
- 不做多用户/租户；token 是单用户本机边界（§1.3）。
- M1 不做 `/api/search` 全局搜索、线程、地址簿、日历、打印、导入导出、扩展（§12）。
- 不做真实 Graph/EWS/IMAP 的自动门禁；真实账号路径只做手工清单。
- 未决但不阻塞 M1 的实现选择：
  - SSE 重放缓冲容量（本契约冻结 1024）是否需要按配置调整——M1 固定 1024；
  - `AppSettings` 的 M2 键集合在 M2 任务中补充；
  - `RuleTree` 日期/日期范围操作符的冻结由 rules-date 任务在其文档中给出，
    本契约只要求 `tree` 是合法 AST、非法即 400。

---

*本文档只冻结契约，不包含实现代码。任何实现若与本文档冲突，以本文档为准；若本文档与
`packages/shared/src/api.ts` 冲突，以本文档为准并回写 `api.ts`（见 §10 记录差异）。*
