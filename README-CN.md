# MailCollect

[English](README.md) · 简体中文

MailCollect 是 Windows、macOS 和 Linux 上的单用户本地邮件工作台。它支持邮件收发、识别点名交办事项，以及在时间线和甘特图上安排已确认的待办。桌面端使用 Rust 和 iced，当前界面为简体中文。

## 安装

在同一个 v0.4.0 发布页下载适合电脑的安装包和 `SHA256SUMS`。[GitHub Releases](https://github.com/HaroldZ32/MailCollect/releases)

| 平台 | 文件 | 安装方式 |
| --- | --- | --- |
| Linux x86-64，Debian 软件包 | `mailcollect_0.4.0_amd64.deb` | 在下载目录运行 `sudo apt install ./mailcollect_0.4.0_amd64.deb`，然后从应用菜单打开 MailCollect。 |
| Windows x64 | `mailcollect_0.4.0_x64-setup.exe` | 运行 NSIS 安装程序，再打开 MailCollect 快捷方式。安装范围为当前用户。 |
| macOS Apple Silicon | `MailCollect_0.4.0_aarch64.dmg` | 打开磁盘映像，将 MailCollect 拖到「应用程序」并从那里打开。 |

打开文件前，在下载目录运行对应的命令，并将结果与 `SHA256SUMS` 里同名文件的摘要核对。

```sh
# Linux
sha256sum mailcollect_0.4.0_amd64.deb
# macOS
shasum -a 256 MailCollect_0.4.0_aarch64.dmg
```

```powershell
# Windows
Get-FileHash -Algorithm SHA256 .\mailcollect_0.4.0_x64-setup.exe
```

发布工作流生成未签名的安装包，macOS 版本也未经公证。核对 DMG 的校验值并确认信任下载来源后，先从「应用程序」尝试打开 MailCollect。如果 macOS 因无法验证开发者而拦截，仅在设备策略允许时，进入「系统设置 → 隐私与安全性 → 仍要打开」，并按提示确认。受管设备如要求批准安装，请按组织的流程联系管理员。[Apple 首次打开说明](https://support.apple.com/en-us/102445)

同一版本还提供对应标签的源码 `mailcollect-source.tar.gz`，其摘要同样列在 `SHA256SUMS` 中。[构建与打包](docs/rust/BUILD.md) · [安装和平台验收](docs/manual-verification-rust.md)

## 首次启动

1. 从已安装的 MailCollect 启动入口打开应用。在「个人档案」填写显示名称、本人邮箱、姓名变体和 IANA 时区。待办抽取用这些信息识别邮件是否点名给你，并解析相对日期。
2. 在「邮箱账号」按邮箱服务商提供的信息添加账号。IMAP 和 POP3 用于收信，发信需另配 SMTP。Outlook.com 和 Exchange Online 使用 Microsoft Graph 设备码登录，受支持的本地 Exchange 使用 EWS。
3. 同步后打开「收件箱」阅读邮件。需要抽取待办时，先配置「LLM 供应商」，再到「待办」审阅抽取结果，到「时间线」安排有日期的待办。[使用指南](docs/USER_GUIDE-CN.md)

## 功能

- 多账号、文件夹与会话、草稿与发件箱、地址簿和本地搜索。IMAP 与 Graph 可使用远端搜索，回退到本地时会标明来源。
- 邮件分类规则、群发提醒、待办审阅和甘特排期。独立的本地日历支持事件、日历任务、ICS 和邮件邀请。
- OpenPGP 和 S/MIME、PDF 预览与导出、主题、按能力授权的 WebAssembly 扩展。支持 EML、mbox、vCard 和 ICS 导入导出，以及个人档案 ZIP 备份。[使用指南](docs/USER_GUIDE-CN.md) · [架构设计](docs/ARCHITECTURE-CN.md)

## 权限与隐私

已安装的启动器会启动受鉴权的本机回环服务和桌面端。邮件与附件保存在本地。邮箱及模型凭据、导入的私钥均加密保存，数据目录由操作系统账号控制访问。默认阻止远程图片。已配置的邮箱服务会收到相应的收发请求。启用模型抽取后，符合条件的邮件可能将清理后的正文、地址字段及个人档案信息发送给所选模型端点。扩展安装后默认停用，须明确授予能力。[隐私与恢复](docs/USER_GUIDE-CN.md#隐私与恢复) · [扩展权限](docs/rust/EXTENSION_API.md)

## 源码与贡献

从对应标签的源码包或仓库检出构建，使用固定版本的 Rust 工具链，在仓库根目录运行 `cargo build --workspace --locked`。构建指南列出各平台的依赖和检查命令。提交贡献时请遵循仓库说明，附上实际运行的检查。Git 历史保留旧版 Electron/TypeScript 实现供参考。[源码仓库](https://github.com/HaroldZ32/MailCollect) · [构建与检查](docs/rust/BUILD.md#运行检查) · [贡献说明](AGENT.md) · [问题反馈](https://github.com/HaroldZ32/MailCollect/issues)

## 许可证

MailCollect 使用 GPL-3.0。二进制分发包含适用的许可证和归属声明，包括内嵌 Noto Sans CJK 字体的 OFL。[GPL-3.0](LICENSE) · [字体声明](crates/mc-app/assets/fonts/NOTICE.md) · [第三方声明](packaging/licenses/THIRD-PARTY.md)
