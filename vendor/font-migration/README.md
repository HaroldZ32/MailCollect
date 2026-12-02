# Font backend compatibility patches

The workspace pins two local copies of published crates. Runtime Rust source is unchanged from the named crates.io archives. Local manifest changes only select tested maintained font dependencies and keep the frozen iced public API.

| Crate | Published archive SHA-256 | Upstream source revision | Local manifest change |
| --- | --- | --- | --- |
| `cosmic-text 0.15.0` | `173852283a9a57a3cbe365d86e74dc428a09c50421477d5ad6fe9d9509e37737` | `c82ee1c5b5b8032e91eaff1cb34294b538727a7d` | Use exact published `fontdb 0.24.0`. Cosmic Text already uses Harfrust and Skrifa. |
| `iced_winit 0.14.1` | `7589888c8e951899cc688247a69933bb7a0511f0b4b2e122ac3fcd5dacb37f72` | `38237dd294da3256c2ac4d3f8288fc73956c91e0` | Use winit's existing `wayland-csd-adwaita-crossfont` feature for client-side Wayland decorations. X11, Wayland, clipboard and native window support remain enabled as before. |

`fontdb 0.24.0` no longer depends on the standalone `ttf-parser` crate. It uses its upstream-maintained minimal metadata subset. This compatibility update follows the same dependency step that Cosmic Text made upstream. [Fontdb release](https://github.com/RazrFalcon/fontdb/tree/v0.24.0) · [Upstream Cosmic Text change](https://github.com/pop-os/cosmic-text/commit/928b23cb585f201de9d5d4f6fe81bbe28d072c38)

winit's crossfont feature renders Wayland window titles through system FreeType and Fontconfig. The locked desktop uses the same packages on both native Linux display paths, so the binary links those libraries even at X11 runtime. Windows and macOS do not resolve this Linux path. [winit features](https://docs.rs/crate/winit/0.30.13/features) · [System build prerequisites](../../docs/rust/BUILD.md)

Cosmic Text retains its upstream MIT and Apache licenses. The extracted official package includes test fonts and their colocated Inter, Fira Mono, and Noto notices. Iced's published `iced_winit` archive identifies MIT in Cargo metadata and omits the repository-level notice. The matching MIT text from the source revision is preserved here. [Iced source notice](https://github.com/iced-rs/iced/blob/38237dd294da3256c2ac4d3f8288fc73956c91e0/LICENSE)
