# AGENT.md

Operating instructions for any AI agent working in this repository.

## 1. Read first

- `docs/rust/BUILD.md` contains supported toolchains and build commands.
- `docs/rust/API_CONTRACT.md`, `docs/rust/M2_WIRE_ADDITIONS.md`, and `docs/rust/M3_API.md` define current HTTP/SSE and compatibility requirements.
- `docs/rust/THEMES.md` and `docs/rust/EXTENSION_API.md` define the respective public formats.
- Use the independent acceptance evidence and current task contract for scope. Report conflicts between tests and the contract.

## 2. Plan before acting

- State the goal in one sentence, then list the steps you will take.
- Keep a todo list for any task with two or more steps, and update it as steps finish.
- Surface open questions and assumptions before making a large change.

## 3. Small diffs

- Make the smallest change that satisfies the request; no drive-by refactors and no
  reformatting of code you did not need to touch.
- Match the style, naming and structure already in the tree.
- One lane per directory. Never edit another lane's files; report the finding instead.

## 4. Commands

Run from the repository root. Rustup selects the official Rust version pinned in `rust-toolchain.toml`.

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
cargo build --workspace --locked
bash scripts/rust-smoke.sh
cargo deny check licenses advisories
```

See `docs/manual-verification-rust.md` for the official packaging and manual platform checks. For private Linux native evidence, use a dedicated Xvfb session and local synthetic accounts. On parallel lanes use separate Cargo caches as needed and point `CARGO_TARGET_DIR` and `CARGO_BUILD_BUILD_DIR` to the same lane-owned directory. Keep official M2 inputs and old `.data/` untouched during M3 upgrade tests.

## 5. Verification

- Re-run the checks that cover your change and quote the observed output.
- Never edit a test or a gate to make a change pass; fix the cause or report the defect.
- A change written by one agent is verified by a DIFFERENT agent from the frozen
  contract, never from the author's reasoning.

## 6. Git discipline

Remote: <https://github.com/HaroldZ32/MailCollect> · identity `HaroldZ32
<zyn779735281@hotmail.com>` (set repo-locally, not globally).

Classic git-flow branch model:

| 分支 | 从哪来 | 合到哪 | 用途 |
|---|---|---|---|
| `main` | — | — | 每个提交都可发布；只接受 `release/*` 与 `hotfix/*` 的合并，并打 `vX.Y.Z` 标签 |
| `dev` | `main` | — | 日常集成分支，功能在这里汇合 |
| `feature/<slug>` | `dev` | `dev` | 单个功能；合完即删 |
| `release/<version>` | `dev` | `main`（打标签）+ 回流 `dev` | 只允许修 bug，不加功能；合完即删 |
| `hotfix/<slug>` | `main` | `main`（打标签）+ 回流 `dev` | 线上紧急修复 |

- 绝不直接往 `main` 提交；开发默认停在 `dev`。
- 提交信息用 `<type>(<scope>): <summary>`，正文写清证据与被验证的边界。
- 开 PR 时描述：改了什么、证据、跑过的检查、还没验证的部分。
- 一个工作树只能有一个写入者；已推送的历史永不重写。

## 7. Architecture invariants

- `mc-app` is the iced desktop client. It uses authenticated HTTP/SSE on loopback to talk to `mc-server`.
- `mc-server` owns the mail adapters, rules, task extraction, storage and extension runtime. Shared DTOs live in `mc-shared`.
- Rust SQLite uses the embedded migrations in `mc-store`. Preserve published migrations and append new migrations in order.
- Credentials are encrypted at rest. Secrets must never appear in logs, API responses or error messages.
- Writes to business entities append to `change_log` inside the same transaction. SSE announces committed changes.

## 8. Security

- Never commit or echo secrets, tokens or credentials.
- Keep generated logs and evidence free of secret material.
