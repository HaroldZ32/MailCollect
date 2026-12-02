use std::env;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo:rerun-if-changed=mailcollect.rc");
    println!("cargo:rerun-if-changed=../icons/mailcollect.ico");
    if env::var("CARGO_CFG_TARGET_OS")?.as_str() == "windows" {
        embed_resource::compile("mailcollect.rc", embed_resource::NONE).manifest_required()?;
    }
    Ok(())
}
