# MailCollect Rust 安装和人工验收

## 构建安装包

在对应宿主安装官方 Rustup、Python 3.11+、原生 C/C++ 工具链及 CMake。工作区使用 `rust-toolchain.toml` 固定的 Rust 1.99.0。详细系统前置见 [Rust 构建指南](rust/BUILD.md)。以下命令在仓库根目录运行。Windows 用 PowerShell，Python 命令为 `python`；Linux 和 macOS 可用 `python3`。

```bash
cargo install cargo-packager --version '=0.11.8' --locked
python3 packaging/package.py --output target/installers
```

| 目标 | 前置与命令 | 产物及检查 |
| --- | --- | --- |
| Linux x86-64／arm64 | Ubuntu 24.04 或对应架构的兼容构建环境。安装 `build-essential cmake ca-certificates binutils pkg-config libfontconfig1-dev libfreetype-dev`。 | `.deb`。glibc 最低版本从三个输入 ELF 的动态符号版本计算。用 `dpkg-deb -I` 查看版本与依赖，`dpkg-deb -c` 查看三个执行文件、桌面入口、图标和许可。 |
| Windows x64 | Visual Studio Build Tools「使用 C++ 的桌面开发」、Windows SDK、CMake。用官方 `x86_64-pc-windows-msvc` 工具链，在 Developer PowerShell 或配置好的 CI 中运行 `python packaging/package.py --output target/installers`。 | NSIS `.exe`，默认按用户安装。Windows 交互验收用独立 Windows 账号。Linux 也可用官方 GNU Rust 目标、MinGW-w64 POSIX GCC、`makensis` 与 `--target x86_64-pc-windows-gnu` 生成交叉版本。应分别记录 MSVC 原生包、GNU 交叉包与安装实测。 |
| macOS Apple Silicon 或 Intel | 安装 Xcode Command Line Tools、CMake。用各自架构的本机 Rust，在 macOS 上运行命令。`hdiutil` 由 macOS 提供。 | `.dmg` 内含 `MailCollect.app`。安装前用 `hdiutil imageinfo` 检查磁盘映像，用 `plutil -p` 检查 bundle 版本与图标。Linux 环境不提供原生产出。 |

OpenPGP 运行时需要 GnuPG 2.4 的 `gpg`、`gpgconf`、`gpg-agent`。S/MIME 需要 OpenSSL 3 的 `openssl`。Debian 包安装这些依赖、Fontconfig/FreeType 运行库和 CUPS 的 `lp`、`lpstat` 客户端。打印到真实设备还需要本地或远程 CUPS 队列。Windows 安装受信任的 GnuPG 和 OpenSSL 并为测试用户设置 `PATH`，macOS 可安装 Homebrew 的 `gnupg openssl@3`。在启动应用的同一环境执行 `gpg --version`、`gpgconf --version` 和 `openssl version`；若桌面图标的会话环境缺少工具，可从已配置 `PATH` 的终端启动安装目录内的 `mailcollect` 或 `.app/Contents/MacOS/mailcollect`。缺少工具时，普通邮件流程应仍可用，加密操作应返回不含凭据的类型化错误。

`--bin-dir` 接收已经验收的同一目标 `mc-app` 和 `mc-server`，脚本保留其字节并验证可执行格式和架构。没有此选项时脚本从当前源码执行锁定 release 构建。安装入口 `mailcollect` 启动同位置的后台和桌面两个程序。两个独立路径的 SHA-256 与启动器一起记录到 `PACKAGED-INPUTS.sha256`，安装包校验值写到 `SHA256SUMS`。首次安装打包工具或构建需访问公共分发站点。当前入口生成无发行者签名的安装包。企业签名和 macOS 公证属于单独交付。

可在 Linux 测试容器中通过下列命令验证实际安装。桌面检查以普通用户运行。

```bash
sudo apt-get update
sudo apt-get install -y ./target/installers/*.deb python3 xvfb xauth x11-utils
xvfb-run -a -s '-screen 0 1600x1000x24 -nolisten tcp' python3 packaging/smoke-deb.py
```

GitHub Actions 的 `Native installers` 支持在签收分支上手动触发，安装器和对应源码均可在该次运行的 Artifacts 下载。每个 runner 生成一项安装包、`SHA256SUMS`、`PACKAGED-INPUTS.sha256`、`BUILD-INFO.json` 和 `INSTALLER-RECEIPT.json`。收据记录运行 ID、`GITHUB_SHA`、实际宿主与 Rust 目标、包和程序散列、版本、图标、许可证以及隔离启动结果。Linux 经 apt 安装并打开 Xvfb 窗口，Windows 在临时目录静默安装后运行服务并卸载，macOS 校验并只读挂载 DMG 后复制应用并启动服务。Windows 和 macOS 桌面窗口、真实打印机及真实证书仍使用下方的人工步骤。

启动器按数据目录持有进程锁。已安装应用采纳服务端的平台默认路径，`MC_DATA_DIR` 可作明确测试覆盖。登录状态和密钥保存在运行时数据目录，关闭窗口会关闭启动器自己启动的服务。

| 平台 | 默认应用数据目录 |
| --- | --- |
| Linux | `$XDG_DATA_HOME/mailcollect`。该变量缺失或为空时使用 `$HOME/.local/share/mailcollect`。 |
| Windows | `%APPDATA%\mailcollect` |
| macOS | `$HOME/Library/Application Support/mailcollect` |

## 发布标签

将 `release/*` 或 `hotfix/*` 合入 `main` 后，由有标签推送权限的维护者在该提交新建并推送 `vX.Y.Z`。标签数字须与 `Cargo.toml` 的工作区版本及实际打包版本一致，并使用未发布的版本号。安装器当前的 `0.1.0` 已被历史标签 `v0.1.0` 占用。首次 Rust 正式发行需在发布分支上另行确定新版本，保留既有标签和 Release。

`HaroldZ32/MailCollect` 的新版本标签通过 Linux 检查、三平台原生安装验证与同一提交的源码归档后，工作流在草稿中组装 GitHub Release。Release 包含 Linux x64 `.deb`、Windows x64 NSIS `.exe`、macOS Apple Silicon `.dmg`、`mailcollect-source.tar.gz` 和覆盖四项资产的 `SHA256SUMS`。下载后在同一目录运行 `sha256sum -c SHA256SUMS`。本机构建和安装收据保存在该次运行的 Artifacts，安装包无发行者签名或 macOS 公证。PR、分支推送和手动运行均在 Actions 内交付检查结果或工件。

发布步骤失败时可重跑失败的作业，使用同一运行的工件补全与标签、提交匹配的工作流草稿。已发布且资产完整匹配时，重跑直接成功。工作流在发布前后核对远程标签解析出的提交。GitHub 的发布请求无法对标签提交执行原子比较，彻底消除请求间的竞态需要 GitHub 在发布前禁止该标签被移动或删除。

## 从已审核输入重建源码包

在 Linux/GNU 用户空间，从签收的 Git 树和公开产品文件 SHA-256 清单执行。清单采用 `sha256sum` 格式，应含全部工作区源码、两个 Cargo 锁文件、字体和许可、`packaging/`、文档及相关工作流。树与清单均由独立验收签收；脚本验证所列文件的内容，归档保持向外可读。

```bash
manifest_sha=$(sha256sum "$accepted_inputs" | cut -d ' ' -f 1)
bash packaging/source.sh "$accepted_tree" "$accepted_inputs" "$manifest_sha" "$new_archive"
tar -xzf "$new_archive" -C "$empty_extract"
(cd "$empty_extract/MailCollect" && sha256sum -c SOURCE.sha256)
bash packaging/cold-build.sh "$empty_extract/MailCollect" "$new_build_dir" "$pinned_toolchain_bin"
```

首次冷构建需要 Rust 官方工具链和 crates.io。冷构建入口使用未占用的 Cargo 缓存、编译目录和应用数据目录，在 Linux 非 root 用户下执行，生成两个可执行文件和实际健康响应。若只需普通源码构建，解压后运行 `cargo build --workspace --locked`。

## 三平台安装后的人工检查（AC-M3-10）

| 步骤 | 预期 | 排障 |
| --- | --- | --- |
| 核对 `SHA256SUMS`。Windows 运行 NSIS 安装器，macOS 挂载 DMG 后将应用拖入 Applications，Linux 安装 `.deb`。 | 安装器显示正确产品、版本和图标。应用内部包含启动器、桌面和服务，以及 GPL/OFL 文件。 | 重新检查目标架构、glibc 下限、签名状态和原始 SHA。受管设备请交由管理员或使用批准的隔离测试环境。 |
| 通过桌面入口启动应用，保留系统默认数据路径。 | 首次运行显示设置或引导，窗口可读；只有回环服务，SQLite 位于上表对应的用户目录。曾保留的旧 `.data` 内容不变。 | 查看终端输出或事件查看器。确认该目录可写、没有同目录会话、桌面会话的 X11/Wayland 库可用。 |
| 用合成邮件打开正文、切换规则页并关闭窗口，确认服务也停止。 | 中英文正文可读，后台进程随窗口关闭。应用重启仍可读取原用户数据。 | 若出现字形替换，核对产物携带的 Noto 许可证和字体加载，检查 `MC_APP_CJK_FONT` 覆盖。 |
| 用系统界面卸载、或移除 macOS 应用 bundle 后重新安装。 | 二进制和入口正常移除，重装使用原用户数据目录。 | 若系统要求清理数据，先备份该目录并在一次性测试账号验证。 |

## 人工功能验收（AC-M3-14）

使用独立测试邮箱、证书、私钥、模型配置和数据目录。每次记录 OS 版本、包 SHA、步骤、结果、证据位置与故障原因。截图可遮盖邮箱和真实邮件，日志只留无凭据的类型化错误。以下属于人工检查。

| 功能 | 前置及步骤 | 预期及排障 |
| --- | --- | --- |
| IMAP/SMTP | 用已知允许的账户配置 IMAP 与 SMTP TLS。分次同步两封合成邮件，跨文件夹移动一封，再发送带附件的回信；关闭并重启。 | 邮件去重，已发送可读回，SMTP 与 IMAP 各走正确配置。失败时核对服务主机、端口、TLS 信任、账户认证与专用发信设置。 |
| Graph、现场 Exchange | 在已批准的租户配置设备码或现场认证。完成登录、增量读信、附件、移动与发信，模拟授权撤销后再登录。 | 仅测试账号状态刷新，无授权时失败明确，旧缓存无意外外发。分别使用 [Graph](manual-verification-graph-personal.md) 和 [Exchange](manual-verification-exchange-onprem.md) 检查。 |
| Linux、Windows、macOS 输入法 | 在每个平台启用中文输入法。在主题和正文分别输入短语，确认组合态、候选选择、回车提交，保存草稿并重开。 | 组合文本可见，回车只提交候选，正文和标题完整持久化。记录输入法、桌面会话和触发按键。 |
| 三平台通知 | 从第二测试账号接收一封新邮件，分别检查通知关闭、声音关闭和正常开启；点击通知正文。 | 不重复通知，关闭声音只影响声音，点击回到正确账号和邮件。核对平台权限、勿扰、音量及系统桌面会话。 |
| 三平台打印 | 打开一封两页以上的合成中英文邮件，预览，导出独立 PDF，然后选测试打印机打印。 | 分页和中文可读，远程内容默认阻断。失败时先核对 PDF，再查系统打印队列和驱动权限。 |
| OpenPGP、S/MIME | 准备隔离发件人与收件人并生成实际测试证书、密钥。导入公钥及有口令的私钥，做双向签名和加密，检查错误口令。 | 正确公钥验签和私钥解密，错误口令不写半成品，无私钥、口令、正文泄露。排查指纹、证书有效期、收件人匹配和证书用途。 |
| 真实 LLM | 用获准的提供方测试配置与只含合成内容的中英文邮件。比对原文、证据引用、模型任务输出和待办分类。 | 观察引用可追溯和结果质量，保留错误类别、模型名和脱敏计数。连接异常时核对网络、模型能力、限流及账户权限。 |
| 远端搜索 | 分别使用获准的 IMAP 及 Graph 测试账号，按账号和文件夹搜索正文，切断提供方连接后重试。 | 命中范围正确，超时使用明确标记的本地结果，重复恢复时不串账号或游标。 |
| 档案恢复 | 在测试档案添加联系人组、规则、日历及主题，生成 profile ZIP。在另一测试库恢复，先取消确认，再显式确认，关闭应用重开。 | 旧库和损坏归档保持完整，新库映射组成员、规则和日历 UID，邮箱凭据与原邮件不随 profile ZIP 迁移。 |
