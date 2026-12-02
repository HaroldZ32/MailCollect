# MailCollect 扩展 API v1

本地安装的扩展使用 core WebAssembly，在 `mc-server` 内由 `mc-ext` 的 Wasmtime 宿主运行。iced 经现有受鉴权 HTTP 请求获取工具栏、列表列和撰写变换。扩展没有第二条业务传输或桌面进程入口。AC-M3-06/12 的宿主约束和验证以本页为准。[M3 HTTP 总则](M3_API.md)

## 1. 安装清单

`POST /api/extensions` 的 `multipart/form-data` 恰有 `manifest`（UTF-8 JSON）和 `module`（原始 `.wasm`）各一份。清单 32 KiB、模块 4 MiB 上限。每次安装先完整校验，成功后原子写入应用控制的扩展存储。新安装为停用且授权为空。同 ID 返回 409，v1 的更换流程为显式卸载后安装；旧授权不继承。清单无 `permissions` 或钩子时不可启用。以下为完整结构，其中 `commands`、`columns`、`transforms` 必须出现并可为空。

```ts
type Capability = "ui.command" | "mail.column" | "compose.transform";
interface ExtensionManifestV1 {
  apiVersion: 1;
  id: string;
  name: string;
  version: string;
  permissions: Capability[];
  commands: {id: string; label: string; placement: "toolbar" | "command"}[];
  columns: {id: string; label: string}[];
  transforms: {id: string; label: string}[];
}
```

扩展 ID 使用 1–64 字节的小写 ASCII `[a-z][a-z0-9.-]*`，钩子 ID 使用 1–32 字节的 `[a-z][a-z0-9_-]*`。版本为无前缀 SemVer，长度 ≤64 字节。名称和标签 trim 后须非空，最多 80 个 Unicode 字符，无控制字符。三种钩子各最多 16 条，ID 在所属扩展内全局唯一。`permissions` 是声明钩子所需能力的去重集合，禁止未知能力、字段、版本和 JSON 重复键。ABI 映射的导出必须与已声明权限相符。独立界面身份采用 `(extensionId, hookId)`。

## 2. HTTP 管理与调度

本节沿用 M3 鉴权与错误信封。`ExtensionView` 为 `{manifest:ExtensionManifestV1,enabled:boolean,grants:Capability[]}`。`enabled` 是用户选定的启用状态。被禁用、能力不足或本轮不可用的钩子不能执行。列表以扩展 ID 排序，扩展内保持清单顺序。

| 请求 | 成功结果与约束 |
| --- | --- |
| `GET /api/extensions` | 200 `{items:ExtensionView[]}`。 |
| `POST /api/extensions` | 201 `{extension:ExtensionView}`，安装和校验。 |
| `PATCH /api/extensions/:id {enabled?:boolean,grants?:Capability[]}` | 200 `{extension}`，至少一项，授权数组整体替换，必须是已声明集合的子集。启用要求全部所需授权已确认，可与授权同一请求提交。撤销任一所需授权原子停用。 |
| `DELETE /api/extensions/:id` | 200 `{ok:true}`，删除清单、模块与授权。未知 ID 为 404。 |
| `GET /api/extensions/hooks` | 200 `{commands:CommandHook[],columns:ColumnHook[],transforms:TransformHook[]}`，每项为对应清单钩子加 `extensionId`，只列当前可调度钩子。 |
| `POST /api/extensions/:id/commands/:hookId/run {}` | 200 `{result:CommandResult}`，由显式按钮/命令动作触发。 |
| `POST /api/extensions/:id/columns/:hookId/render {messageIds:string[]}` | 200 `{items:{messageId:string,text:string|null}[]}`，按请求中 ID 首次出现的顺序返回，每次最多 50 封。 |
| `POST /api/extensions/:id/transforms/:hookId/preview {subject,bodyText,bodyHtml}` | 200 `{result:ComposeResult}`，由用户在当前撰写窗口主动调用。结果须经宿主净化并由用户确认后应用；正文预览请求不自动保存或发信。 |

缺失扩展、钩子或邮件为 404。停用、授权不足、运行失败、陷阱及预算耗尽为 409 `invalid_input`，返回固定安全说明；无效输入或清单为 400。列计算逐封隔离，单封钩子异常以 `text:null` 表示，内建列和原列表继续可用。启用、停用、授权变化、安装和卸载均在提交后发 `extensions-changed {extensionId:string}`。撤销立即阻止新调用，已执行结果在交付前复查启用和授权版本；失效结果丢弃。UI 刷新管理列表及声明的工具栏/列表列，功能运行本身不发布持久化事件。[M3 事件规则](M3_API.md#6-事件与持久化)

## 3. core Wasm ABI

业务边界为 UTF-8 JSON，不暴露数据库句柄、客户端 token、路径或 provider 对象。文件是单一 Wasm core module（`wasm32`，32 位线性内存），必须导出 `memory`（单一、非共享）与 `mc_alloc(size:i32) -> i32`。按清单能力导出以下一个或多个函数，每次调用的新实例由宿主实例化和回收。模块不含 start 函数及任何导入，包括 WASI。命名表以外的导出不会被宿主调用。

| 能力 | 导出 | JSON 输入 `value` | 成功 `value` |
| --- | --- | --- | --- |
| `ui.command` | `mc_command` | `{}` | `CommandResult = {notice:string\|null}`，最多 256 个字符，纯文本。 |
| `mail.column` | `mc_column` | `ColumnInput = {subject:string,fromName:string\|null,fromEmail:string,sentAt:string,isRead:boolean,hasAttachments:boolean}`，来自同一条已授权本地列表行。 | `{text:string\|null}`，最多 80 个字符，纯文本。 |
| `compose.transform` | `mc_compose` | `{subject:string,bodyText:string,bodyHtml:string\|null}`，为当前用户显式提交的正文快照。 | `ComposeResult` 同输入形状，整组替换；`null` 清除 HTML，文本始终提供。 |

每个钩子函数签名 `fn(input_ptr:i32, input_len:i32) -> i64`。宿主按 UTF-8 字节数分配输入，`mc_alloc` 返回的是非零 WASM 地址偏移；宿主完成边界检查后拷入 `{"abiVersion":1,"hookId":"…","value":…}`。钩子返回值按无符号 64 位读取，高 32 位为结果地址，低 32 位为结果字节长度。返回零或地址/长度越界视为运行失败。宿主在回收实例前拷贝结果。成功结果为 `{"ok":true,"value":…}`，受控业务拒绝为 `{"ok":false,"code":"invalid_input"}`。结果必须是单个对象，拒绝未知字段、重复键、无效 UTF-8 与额外数据。实例销毁回收内存，宿主无需调用释放函数。

命令 `inspect` 的入参、出参可用下列 JSON 验证，客体调用对应 `mc_command`。

```json
{"abiVersion":1,"hookId":"inspect","value":{}}
```

```json
{"ok":true,"value":{"notice":"Local fixture ready"}}
```

管理员通过 `PATCH /api/extensions/example.fixture` 提交 `{"grants":["ui.command"],"enabled":true}` 后，客户端通过 `POST /api/extensions/example.fixture/commands/inspect/run` 发送 `{}`。成功返回 `{"result":{"notice":"Local fixture ready"}}`。

宿主先验证申请长度、偏移、加法溢出和线性内存边界，拷贝后校验 JSON 深度（≤16）。输入/输出通用上限各 256 KiB，命令及列结果另有 2 KiB 字节上限。撰写结果还受当前撰写消息的文本和净化约束，任何不合法输出不改变原草稿。命令只返回提示，列只返回纯文本，变换仅能返回主体字段。收件人、附件、原件、签名、发件账号、加密设置、发送/排队授权不能由扩展改变。

## 4. 权限、预算与安全验证

- 安装只检查并保存，启用前须在扩展管理器逐项显示声明能力并由用户授权。账号摘取仅取已经归属检查的本地列表行；命令无邮件上下文可读取，撰写快照仅经用户动作传入。扩展不能枚举历史、读附件、凭据、系统设置或任意墙钟数据。WASI、文件系统、网络、进程、系统剪贴板和 shell 能力在 v1 无可授权项。扩展分离实例与内存。
- 单实例线性内存上限 16 MiB，Wasm 栈上限 512 KiB，单调用总预算 1,000,000 fuel、墙钟 100 ms。`mc_alloc` 与钩子共享预算。宿主同时调度最多两个实例，排队最多八个请求，超额快速回退；列批次的宿主截止为 1 秒，未完成行给出 `null`。本地最多 32 个已安装扩展。安装验证和编译不占用 UI 线程，编译失败不会替换既有文件。输出和异常不得暴露客体调试字符串、邮件内容、内存、路径或 token。
- 过载、陷阱、预算耗尽或非法输出结束本次调用。每文档的撰写变换串行确认且只修改本地草稿状态；邮件列表缓存键含扩展版本、授权版本、钩子和实际列表行输入。撤销时丢弃相应缓存。失败不会使其它扩展、发送或收信不可用。
- 独立自动验证只运行安全的本地宿主探针。验证三种正常输出、拒绝未授权钩子、拒绝合成模块的不允许导入、预算回收、受控失败隔离、不合法元数据和撤销后丢弃。使用合成邮件及数据，校验主程序仍可操作，日志只有脱敏错误。无真实邮箱、凭据、网络探测或复现型载荷。安装均通过真实 HTTP 管理入口，至少一条正常钩子通过真实 iced 界面调用。
