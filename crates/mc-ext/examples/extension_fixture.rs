//! Generates a deterministic, import-free fixture for real HTTP and iced checks.

use std::{error::Error, fs, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let path = PathBuf::from(
        std::env::args_os()
            .nth(1)
            .ok_or("fixture output directory required")?,
    );
    let results = [
        (
            "mc_command",
            256_u64,
            r#"{"ok":true,"value":{"notice":"Fixture command completed"}}"#,
        ),
        (
            "mc_column",
            512,
            r#"{"ok":true,"value":{"text":"Fixture column value"}}"#,
        ),
        (
            "mc_compose",
            768,
            r#"{"ok":true,"value":{"subject":"Fixture transformed","bodyText":"Fixture preview body","bodyHtml":null}}"#,
        ),
    ];
    let mut module = String::from(
        r#"(module (memory (export "memory") 1)
        (func (export "mc_alloc") (param i32) (result i32) i32.const 2048)"#,
    );
    for (name, offset, json) in results {
        let escaped = json.replace('"', "\\\"");
        let packed = (offset << 32) | u64::try_from(json.len())?;
        use std::fmt::Write as _;
        write!(
            module,
            r#"(data (i32.const {offset}) "{escaped}")
             (func (export "{name}") (param i32 i32) (result i64) i64.const {packed})"#
        )?;
    }
    module.push(')');
    fs::write(path.join("module.wasm"), wat::parse_str(module)?)?;
    fs::write(
        path.join("manifest.json"),
        br#"{
      "apiVersion":1,"id":"example.fixture","name":"Fixture extension","version":"1.0.0",
      "permissions":["ui.command","mail.column","compose.transform"],
      "commands":[{"id":"inspect","label":"Fixture command","placement":"toolbar"}],
      "columns":[{"id":"metadata","label":"Fixture column"}],
      "transforms":[{"id":"normalize","label":"Fixture transform"}]
    }"#,
    )?;
    Ok(())
}
