# MailCollect 架构设计

[English](ARCHITECTURE.md) · 简体中文 · [使用指南](USER_GUIDE-CN.md) · [构建](rust/BUILD.md)

## 进程与数据流

安装包中的 `mailcollect` 启动器为用户数据目录持有会话锁，生成会话令牌，并让 `mc-server` 在系统分配的回环端口上监听。服务端通过临时启动文件报告地址。启动器将地址和令牌交给 `mc-app`，窗口退出时关闭自己启动的服务。桌面业务请求统一使用受鉴权的 HTTP，服务端发送事件（SSE）报告进度和变更。[启动器](../packaging/launcher/src/main.rs) · [HTTP/SSE 契约](rust/API_CONTRACT.md)

```mermaid
flowchart LR
    Launcher[mailcollect 启动器] --> App[mc-app 桌面端]
    Launcher --> Server[mc-server 本机服务]
    App -->|受鉴权的 HTTP| Server
    Server -->|SSE| App
    Server <-->|mc-mail| Mail[邮箱服务]
    Server -->|mc-store| DB[(本地 SQLite)]
    Server --> Pipeline[mc-rules 与 mc-pipeline]
    Pipeline -->|mc-llm| Model[已配置的模型端点]
    Server --> Ext[mc-ext Wasm 宿主]
    Server --> PDF[mc-print PDF 生成]
```

| 组件 | 职责 |
| --- | --- |
| `mc-app` 和 `mc-shared` | iced 客户端负责界面、交互和本地呈现。`mc-shared` 提供客户端和服务端共用的线协议及领域类型。 |
| `mc-server` 和 `mc-store` | 服务端负责 API 鉴权、账号隔离和后台任务。存储层负责 SQLite、前滚迁移、本地全文索引和凭据加密。 |
| `mc-mail` | IMAP、POP3、SMTP、Graph、EWS 适配器，以及 MIME、邮件安全和日历邮件格式。 |
| `mc-rules`、`mc-pipeline` 和 `mc-llm` | 规则求值、待办证据及日期处理，以及已配置模型的协议适配。 |
| `mc-ext` 和 `mc-print` | 扩展宿主执行授权与资源预算。打印渲染器生成预览、导出及各平台打印所用的 PDF。 |

## 从收信到待办

1. 同步后台任务按账号状态向服务商取信，在本地保存去重后的邮件及增量同步进度。单账号连接失败时，该账号可以进入离线状态，已有本地邮件仍可访问。[同步实现](../crates/mc-server/src/workers/sync.rs) · [账号状态事件](rust/M2_ACCOUNT_STATE_EVENT.md)
2. 抽取后台任务执行已配置规则，检查群发和同一天重复正文等信号，并将符合条件的邮件交给默认模型。它用清理后的原文核对证据，按发信时间和档案时区解析日期短语。待办保留来源邮件与引用，供用户审阅。重试时按来源邮件与待办标题去重。[抽取实现](../crates/mc-pipeline/src/extract.rs) · [待办存储](../crates/mc-store/src/repos/todos.rs)
3. 业务写入在同一 SQLite 事务追加 `change_log`。提交成功后发布 SSE 通知，客户端重新读取相关视图。当前服务进程保留有限事件供重放。服务重启或事件超出重放窗口时，客户端收到 `resync` 后刷新当前视图。变更日志为以后实现同步预留，当前应用的数据模型为本机单用户。[SSE 与持久化](rust/M3_API.md#6-事件与持久化) · [重放与重连](rust/M2_WIRE_ADDITIONS.md#鉴权重连和向后兼容)

## 发信、恢复与限制

- 撰写提交发信快照到发件箱。服务端以幂等键绑定同一内容的重复提交。发件箱后台任务通过已配置的发信路径投递，对可重试故障使用退避并记录投递状态。应用重启后，受保护的投递可能需要重新解锁本机私钥。[发信契约](rust/API_CONTRACT.md#8-草稿发件箱与发送) · [邮件加密与发信](rust/M3_API.md#1-密钥签名与加解密ac-m3-0102)
- 本地搜索使用 SQLite 全文索引。远端搜索查询单个 IMAP 或 Graph 账号，并将命中映射到同一账号的本地记录。远端查询不支持、不可用、超时或返回不完整时，改用同一范围的本地查询。[搜索契约](rust/M3_API.md#3-服务端搜索代理ac-m3-07)
- 个人档案 ZIP 恢复先校验整个归档，再提交合并。Rust 数据库支持按版本前滚迁移。历史 Electron 数据目录的迁移需另行处理。[档案契约](rust/M3_API.md#5-高级导入导出备份ac-m3-09)
- 复制或恢复整个 SQLite 数据目录前，先退出已安装的应用，等启动器及其启动的服务退出，并停止所有使用该目录的独立 `mc-server` 进程。预写日志（WAL）可能保存尚未写回主数据库文件的已提交事务。请整目录复制或恢复，以保持各文件的一致性，包括仍存在的 SQLite 附属文件和配对的 `secret.key`。备份含邮件数据及解密已存凭据所需的密钥，仅授权人员可访问。[SQLite 设置](../crates/mc-store/src/db.rs) · [数据目录](manual-verification-rust.md)

## 信任边界

- API 以回环地址和会话令牌限定访问。SQLite 和数据目录由操作系统账号保护，保存的凭据与私钥由本机主密钥通过 AES-256-GCM 加密。Graph 令牌缓存按账号分开并加密。完整数据目录的副本含敏感文件，需要与原目录同等保护。[凭据存储](../crates/mc-store/src/crypto.rs) · [Graph 缓存](../crates/mc-server/src/routes/accounts/graph.rs)
- 阅读器净化 HTML，默认阻止远程图片，只获取当前邮件、发件人或站点策略允许的资源。打印使用本地内容，跳过远程资源。邮件与模型请求分别发送到相应的服务端点。[远程内容契约](rust/API_CONTRACT.md#156-远程内容与撰写t103t105ac-m2-1112) · [打印](rust/PRINT.md)
- 扩展使用 core Wasm，不开放 WASI 导入、文件系统、进程或网络访问。服务端只执行已授权的钩子，输入受限，输出须符合所声明的界面结果。撰写变换的结果需由用户确认后才能应用到草稿。[扩展 ABI 与授权](rust/EXTENSION_API.md) · [主题格式](rust/THEMES.md)
