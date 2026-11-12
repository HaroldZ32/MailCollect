//! `mc-app` — the iced desktop client.
//!
//! The module tree and dependencies are frozen here; UI lanes fill the modules
//! without touching this entry point.

mod app;
mod components;
mod extensions;
mod fonts;
mod keymap;
mod net;
mod notifications;
mod pages;
mod print;
mod theme;
mod themes;

fn main() {
    eprintln!("mc-app: iced shell not implemented yet (foundation stub)");
}
