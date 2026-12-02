use super::*;
use mc_shared::extensions::{CommandInput, CommandResult};

fn package() -> Manifest {
    crate::manifest(br#"{"apiVersion":1,"id":"test.fixture","name":"Fixture","version":"1.0.0","permissions":["ui.command"],"commands":[{"id":"inspect","label":"Inspect","placement":"toolbar"}],"columns":[],"transforms":[]}"#).expect("fixture manifest")
}

fn guest(body: &str) -> Vec<u8> {
    let json = r#"{\"ok\":true,\"value\":{\"notice\":\"Local fixture ready\"}}"#;
    let output_len = json.replace("\\\"", "\"").len();
    let packed = (256_u64 << 32) | u64::try_from(output_len).expect("length");
    wat::parse_str(format!(
        r#"(module
      (memory (export "memory") 1)
      (data (i32.const 256) "{json}")
      (func (export "mc_alloc") (param i32) (result i32) i32.const 1024)
      (func (export "mc_command") (param i32 i32) (result i64)
        {body} i64.const {packed}))"#
    ))
    .expect("benign fixture")
}

#[tokio::test]
async fn finite_work_is_bounded_and_a_trap_leaves_the_next_call_usable() {
    let host = Host::new().expect("runtime");
    let finite = host
        .compile(guest("i32.const 12 i32.const 18 i32.mul drop"), package())
        .await
        .expect("module");
    let ordinary_trap = host
        .compile(guest("unreachable"), package())
        .await
        .expect("trap fixture");
    let limit = || Instant::now() + Duration::from_secs(1);
    let low = Budget {
        fuel: 1,
        duration: Duration::from_millis(100),
    };
    assert_eq!(
        host.invoke_with::<_, CommandResult>(
            finite.clone(),
            Capability::Command,
            "inspect",
            CommandInput {},
            limit(),
            low
        )
        .await,
        Err(Error::Execution)
    );
    assert_eq!(
        host.invoke::<_, CommandResult>(
            ordinary_trap,
            Capability::Command,
            "inspect",
            CommandInput {},
            limit()
        )
        .await,
        Err(Error::Execution)
    );
    let result: CommandResult = host
        .invoke(
            finite,
            Capability::Command,
            "inspect",
            CommandInput {},
            limit(),
        )
        .await
        .expect("normal result");
    assert_eq!(result.notice.as_deref(), Some("Local fixture ready"));
}

#[tokio::test]
async fn abi_validation_rejects_packages_with_a_regular_import() {
    let host = Host::new().expect("runtime");
    let imported = wat::parse_str(
        r#"(module
        (import "fixture" "annotation" (func))
        (memory (export "memory") 1)
        (func (export "mc_alloc") (param i32) (result i32) i32.const 16)
        (func (export "mc_command") (param i32 i32) (result i64) i64.const 0))"#,
    )
    .expect("fixture");
    assert!(matches!(
        host.compile(imported, package()).await,
        Err(Error::InvalidPackage)
    ));
}
