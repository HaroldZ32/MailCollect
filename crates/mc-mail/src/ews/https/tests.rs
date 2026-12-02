use std::time::Duration;

use tokio::time::timeout;

use super::fixture::{
    Auth, FIXTURE_PASSWORD, FOLDER, fixture_acceptor, fixture_source, listener, serve_operation,
};
use crate::errors::MailErrorCode;
use crate::types::{FetchOptions, MailSource};

#[tokio::test]
async fn ntlm_verifies_and_polls_on_one_https_connection_per_operation() {
    let listener = listener().await;
    let source = fixture_source(&listener, Auth::Ntlm, true);
    let server = async {
        for _ in 0..2 {
            serve_operation(&listener, Auth::Ntlm, "GetFolder", r#"<m:Folders><t:Folder><t:FolderId Id="fixture-inbox"/><t:DisplayName>Inbox</t:DisplayName></t:Folder></m:Folders>"#).await;
        }
        serve_operation(&listener, Auth::Ntlm, "FindItem", r#"<m:RootFolder TotalItemsInView="0" IncludesLastItemInRange="true"><t:Items/></m:RootFolder>"#).await;
    };
    let client = async {
        let outcome = source.verify().await.expect("verify over HTTPS");
        assert_eq!(outcome.server.as_deref(), Some("15.2"));
        let folders = source
            .list_folders()
            .await
            .expect("list folders over HTTPS");
        assert_eq!(folders[0].id, FOLDER);
        let delta = source
            .fetch_folder(&folders[0].id, FetchOptions::default())
            .await
            .expect("poll over HTTPS");
        assert!(delta.emails.is_empty());
        assert!(!delta.has_more);
    };
    timeout(Duration::from_secs(6), async {
        tokio::join!(server, client)
    })
    .await
    .expect("fixture completed");
}

#[tokio::test]
async fn basic_verification_uses_https() {
    let listener = listener().await;
    let source = fixture_source(&listener, Auth::Basic, true);
    let ((), outcome) = timeout(Duration::from_secs(5), async {
        tokio::join!(
            serve_operation(&listener, Auth::Basic, "GetFolder", "<m:Folders/>"),
            source.verify()
        )
    })
    .await
    .expect("fixture completed");
    assert!(outcome.is_ok());
}

#[tokio::test]
async fn ntlm_stops_when_exchange_closes_the_challenge_connection() {
    let listener = listener().await;
    let source = fixture_source(&listener, Auth::CloseAfterChallenge, true);
    let ((), outcome) = timeout(Duration::from_secs(5), async {
        tokio::join!(
            serve_operation(&listener, Auth::CloseAfterChallenge, "GetFolder", ""),
            source.verify()
        )
    })
    .await
    .expect("fixture completed");
    let error = outcome.expect_err("connection closed during NTLM exchange");
    assert_eq!(error.code(), MailErrorCode::Network);
    assert!(!error.message().contains(FIXTURE_PASSWORD));
    assert!(
        timeout(Duration::from_millis(50), listener.accept())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn untrusted_tls_certificate_rejects_the_connection_before_http() {
    let listener = listener().await;
    let source = fixture_source(&listener, Auth::Basic, false);
    let server = async {
        let (socket, _) = listener.accept().await.expect("loopback connection");
        assert!(fixture_acceptor().accept(socket).await.is_err());
    };
    let ((), outcome) = timeout(Duration::from_secs(5), async {
        tokio::join!(server, source.verify())
    })
    .await
    .expect("fixture completed");
    let error = outcome.expect_err("untrusted certificate");
    assert_eq!(error.code(), MailErrorCode::Network);
    assert!(!error.message().contains(FIXTURE_PASSWORD));
}
