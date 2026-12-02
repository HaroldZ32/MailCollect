# 构建 Rust 桌面端和服务

## 准备工具

安装 Rustup 并在新终端确认 `rustup` 可用。进入仓库根目录后，rustup 会根据 `rust-toolchain.toml` 选择并在需要时下载 Rust 1.99.0。首次构建需要访问 Rust 官方工具链下载站和 crates.io。[Rustup 安装说明](https://rustup.rs/)

Linux 可用 Ubuntu 24.04 或同版本工具链的发行版。Ubuntu 安装命令如下。

```bash
sudo apt-get update
sudo apt-get install -y build-essential cmake ca-certificates pkg-config libfontconfig1-dev libfreetype-dev perl clang libclang-dev
```

`build-essential` 提供 C/C++ 编译器、链接器、归档工具和 Make。Cargo 用本机工具链构建随源码分发的 SQLite 和 TLS 加密依赖。工作区启用了 `rusqlite` 的 `bundled` 特性，HTTP 和邮件 TLS 使用 rustls，构建不需要系统 OpenSSL 或 SQLite 开发包。Linux 桌面同时支持 X11 和 Wayland。Wayland 窗口装饰标题由 winit 的 crossfont 后端通过 FreeType 和 Fontconfig 渲染，构建需要 `pkg-config` 与两者的开发包。发行版也可能将 Fontconfig 开发包命名为 `libfontconfig-dev`。X11、Wayland 和键盘协议库仍在运行时加载。macOS 和 Windows 构建无需这些 Linux 字体开发包。运行时软件包依赖 `libfontconfig1` 和 `libfreetype6`。

OpenPGP 的 Sequoia 后端静态编译 `Cargo.lock` 固定的 OpenSSL 3.6.3，无需系统 OpenSSL 开发包。构建需要 Perl、C 编译器和供 bindgen 使用的 libclang。macOS 使用 Xcode 工具链的 libclang。Windows 使用初始化后的 MSVC、`nmake`、Strawberry Perl、NASM 及 LLVM libclang。CI 使用同一个平台准备步骤。安装器随附对应的许可公告，工作流也生成与同一提交绑定的源码归档。 [CI 前置条件](../../.github/actions/crypto-build-tools/action.yml) · [第三方公告](../../packaging/licenses/THIRD-PARTY.md)

| 平台 | 本机构建工具 |
| --- | --- |
| macOS | Xcode Command Line Tools（`xcode-select --install`）和 CMake。CMake 可通过 `brew install cmake` 安装。 |
| Windows | Visual Studio Build Tools 的「使用 C++ 的桌面开发」工作负载，含 MSVC、Windows SDK 和 CMake。使用 Windows 的 MSVC Rust 工具链。 |

## 编译

从仓库根目录执行以下命令。`Cargo.lock` 随仓库提供，`--locked` 固定依赖解析结果。

```bash
cargo --version
rustc --version
cargo build --workspace --locked
```

默认产物位于 `target/debug/`。

| 二进制 | 用途 |
| --- | --- |
| `mc-server`（Windows 为 `mc-server.exe`） | 本机 HTTP/SSE 服务 |
| `mc-app`（Windows 为 `mc-app.exe`） | iced 原生桌面客户端 |

桌面客户端连接本机服务。[HTTP/SSE API 契约](API_CONTRACT.md#11-传输与地址) 说明了监听地址和本机启动握手。Linux 下打开窗口需要正在运行的 X11 会话或 Wayland compositor。常规桌面安装通常已有对应运行库。精简镜像需要 `libfontconfig1 libfreetype6`，并可按会话安装协议运行库，例如 X11 安装 `libx11-6 libx11-xcb1 libxcb1 libxkbcommon-x11-0`，Wayland 安装 `libwayland-client0 libwayland-cursor0 libxkbcommon0`。`mc-app` 内嵌 Noto Sans CJK SC Regular，中文界面和正文随桌面二进制即可显示。仍可用 `MC_APP_CJK_FONT` 指定同字族字体文件，或在二进制旁提供 `assets/fonts/NotoSansCJKsc-Regular.otf`。分发桌面二进制时，请随附字体许可和归属声明。[字体许可与来源](../../crates/mc-app/assets/fonts/NOTICE.md)

X11 或 Wayland 会话是打开窗口的运行条件。CI 可以在没有桌面会话的 runner 上编译。

MailCollect Rust 工作区各 crate 的 `license-file` 统一指向仓库根的 GPL-3.0 许可证原文。分发桌面二进制时，内嵌字体仍随附它自己的许可和归属说明。[项目许可证](../../LICENSE) · [项目许可说明](../../README-CN.md#许可证) · [字体许可与来源](../../crates/mc-app/assets/fonts/NOTICE.md)

## 安装产物与辅助工具

原生安装器使用锁定的 `cargo-packager 0.11.8`。Linux 打印使用 CUPS 的 `lp`、`lpstat`，OpenPGP 使用 GnuPG 2.4 工具，S/MIME 使用 OpenSSL 3。安装与人工工具检查见 [跨平台安装说明](../manual-verification-rust.md)。正式安装包由各目标平台或兼容环境生成，`BUILD-INFO.json` 记录实际构建机和目标，`INSTALLER-RECEIPT.json` 记录实际包验证。[安装工作流](../../.github/workflows/build.yml)

## 运行检查

```bash
cargo test --workspace --locked
```

Linux 上安装 Node.js 24、`curl` 和 OpenSSL 命令行工具后，可运行真实进程的本机冒烟测试。

```bash
bash scripts/rust-smoke.sh
```

冒烟使用随机回环端口、临时目录和本地 IMAP/SMTP 夹具。`Native installers` 工作流在 PR 和 `main`、`dev` 分支推送时执行下表中的检查。

| 平台 | CI 检查 |
| --- | --- |
| Linux | 格式、Clippy、锁定的全工作区测试和构建、邮件冒烟、独立启动器测试，以及 `cargo-deny 0.22.2` 的 `cargo deny check licenses advisories`。 |
| macOS、Windows | `cargo build --workspace --locked`、`cargo test --locked -p mc-shared` 和 `cargo test --locked --manifest-path packaging/launcher/Cargo.toml`。 |

手动运行和正式仓库的新发布标签执行 Linux 全量检查，生成对应源码和三平台原生安装器，并在各平台从实际安装产物启动服务进行验证。Linux 还使用 Xvfb 验证已安装的桌面窗口。[工作流](../../.github/workflows/build.yml) · [发布流程](../manual-verification-rust.md#发布标签)
