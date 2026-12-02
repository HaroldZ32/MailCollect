# M2 补充线协议

本页记录 T67、T71 和 T100 已实现并复核的三项增量。账号状态、目录层级和远程内容策略沿用 T52 签收的 §15.1、§15.4、§15.5、§15.6 与 §15.9。M1 的接口、事件集及历史验收仍以 [API 契约 §1–14](API_CONTRACT.md) 为准。

## 文件夹详情查询

`GET /api/folders?accountId=<id>&details=1` 使用 `Authorization: Bearer <token>`，成功返回 HTTP 200 和 `{ "items": [ … ] }`。查询限定一个账号，按 `path` 升序返回真实文件夹。缺少或使用无效 token 返回 401，省略或传空 `accountId` 返回 400 `invalid_input`，未知账号返回 404 `not_found`。

```ts
interface FolderView {
  id: string;
  accountId: string;
  path: string;
  name: string;
  parentId: string | null;
  role: "inbox" | "sent" | "drafts" | "trash" | "archive" | "junk" | "other";
  unread: number;
  favorite: boolean;
  threaded: boolean;
  searchEnabled: boolean;
}
```

`unread` 是 0 至 4294967295 的整数。`id` 是稳定的真实目录标识，`parentId` 是同账号父目录的标识，根目录为 `null`。客户端用 `parentId` 建树。`path` 是提供方目录路径，同类提供方也可能使用不同分隔符。`favorite` 和 `threaded` 分别表示有效的收藏和线程显示偏好，默认分别为 `false` 和 `true`。`searchEnabled` 表示当前有效搜索偏好。普通目录默认可搜索，Trash 和 Junk 默认排除，显式偏好可覆盖默认值。

只有字面 `details=1` 使用此详情投影。省略时沿用 §5.1 的 `{items}`，行保留 `accountId`、`path`、`role`、`unread`，并遵守 §15.5 对可选 `id` 的约定。无详情字段的旧客户端继续读普通列表。详情查询可能为缺少的或待核对的目录元数据刷新本地快照。T78 在真实 M1 SQLite 升级后比对了普通及详情读取，并验证了两账号的原有目录 ID、真实父关系、三种偏好及不同分隔符。[T78 独立复核](../../evidence/m2/folders/t78/REVIEW.md)

## SSE 缓存失效事件

两个事件的 `data` 都是单行 JSON 对象。各自唯一的字段为必填的不透明字符串。请求校验失败或事务回滚时不发布相应事件。

| `event` | 完整 `data` 形状 | 发布时机与读取入口 |
| --- | --- | --- |
| `account-sync` | `{ "accountId": string }` | 账号创建或删除、启停后台收信、修改收信连接配置或提交入站凭据更新成功后发布。客户端重新读取 `GET /api/accounts`。 |
| `remote-content-changed` | `{ "revision": string }` | 提交远程内容例外的实际增删改，或通过 `PUT /api/settings` 实际修改 `remoteContentDefault` 后发布。客户端重新读取 `GET /api/settings/remote-content` 和活动邮件的 `GET /api/messages/:id/remote-content`。 |

`accountId` 指向需要刷新状态的账号，删除后重读时该账号可能已经缺席。状态和重试时间以 `GET /api/accounts` 为准，M2 可选字段为 `syncState`（`idle`、`syncing`、`offline`、`stopped`）及 `retryAt`（RFC3339 时间字符串、`null` 或省略）。停用时保留已缓存的邮件和未读数，显示「收信已停止」。iced 清除该账号还未发出的通知批次。收信进度仍由 `sync` 发出，新邮件提示仍由实时 `email` 的 `notify:true` 控制。T101 用另一 bearer 客户端停用账号，实际观察到提交后的事件、同 ID 和载荷的重放、无需手动刷新出现停止提示，以及无新邮件帧。[T101 停用与重连复验](../../evidence/m2/notifications/t101/REPORT.md)

`revision` 是已持久化的全局远程内容策略版本，与上述策略读取和邮件资源计划给出的 `revision` 同域。仅比较相等性。重复保存同一例外、删除已不存在的例外或写入未改变的全局默认值均不发布此事件。收到需要刷新的版本时，活动阅读器先取消旧任务并移除已显示的远程图片，然后读取策略和资源计划。两份读取的版本一致，且当前账号、邮件及活动视图仍满足 §15.6 时，才可使用已确认的计划。无法确认版本时继续阻断。帧中只有版本字符串。T84 验证了生产 API 重启后保留版本及例外，撤销更新版本，并用合成静态图片传输验证另一客户端撤销后活动阅读器清除图片且没有额外请求。[T84 远程内容复核](../../evidence/m2/remote/t84/REPORT.md)

## 鉴权、重连和向后兼容

`GET /api/events` 继续使用 `Authorization: Bearer <token>`，并支持此 SSE 路径专用的 `?token=`。无有效凭据返回 401，成功返回 HTTP 200 `text/event-stream`。两项增量事件都是提交后的业务帧，使用相同的全局 `<epoch>:<seq>` 事件 ID，`seq` 在该进程中递增。发布顺序与重放均沿用 [§9](API_CONTRACT.md#9-sse-事件流)。

重连优先发送最近的业务事件 ID 作为 `Last-Event-ID`，也可用 `?lastEventId=`。同一进程的缓冲覆盖该 ID 时，按序补发遗漏的帧并保留两种失效帧的 ID 和 `data`。进程只保留最近 1024 个业务事件。没有 ID 时直接接实时帧。`resync` 的 `reason` 为 `epoch`（跨进程）、`gap`（已离开缓冲）或 `invalid`（格式无效或超前），客户端按当前视图全量刷新，包含相关账号状态和活动邮件的远程内容策略。`ready`、`resync` 和心跳均不分配 ID 或重放。客户端容忍重复送达，并将两个事件作为幂等的读取提示。

M1 客户端按 §12 忽略未知事件名，归档 M1 的 §9.2 事件集仍按原样独立验收。T78、T84 和 T101 分别验证上述表面。按 §15.9，集成验收在同一个服务进程与 SSE 连接上检查两种名称、完整载荷、顺序、凭据拒绝及重放，同时读回目录详情、账号状态和远程资源计划。[T101 的 M1 前向兼容证据](../../evidence/m2/notifications/t101/m1-sse-forward-compat.log)
