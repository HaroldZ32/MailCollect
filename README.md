# MailCollect

MailCollect 是 Windows、macOS 和 Linux 上的本地邮件工作台。它连接 IMAP、POP3、SMTP、Microsoft Graph 和 Exchange EWS，区分点名待办与群发广播，并以时间线和甘特图安排任务。

当前桌面端使用 Rust 和 iced。桌面通过经过认证的本机 HTTP/SSE 连接后台，业务状态保存在本地 SQLite。会话、目录、全局搜索和撰写均从原生窗口进入。M3 增加 OpenPGP / S/MIME、日历、主题、受限 WASM 扩展、远端搜索、打印 PDF 和档案导入导出。[M3 API](docs/rust/M3_API.md)

## 构建和安装

安装 Rustup 和本机编译依赖，在仓库根执行锁定构建。

```bash
cargo build --workspace --locked
```

`target/debug/mc-app` 是原生桌面，`target/debug/mc-server` 是后台。发行安装包还包含 `mailcollect` 启动器。它为自己的后台选择回环端口并在窗口关闭后回收子进程。构建、安装器和各平台的人工验证步骤见下列文档。[Rust 构建指南](docs/rust/BUILD.md) · [安装和人工验收](docs/manual-verification-rust.md)

## 邮件和档案

首次启动后，在「个人档案」设置本人邮箱与时区，再添加邮箱账号。应用只对配置允许的账号访问外部服务。设置中的「导入与备份」支持 mbox、vCard、ICS 和 profile ZIP。profile ZIP 恢复需要明确确认，包含个人档案、公开偏好、联系人、日历、规则和主题。邮箱与模型凭据及邮件原件不进入 profile ZIP。[归档契约](docs/rust/M3_API.md#5-高级导入导出备份ac-m3-09)

## 为什么不直接用现成的开源项目

2026-11 在 GitHub 上逐字核对了 6 个候选（star ≥ 100）：

| 项目 | ★ | 许可证 | 结论 |
|---|---|---|---|
| elie222/inbox-zero | 12,906 | AGPL-3.0 + 附加条款（禁止商业化；5 人以上组织需企业授权） | 不可商用，且无甘特图/按人抽取 |
| cloudflare/agentic-inbox | 8,592 | Apache-2.0 | 连不上现有邮箱，锁定 Workers，1 名贡献者 |
| dbish/DispatchMail | 188 | Apache-2.0 | Alpha，已停更 13 个月 |
| herald-mail-app | 148 | FSL-1.1 | 终端 TUI，2 年内禁竞争性商用 |
| NeatMail | 146 | Elastic License 2.0 | 禁托管服务，单模型，无甘特图 |
| aomail-app | 67 | AGPL + 禁转售 | 停更 19 个月 |

没有任何一个同时满足「商用无风险 + 功能完整 + 成熟」，且 6 个项目里 0 个有甘特图。

## 历史实现

`apps/` 和 `packages/` 保留 v1.1 Electron/TypeScript 实现，供对照历史接口。Rust 桌面和安装器的测试、数据目录及迁移步骤适用上方文档。旧 `.data/` 不纳入 Rust 数据库迁移。

## 许可证

本仓库采用 **GPL-3.0**（见 `LICENSE`，与 GitHub 仓库创建时选择的许可证一致）。

分发二进制时提供对应源码及各依赖的适用许可。安装包同时携带内嵌 Noto Sans CJK 字体的 OFL 和归属说明。[字体许可和来源](crates/mc-app/assets/fonts/NOTICE.md)
