use serde_json::{Value, json};

use crate::app::test_support::{TEST_TOKEN, TestServer, state};
use mc_shared::events::ServerEvent;

const VALID: &str = r##"{"schemaVersion":1,"id":"letter-paper","name":"  Letter Paper ","tokens":{"colors":{"accent":"#234567AA"},"fonts":{"ui":"systemMono","baseSize":18},"radii":{"card":2}}}"##;

async fn call(
    server: &TestServer,
    method: &str,
    path: &str,
    body: Option<&str>,
    status: u16,
) -> Value {
    let response = server.call(method, path, Some(TEST_TOKEN), body).await;
    assert_eq!(
        response.status, status,
        "{method} {path}: {}",
        response.body
    );
    response.json()
}

#[tokio::test]
async fn valid_selection_and_deletion_preserve_legacy_settings_semantics() {
    let server = TestServer::start().await;
    let initial = call(&server, "GET", "/api/themes", None, 200).await;
    assert_eq!(
        initial,
        json!({"activeId":"default","items":[{"id":"default","name":"内建默认","builtIn":true}]})
    );
    let built_in = call(&server, "GET", "/api/themes/default", None, 200).await;
    assert_eq!(built_in["theme"]["manifest"]["tokens"]["radii"]["card"], 20);
    assert_eq!(
        built_in["theme"]["manifest"]["tokens"]["colors"]["bgTop"],
        "#EEF5FD"
    );
    let result = call(
        &server,
        "PUT",
        "/api/settings",
        Some(r#"{"themeId":"foreign-theme"}"#),
        200,
    )
    .await;
    assert_eq!(result["settings"]["themeId"], "foreign-theme");
    assert_eq!(
        call(&server, "GET", "/api/themes", None, 200).await["activeId"],
        "default"
    );
    assert_eq!(
        call(
            &server,
            "PUT",
            "/api/themes/active",
            Some(r#"{"themeId":"foreign-theme"}"#),
            404
        )
        .await["error"]["code"],
        "not_found"
    );
    assert_eq!(
        call(&server, "GET", "/api/settings", None, 200).await["settings"]["themeId"],
        "foreign-theme"
    );
    let installed = call(&server, "POST", "/api/themes", Some(VALID), 201).await;
    assert_eq!(installed["theme"]["manifest"]["name"], "Letter Paper");
    assert_eq!(
        call(&server, "GET", "/api/themes", None, 200).await["activeId"],
        "default"
    );
    assert_eq!(
        call(&server, "POST", "/api/themes", Some(VALID), 409).await["error"]["code"],
        "invalid_input"
    );
    let pick = Some(r#"{"themeId":"letter-paper"}"#);
    assert_eq!(
        call(&server, "PUT", "/api/themes/active", pick, 200).await,
        json!({"activeId":"letter-paper"})
    );
    let before = call(&server, "GET", "/api/sync/changes?since=0", None, 200).await;
    assert_eq!(
        call(&server, "PUT", "/api/themes/active", pick, 200).await,
        json!({"activeId":"letter-paper"})
    );
    assert_eq!(
        call(&server, "GET", "/api/sync/changes?since=0", None, 200).await,
        before
    );
    assert_eq!(
        call(&server, "GET", "/api/settings", None, 200).await["settings"]["themeId"],
        "letter-paper"
    );
    assert_eq!(
        call(&server, "DELETE", "/api/themes/default", None, 409).await["error"]["code"],
        "invalid_input"
    );
    assert_eq!(
        call(&server, "DELETE", "/api/themes/letter-paper", None, 200).await,
        json!({"ok":true,"activeId":"default"})
    );
    assert_eq!(
        call(&server, "GET", "/api/settings", None, 200).await["settings"]["themeId"],
        "default"
    );
}

#[tokio::test]
async fn invalid_raw_manifests_never_change_catalog_settings_or_log() {
    let server = TestServer::start().await;
    let manifest = |overrides: &str| {
        format!(r#"{{"schemaVersion":1,"id":"safe","name":"Safe","tokens":{overrides}}}"#)
    };
    let old = call(&server, "GET", "/api/themes", None, 200).await;
    let before = call(&server, "GET", "/api/sync/changes?since=0", None, 200).await;
    for invalid in [
        manifest(r#"{"fonts":{"ui":"https://example.invalid/font"}}"#),
        manifest(r#"{"fonts":{"baseSize":10}}"#),
        manifest(r#"{"radii":{"tag":33}}"#),
        manifest(r#"{"radii":{"card":2,"card":3}}"#),
        manifest(r#"{"radii":{"card":null}}"#),
        manifest(r##"{"colors":{"accent":"#FFFF"}}"##),
        manifest(r##"{"colors":{"accent":"#888888"},"script":"anything"}"##),
        manifest("{}"),
        VALID.replace("letter-paper", "default"),
        VALID.replace("\"schemaVersion\":1", "\"schemaVersion\":2"),
        format!("{VALID}{}", " ".repeat(32_768)),
    ] {
        assert_eq!(
            call(&server, "POST", "/api/themes", Some(&invalid), 400).await["error"]["code"],
            "invalid_input"
        );
    }
    assert_eq!(call(&server, "GET", "/api/themes", None, 200).await, old);
    assert_eq!(
        call(&server, "GET", "/api/sync/changes?since=0", None, 200).await,
        before
    );
}

#[tokio::test]
async fn event_is_tied_to_the_committed_catalog_and_effective_selection() {
    let state = state();
    let mut events = state.events.subscribe();
    let server = TestServer::start_with_state(state.clone()).await;
    let selected = |id: &str| ServerEvent::ThemesChanged {
        active_id: id.into(),
    };
    let legacy = "/api/settings";
    let themes = "/api/themes";
    let active = "/api/themes/active";
    for id in ["foreign-one", "foreign-two", "default"] {
        let patch = json!({"themeId": id}).to_string();
        assert_eq!(
            call(&server, "PUT", legacy, Some(&patch), 200).await["settings"]["themeId"],
            id
        );
        assert!(events.try_recv().is_err());
    }
    call(&server, "POST", themes, Some(VALID), 201).await;
    assert_eq!(
        events.try_recv().expect("catalog event").event(),
        &selected("default")
    );
    let custom = r#"{"themeId":"letter-paper"}"#;
    call(&server, "PUT", legacy, Some(custom), 200).await;
    assert_eq!(
        events.try_recv().expect("selection event").event(),
        &selected("letter-paper")
    );
    call(&server, "PUT", active, Some(custom), 200).await;
    assert!(events.try_recv().is_err());

    state.db.transaction(|tx| {
        tx.execute_batch("CREATE TRIGGER prevent_theme_reset BEFORE UPDATE ON settings WHEN NEW.key = 'themeId' BEGIN SELECT RAISE(ABORT, 'theme reset failed'); END;")?;
        Ok(())
    }).expect("temporary rollback trigger");
    let before = call(&server, "GET", "/api/sync/changes?since=0", None, 200).await;
    call(&server, "DELETE", "/api/themes/letter-paper", None, 500).await;
    assert_eq!(
        call(&server, "GET", "/api/sync/changes?since=0", None, 200).await,
        before
    );
    assert_eq!(
        call(&server, "GET", themes, None, 200).await["activeId"],
        "letter-paper"
    );
    assert!(events.try_recv().is_err());
    state
        .db
        .transaction(|tx| {
            tx.execute_batch("DROP TRIGGER prevent_theme_reset")?;
            Ok(())
        })
        .expect("remove rollback trigger");
    call(&server, "DELETE", "/api/themes/letter-paper", None, 200).await;
    assert_eq!(
        events.try_recv().expect("deletion event").event(),
        &selected("default")
    );
    assert!(events.try_recv().is_err());
}

#[tokio::test]
async fn import_never_activates_and_reserved_route_still_resolves_valid_manifest_id() {
    let state = state();
    let mut events = state.events.subscribe();
    let server = TestServer::start_with_state(state).await;
    let selected = r#"{"themeId":"active"}"#;
    call(&server, "PUT", "/api/settings", Some(selected), 200).await;
    assert!(events.try_recv().is_err());
    let manifest = VALID.replace("letter-paper", "active");
    call(&server, "POST", "/api/themes", Some(&manifest), 201).await;
    assert_eq!(
        events.try_recv().expect("only catalog changed").event(),
        &ServerEvent::ThemesChanged {
            active_id: "default".into()
        }
    );
    assert_eq!(
        call(&server, "GET", "/api/themes", None, 200).await["activeId"],
        "default"
    );
    assert_eq!(
        call(&server, "GET", "/api/settings", None, 200).await["settings"]["themeId"],
        "active"
    );
    assert_eq!(
        call(&server, "GET", "/api/themes/active", None, 200).await["theme"]["manifest"]["id"],
        "active"
    );
    assert_eq!(
        call(&server, "PUT", "/api/themes/active", Some(selected), 200).await["activeId"],
        "active"
    );
    call(&server, "DELETE", "/api/themes/active", None, 200).await;
    assert_eq!(
        call(&server, "GET", "/api/themes/active", None, 404).await["error"]["code"],
        "not_found"
    );
}
