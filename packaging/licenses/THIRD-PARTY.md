# MailCollect third-party notices

The native installer is distributed under GPLv3. The installer workflow publishes the matching source snapshot as `MailCollect-source-<revision>` alongside the three platform packages. See `docs/rust/BUILD.md` in that snapshot for rebuilding with Rust 1.99.0 and the locked dependency graph. The public source contains the selected upstream copies, original copyright and licenses, patches, and the installer and build tools.

| Component | Provenance and license |
|---|---|
| Noto Sans CJK SC | Embedded font under SIL Open Font License 1.1. See the accompanying Noto notice and OFL text. |
| async-imap | Open upstream source at `d1f2606421c9211f992c1c565a32d8f770476aeb`, shipped under MIT or Apache-2.0. The source snapshot documents the `INTERNALDATE` boundary and source archive hash. |
| Cosmic Text and iced_winit | Crates `cosmic-text 0.15.0` and `iced_winit 0.14.1`, carrying the upstream fontdb and Wayland renderer backports described in `vendor/font-migration/README.md`. Their published MIT and Apache notices are included as applicable. |
| Sequoia OpenPGP 2.5.1 and buffered-reader 1.4.1 | These specific public source copies use GPLv3 under the grant in §3 of their upstream LGPL v2 licenses. Both texts and upstream attribution accompany the software. See `vendor/openpgp/README.md` for the scope of the election, source archive checksums and details for obtaining corresponding source. |
| OpenSSL 3.6.3 | Statically built through `openssl 0.10.82`, `openssl-sys 0.9.118`, and `openssl-src 300.6.1+3.6.3`. The pinned crates.io source archive has SHA-256 `46eb8fb9fb3b61ce1c0f8a026c4c1a0714d3a9e138e7fbde78753ce2babc3846`. Its Apache 2.0 license and notices are reproduced in `OpenSSL-3.6.3.txt`. |

Other Rust dependencies and exact crate source checksums are identified in `Cargo.lock`. Their upstream source and license materials are available from the registries recorded there.
