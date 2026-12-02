# MailCollect

English · [简体中文](README-CN.md)

MailCollect is a local, single-user desktop email workspace for Windows, macOS and Linux. Read and send mail, identify requests addressed to you, and schedule confirmed tasks on a timeline and Gantt chart. The desktop is built with Rust and iced, and the current interface uses Simplified Chinese labels.

## Install

Download the installer for your machine and `SHA256SUMS` from the same v0.3.0 release. [GitHub Releases](https://github.com/HaroldZ32/MailCollect/releases)

| Platform | Asset | Install |
| --- | --- | --- |
| Linux x86-64, Debian package | `mailcollect_0.3.0_amd64.deb` | Run `sudo apt install ./mailcollect_0.3.0_amd64.deb` in the download directory, then open MailCollect from the application menu. |
| Windows x64 | `mailcollect_0.3.0_x64-setup.exe` | Run the NSIS installer and open the MailCollect shortcut. The installer installs for the current user. |
| macOS Apple Silicon | `MailCollect_0.3.0_aarch64.dmg` | Open the disk image, drag MailCollect to Applications and open it there. |

Verify the download before opening it. Use the following command in the download directory and compare the digest with the entry for your exact filename in `SHA256SUMS`.

```sh
# Linux
sha256sum mailcollect_0.3.0_amd64.deb
# macOS
shasum -a 256 MailCollect_0.3.0_aarch64.dmg
```

```powershell
# Windows
Get-FileHash -Algorithm SHA256 .\mailcollect_0.3.0_x64-setup.exe
```

The release workflow produces unsigned installers. The macOS build is also unnotarized. After verifying the DMG checksum and confirming that you trust the download, try opening MailCollect from Applications. If macOS blocks it because it cannot verify the developer, use **System Settings → Privacy & Security → Open Anyway** and confirm when prompted, only if your device policy permits. If your device requires approved installers, follow your organization's administrator process. [Apple's first-open instructions](https://support.apple.com/en-us/102445)

The same release provides `mailcollect-source.tar.gz` for the tagged source and includes its digest in `SHA256SUMS`. [Build and packaging](docs/rust/BUILD.md) · [Platform checks](docs/manual-verification-rust.md)

## First run

1. Open the installed MailCollect launcher. In **个人档案** (Profile), enter your display name, email addresses, name variants and IANA time zone. The task extractor uses these details to identify requests addressed to you and resolve relative dates.
2. In **邮箱账号** (Mail accounts), add an account with your provider's connection settings. Use IMAP or POP3 for incoming mail, with SMTP configured separately for sending. Use Microsoft Graph device-code sign-in for Outlook.com and Exchange Online, or EWS for supported on-premises Exchange servers.
3. Open **收件箱** (Inbox) once the account has synced. To extract tasks, configure **LLM 供应商** (LLM provider), then review the extracted items in **待办** (Tasks) and schedule dated tasks in **时间线** (Timeline). [User guide](docs/USER_GUIDE.md)

## Features

- Multiple accounts, folders and threads, drafts and an outbox, contacts, and local search. Remote search is available for IMAP and Graph, with a labeled fallback to local results.
- Mail classification rules, broadcast reminders, task review and Gantt scheduling. The separate local calendar handles events, calendar tasks, ICS and mail invitations.
- OpenPGP and S/MIME, PDF preview and export, themes, and capability-controlled WebAssembly extensions. Import or export EML, mbox, vCard and ICS, or back up profile data to a ZIP. [User guide](docs/USER_GUIDE.md) · [Architecture](docs/ARCHITECTURE.md)

## Permissions and privacy

The installed launcher starts an authenticated loopback service and the desktop. Mail and attachments are stored locally. Account and model credentials and imported private keys are encrypted at rest, while the OS account controls access to the data directory. Remote images are blocked by default. Mail providers receive the traffic required for configured account operations. If you configure model-based extraction, eligible messages can send cleaned text, addressing fields and profile details to the model endpoint you choose. Extensions start disabled and require explicit grants. [Privacy and recovery](docs/USER_GUIDE.md#privacy-and-recovery) · [Extension permissions](docs/rust/EXTENSION_API.md)

## Source and contributions

Build from the tagged source archive or a repository checkout with the pinned Rust toolchain. Use `cargo build --workspace --locked` from the project root. The build guide lists platform prerequisites and test commands. Follow the repository instructions when contributing and include the checks you ran. The Git history also preserves the earlier Electron/TypeScript implementation for reference. [Source repository](https://github.com/HaroldZ32/MailCollect) · [Build and checks](docs/rust/BUILD.md#运行检查) · [Contributor instructions](AGENT.md) · [Issues](https://github.com/HaroldZ32/MailCollect/issues)

## License

MailCollect is licensed under GPL-3.0. Binary distributions carry the applicable license notices, including the OFL for the embedded Noto Sans CJK font. [GPL-3.0](LICENSE) · [Font notice](crates/mc-app/assets/fonts/NOTICE.md) · [Third-party notices](packaging/licenses/THIRD-PARTY.md)
