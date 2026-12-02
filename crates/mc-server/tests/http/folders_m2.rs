#[path = "folders_m2/imap.rs"]
mod imap;

use super::*;
use imap::Imap;

fn read_folders(addr: SocketAddr, account: &str) -> Vec<Value> {
    call(
        addr,
        "GET",
        &format!("/api/folders?accountId={account}&details=1"),
        200,
        Value::Null,
    )["items"]
        .as_array()
        .expect("folder list")
        .clone()
}

fn by_path<'a>(folders: &'a [Value], path: &str) -> &'a Value {
    folders
        .iter()
        .find(|folder| folder["path"] == path)
        .expect("real folder")
}

fn seed_move_state(db: &mc_store::db::Db, account: &str, folder: &str) {
    db.transaction(|tx| {
        tx.execute("INSERT INTO messages(id,account_id,folder_id,remote_key,uid,uidvalidity,message_id,subject,
            sent_at,created_at,updated_at) VALUES('folder-fixture-mail',?1,?2,'imap:Projects.Team.Work:41:1',
           '1',41,'<folder@example.test>','Cached message','2026-11-12T00:00:00Z','2026-11-12T00:00:00Z','2026-11-12T00:00:00Z')", [account, folder])?;
        mc_store::repos::sync_cursors::set(tx, account, "Projects.Team.Work", "41:1", "2026-11-12T00:00:00Z")
    }).expect("seed previously synced state");
}

fn endpoint(folder: &Value) -> String {
    format!("/api/folders/{}", fixture_id(&folder["id"]))
}

#[test]
fn m2_folders_lost_reply_reconciles_after_restart_without_replay() {
    let imap = Imap::start();
    let (mut server, addr) = Server::start();
    let account = account(addr, imap.address.port());
    let initial = read_folders(addr, &account);
    let root = by_path(&initial, "Projects");
    let descendant = by_path(&initial, "Projects.Team.Work");
    assert_error(
        addr,
        "PATCH",
        &endpoint(root),
        502,
        "upstream_error",
        r#"{"path":"LostReply"}"#,
    );
    assert_eq!(imap.rename_count.load(Ordering::SeqCst), 1);
    assert!(
        imap.folders
            .lock()
            .expect("remote folders")
            .contains_key("LostReply.Team.Work")
    );
    assert_error(
        addr,
        "PATCH",
        &endpoint(root),
        409,
        "invalid_input",
        r#"{"path":"LostReply"}"#,
    );

    let addr = restart(&mut server);
    let recovered = read_folders(addr, &account);
    assert_eq!(by_path(&recovered, "LostReply")["id"], root["id"]);
    assert_eq!(
        by_path(&recovered, "LostReply.Team.Work")["id"],
        descendant["id"]
    );
    assert!(!recovered.iter().any(|folder| folder["path"] == "Projects"));
    assert_eq!(imap.rename_count.load(Ordering::SeqCst), 1);
}

fn restart(server: &mut Server) -> SocketAddr {
    server.child.kill().expect("stop first process");
    server.child.wait().expect("reap first process");
    let file = server.dir.join("restart-address");
    server.child = Command::new(env!("CARGO_BIN_EXE_mc-server"))
        .env("MC_DATA_DIR", server.dir.join("data"))
        .env("MC_BIND", "127.0.0.1:0")
        .env("MC_ADDR_FILE", &file)
        .env("MAILCOLLECT_TOKEN", TOKEN)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("restart process");
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Ok(value) = std::fs::read_to_string(&file)
            && let Ok(address) = value.parse()
        {
            return address;
        }
        assert!(
            Instant::now() < deadline,
            "restarted process did not listen"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn m2_folders_native_writes_preserve_identity_and_isolate_accounts() {
    let imap = Imap::start();
    let other = Imap::start();
    let (server, addr) = Server::start();
    request(addr, "POST", "/api/folders", &[], "{}").error(
        401,
        "unauthorized",
        "folder writes require authentication",
    );
    let a = account(addr, imap.address.port());
    let b = call(addr, "POST", "/api/accounts", 201, json!({
        "provider":"imap","label":"Other","email":"other@example.test",
        "config":{"host":"127.0.0.1","port":other.address.port().to_string(),"tls":"false","retries":"0"},
        "secret":SECRET,
    }))["account"]["id"].as_str().expect("account").to_owned();
    let initial = read_folders(addr, &a);
    let projects = by_path(&initial, "Projects");
    let team = by_path(&initial, "Projects.Team");
    let work = by_path(&initial, "Projects.Team.Work");
    let archive = by_path(&initial, "ArchiveBox");
    let inbox = by_path(&initial, "INBOX");
    let junk = by_path(&initial, "Junk");
    assert_eq!(work["parentId"], team["id"]);
    assert_eq!(team["parentId"], projects["id"]);
    assert_eq!(junk["searchEnabled"], false);
    let foreign = read_folders(addr, &b);
    assert_ne!(by_path(&foreign, "Projects")["id"], projects["id"]);
    assert_error(
        addr,
        "PATCH",
        &endpoint(projects),
        404,
        "not_found",
        &json!({"parentId":by_path(&foreign,"ArchiveBox")["id"]}).to_string(),
    );
    assert_error(
        addr,
        "PATCH",
        &endpoint(projects),
        409,
        "invalid_input",
        &json!({"parentId":work["id"]}).to_string(),
    );
    assert_error(
        addr,
        "PATCH",
        &endpoint(projects),
        400,
        "invalid_input",
        &json!({"parentId":"unified:inbox"}).to_string(),
    );
    assert_error(addr, "DELETE", &endpoint(inbox), 409, "invalid_input", "");
    assert_error(
        addr,
        "DELETE",
        &endpoint(by_path(&initial, "Busy")),
        409,
        "invalid_input",
        "",
    );
    assert_error(
        addr,
        "DELETE",
        &endpoint(projects),
        409,
        "invalid_input",
        "",
    );
    assert_error(
        addr,
        "PATCH",
        &endpoint(projects),
        502,
        "upstream_error",
        r#"{"path":"Rejected"}"#,
    );
    assert_eq!(
        by_path(&read_folders(addr, &a), "Projects")["id"],
        projects["id"]
    );

    let preferences = format!("{}/preferences", endpoint(team));
    assert_error(addr, "PATCH", &preferences, 400, "invalid_input", "{}");
    assert_error(
        addr,
        "PATCH",
        &preferences,
        400,
        "invalid_input",
        r#"{"threaded":null}"#,
    );
    let prefs = call(
        addr,
        "PATCH",
        &preferences,
        200,
        json!({"favorite":true,"threaded":false,"searchEnabled":false}),
    );
    assert_eq!(prefs["folder"]["favorite"], true);
    let opted = call(
        addr,
        "PATCH",
        &format!("{}/preferences", endpoint(junk)),
        200,
        json!({"searchEnabled":true}),
    );
    assert_eq!(opted["folder"]["searchEnabled"], true);

    let db = mc_store::db::Db::open(server.dir.join("data/mailcollect.sqlite"))
        .expect("inspect actual store");
    seed_move_state(&db, &a, fixture_id(&work["id"]));
    db.transaction(|tx| { tx.execute_batch("CREATE TRIGGER fixture_fail_path BEFORE UPDATE OF path ON folders
        WHEN OLD.path = 'Projects.Team' BEGIN SELECT RAISE(ABORT, 'fixture transaction failure'); END")?; Ok(()) }).expect("inject late subtree error");
    assert_error(
        addr,
        "PATCH",
        &endpoint(projects),
        500,
        "internal",
        &json!({"parentId":archive["id"]}).to_string(),
    );
    assert!(
        imap.folders
            .lock()
            .expect("remote rows")
            .contains_key("ArchiveBox.Projects.Team.Work")
    );
    db.read(|conn| {
        assert_eq!(
            mc_store::repos::folders::by_id(conn, fixture_id(&projects["id"]))?
                .expect("old parent")
                .path,
            "Projects"
        );
        assert_eq!(
            mc_store::repos::folders::by_id(conn, fixture_id(&work["id"]))?
                .expect("old descendant")
                .path,
            "Projects.Team.Work"
        );
        let message =
            mc_store::repos::mail::get(conn, "folder-fixture-mail")?.expect("cached mail");
        assert_eq!(message.uid.as_deref(), Some("1"));
        assert_eq!(
            mc_store::repos::sync_cursors::get(conn, &a, "Projects.Team.Work")?.as_deref(),
            Some("41:1")
        );
        Ok(())
    })
    .expect("subtree rollback");
    assert_eq!(
        by_path(&read_folders(addr, &a), "Projects.Team.Work")["id"],
        work["id"]
    );
    db.transaction(|tx| {
        tx.execute_batch("DROP TRIGGER fixture_fail_path")?;
        Ok(())
    })
    .expect("restore writes");
    let moved = read_folders(addr, &a);
    assert_eq!(
        by_path(&moved, "ArchiveBox.Projects")["parentId"],
        archive["id"]
    );
    db.read(|conn| {
        let message =
            mc_store::repos::mail::get(conn, "folder-fixture-mail")?.expect("cached mail");
        assert_eq!(message.folder_id.as_deref(), Some(fixture_id(&work["id"])));
        assert_eq!(
            message.move_locator(),
            Some(mc_store::repos::mail::MessageLocator::Unresolved)
        );
        assert!(message.uid.is_none());
        assert!(mc_store::repos::sync_cursors::get(conn, &a, "Projects.Team.Work")?.is_none());
        assert!(
            mc_store::repos::sync_cursors::get(conn, &a, "ArchiveBox.Projects.Team.Work")?
                .is_none()
        );
        Ok(())
    })
    .expect("rekeyed mail and cursors");
    let moved_team = by_path(&moved, "ArchiveBox.Projects.Team");
    assert_eq!(moved_team["id"], team["id"]);
    assert_eq!(moved_team["favorite"], true);
    assert_eq!(moved_team["threaded"], false);
    assert_eq!(moved_team["searchEnabled"], false);
    assert_eq!(
        by_path(&moved, "ArchiveBox.Projects.Team.Work")["id"],
        work["id"]
    );
    assert!(
        other
            .folders
            .lock()
            .expect("other rows")
            .contains_key("Projects.Team.Work")
    );

    let restored = call(
        addr,
        "PATCH",
        &endpoint(projects),
        200,
        json!({"parentId":null}),
    );
    assert_eq!(restored["folder"]["path"], "Projects");
    assert!(restored["folder"]["parentId"].is_null());
    assert_eq!(
        by_path(&read_folders(addr, &a), "Projects.Team.Work")["id"],
        work["id"]
    );

    let created = call(
        addr,
        "POST",
        "/api/folders",
        201,
        json!({"accountId":a,"path":"Empty"}),
    );
    let renamed = call(
        addr,
        "PATCH",
        &endpoint(&created["folder"]),
        200,
        json!({"path":"Renamed"}),
    );
    assert_eq!(renamed["folder"]["id"], created["folder"]["id"]);
    assert_eq!(
        call(
            addr,
            "DELETE",
            &endpoint(&renamed["folder"]),
            200,
            Value::Null
        ),
        json!({"ok":true})
    );
    assert!(
        !imap
            .folders
            .lock()
            .expect("remote rows")
            .contains_key("Renamed")
    );
}
