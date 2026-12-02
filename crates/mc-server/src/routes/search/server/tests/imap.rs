use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use mc_mail::{account::MailAccount, imap::ImapSource, types::MailProvider as AdapterProvider};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
};

use super::*;

#[derive(Default)]
struct Fixture {
    fail_other: AtomicBool,
    searches: AtomicUsize,
    accept_charset: AtomicBool,
}

async fn session(stream: TcpStream, fixture: Arc<Fixture>) -> std::io::Result<()> {
    let mut stream = BufReader::new(stream);
    stream
        .get_mut()
        .write_all(b"* OK synthetic IMAP\r\n")
        .await?;
    let mut mailbox = String::new();
    let mut line = String::new();
    loop {
        line.clear();
        if stream.read_line(&mut line).await? == 0 {
            return Ok(());
        }
        let mut words = line.split_whitespace();
        let tag = words.next().expect("IMAP tag");
        let verb = words.next().expect("IMAP verb");
        let (prefix, status) = match verb {
            "LOGIN" => ("", "OK"),
            "EXAMINE" => {
                mailbox = words.next().expect("mailbox").trim_matches('"').to_owned();
                assert_ne!(mailbox, "Junk");
                ("* 2 EXISTS\r\n* OK [UIDVALIDITY 41] stable\r\n", "OK")
            }
            "UID" => {
                assert_eq!(words.next(), Some("SEARCH"));
                assert!(
                    line.contains("CHARSET UTF-8 TEXT {6}")
                        || (line.contains("OR SUBJECT")
                            && line.contains("OR FROM")
                            && line.contains("BODY"))
                );
                fixture.searches.fetch_add(1, Ordering::SeqCst);
                if line.contains("CHARSET UTF-8") {
                    if fixture.accept_charset.load(Ordering::SeqCst) {
                        let tag = tag.to_owned();
                        stream.get_mut().write_all(b"+ send text\r\n").await?;
                        let mut literal = String::new();
                        stream.read_line(&mut literal).await?;
                        assert_eq!(literal, "项目\r\n");
                        stream
                            .get_mut()
                            .write_all(format!("* SEARCH 1\r\n{tag} OK fixture\r\n").as_bytes())
                            .await?;
                        continue;
                    }
                    ("", "NO [BADCHARSET (US-ASCII)]")
                } else if mailbox == "Other" && fixture.fail_other.load(Ordering::SeqCst) {
                    ("", "NO")
                } else if mailbox == "Other" {
                    ("* SEARCH 1 1 2\r\n", "OK")
                } else {
                    assert_eq!(mailbox, "INBOX");
                    ("* SEARCH 1\r\n", "OK")
                }
            }
            "LOGOUT" => {
                let response = format!("* BYE fixture done\r\n{tag} OK logout\r\n");
                stream.get_mut().write_all(response.as_bytes()).await?;
                return Ok(());
            }
            _ => panic!("unexpected fixture operation"),
        };
        stream
            .get_mut()
            .write_all(format!("{prefix}{tag} {status} fixture\r\n").as_bytes())
            .await?;
    }
}

#[tokio::test]
async fn server_search_imap_spans_folders_and_restarts_on_scope_change() {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("fixture socket");
    let port = listener.local_addr().expect("fixture address").port();
    let fixture = Arc::new(Fixture::default());
    let io = Arc::clone(&fixture);
    let task = tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            session(socket, Arc::clone(&io))
                .await
                .expect("IMAP dialogue");
        }
    });
    let state = state();
    seed(&state, MailProvider::Imap);
    let account = MailAccount::new(
        ACCOUNT,
        AdapterProvider::Imap,
        "reader@example.test",
        [
            ("host".to_owned(), "127.0.0.1".to_owned()),
            ("port".to_owned(), port.to_string()),
            ("tls".to_owned(), "false".to_owned()),
            ("retries".to_owned(), "0".to_owned()),
        ]
        .into(),
        "synthetic-password",
    );
    state.services.install_mail_source(
        ACCOUNT,
        Arc::new(ImapSource::new(account).expect("native IMAP")),
    );
    let server = TestServer::start_with_state(state.clone()).await;
    let first = page(&server, &query("&limit=1")).await;
    assert_eq!(first["source"], "server", "{first}");
    assert_eq!(first.get("fallback"), Some(&Value::Null));
    assert_eq!(ids(&first), ["two"]);
    assert_eq!(
        first["facets"]["folders"].as_array().expect("facets").len(),
        2
    );
    assert_eq!(first["facets"]["people"][0]["count"], 2);
    assert_eq!(fixture.searches.load(Ordering::SeqCst), 2);
    let cursor = first["nextCursor"].as_str().expect("cursor");

    state
        .db
        .transaction(|tx| {
            tx.execute(
                "UPDATE messages SET sent_at='2030-01-01T00:00:00Z' WHERE id='one'",
                [],
            )?;
            Ok(())
        })
        .expect("change local sort key");
    let next = page(&server, &query(&format!("&limit=1&cursor={cursor}"))).await;
    assert_eq!(ids(&next), ["one"]);
    assert!(
        next["items"][0]["sentAt"]
            .as_str()
            .expect("time")
            .starts_with("2026")
    );
    assert_eq!(first["facets"], next["facets"]);
    assert_eq!(fixture.searches.load(Ordering::SeqCst), 2);
    let scoped = page(&server, &query(&format!("&folderId={F2}&cursor={cursor}"))).await;
    assert_eq!(ids(&scoped), ["two"]);
    assert_eq!(scoped["source"], "server");

    fixture.fail_other.store(true, Ordering::SeqCst);
    let fallback = page(&server, &query("&person=sender@example.test")).await;
    assert_eq!(fallback["source"], "local");
    assert_eq!(fallback["fallback"], "unavailable");
    assert_eq!(ids(&fallback), ["one", "two"]);
    let unsupported = page(
        &server,
        &format!(
            "/api/search?source=server&accountId={ACCOUNT}&q=%E9%A1%B9%E7%9B%AE&folderId={F1}"
        ),
    )
    .await;
    assert_eq!(unsupported["fallback"], "unsupported");
    assert_eq!(ids(&unsupported), ["one"]);
    fixture.accept_charset.store(true, Ordering::SeqCst);
    let accepted = page(
        &server,
        &format!(
            "/api/search?source=server&accountId={ACCOUNT}&q=%E9%A1%B9%E7%9B%AE&folderId={F1}"
        ),
    )
    .await;
    assert_eq!(accepted["source"], "server");
    assert_eq!(ids(&accepted), ["one"]);
    let before = fixture.searches.load(Ordering::SeqCst);
    let junk = page(&server, &query("&folderId=search-fixture-junk")).await;
    assert_eq!(junk["fallback"], "unsupported");
    assert_eq!(fixture.searches.load(Ordering::SeqCst), before);
    task.abort();
}
