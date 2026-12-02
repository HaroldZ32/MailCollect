use std::collections::BTreeMap;
use std::convert::Infallible;
use std::error::Error as _;
use std::sync::atomic::{AtomicUsize, Ordering};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use hyper::body::Incoming;
use hyper::header::WWW_AUTHENTICATE;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper::{Response, StatusCode};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::{RootCertStore, ServerConfig};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

use super::*;
use crate::account::MailAccount;
use crate::ews::EwsSource;
use crate::ntlm::{NTLM_FLAGS, NTLM_SIGNATURE};
use crate::types::MailProvider;

const PATH: &str = "/EWS/Exchange.asmx?fixture=1";
const CA: &[u8] = include_bytes!("../../pop3/fixtures/tls/ca.pem");
const CERT: &[u8] = include_bytes!("../../pop3/fixtures/tls/server.pem");
const KEY: &[u8] = include_bytes!("../../pop3/fixtures/tls/server-key.pem");
pub(super) const FIXTURE_PASSWORD: &str = "synthetic-passphrase";
pub(super) const FOLDER: &str = "fixture-inbox";

#[derive(Clone, Copy)]
pub(super) enum Auth {
    Basic,
    Ntlm,
    CloseAfterChallenge,
}

pub(super) fn fixture_source(listener: &TcpListener, auth: Auth, trust_fixture: bool) -> EwsSource {
    let mut roots = RootCertStore::empty();
    if trust_fixture {
        roots
            .add(CertificateDer::from_pem_slice(CA).expect("fixture CA"))
            .expect("add fixture root");
    }
    let tls = ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("TLS versions")
    .with_root_certificates(roots)
    .with_no_client_auth();
    let options = BTreeMap::from([
        (
            "ewsUrl".to_owned(),
            format!(
                "https://{}{PATH}",
                listener.local_addr().expect("fixture address")
            ),
        ),
        ("ewsUser".to_owned(), r"CORP\fixture".to_owned()),
        (
            "authMode".to_owned(),
            match auth {
                Auth::Basic => "password",
                Auth::Ntlm | Auth::CloseAfterChallenge => "ntlm",
            }
            .to_owned(),
        ),
        ("ewsTimeoutMs".to_owned(), "3000".to_owned()),
    ]);
    let account = MailAccount::new(
        "fixture",
        MailProvider::Ews,
        "fixture@example.com",
        options,
        FIXTURE_PASSWORD,
    );
    EwsSource::new(
        account,
        Arc::new(EwsHttpsTransport {
            tls: TlsConnector::from(Arc::new(tls)),
        }),
    )
    .expect("fixture source")
}

pub(super) fn fixture_acceptor() -> TlsAcceptor {
    let cert = CertificateDer::from_pem_slice(CERT).expect("fixture cert");
    let key = PrivateKeyDer::from_pem_slice(KEY).expect("fixture key");
    let tls = ServerConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .expect("TLS versions")
    .with_no_client_auth()
    .with_single_cert(vec![cert], key)
    .expect("fixture TLS config");
    TlsAcceptor::from(Arc::new(tls))
}

fn challenge() -> String {
    let mut bytes = [0_u8; 48];
    bytes[..8].copy_from_slice(&NTLM_SIGNATURE);
    bytes[8..12].copy_from_slice(&2_u32.to_le_bytes());
    bytes[20..24].copy_from_slice(&NTLM_FLAGS.to_le_bytes());
    bytes[24..32].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    BASE64.encode(bytes)
}

fn auth_type(header: Option<&HeaderValue>) -> Option<u8> {
    let token = header?.to_str().ok()?.strip_prefix("NTLM ")?;
    let bytes = BASE64.decode(token).ok()?;
    if bytes.starts_with(&NTLM_SIGNATURE) {
        bytes.get(8).copied()
    } else {
        None
    }
}

fn fixture_response(status: StatusCode, body: String) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::from(body)));
    *response.status_mut() = status;
    response
}

fn challenge_response(value: &str) -> Response<Full<Bytes>> {
    let mut response = fixture_response(
        StatusCode::UNAUTHORIZED,
        "Exchange authentication required".to_owned(),
    );
    let headers = response.headers_mut();
    headers.append(WWW_AUTHENTICATE, HeaderValue::from_static("Negotiate"));
    headers.append(
        WWW_AUTHENTICATE,
        HeaderValue::from_str(value).expect("fixture challenge"),
    );
    response
}

fn success(operation: &str, payload: &str) -> Response<Full<Bytes>> {
    fixture_response(
        StatusCode::OK,
        format!(
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\">\
         <s:Header><t:ServerVersionInfo MajorVersion=\"15\" MinorVersion=\"2\"/></s:Header>\
         <s:Body><m:{operation}Response><m:ResponseMessages>\
         <m:{operation}ResponseMessage ResponseClass=\"Success\">\
         <m:ResponseCode>NoError</m:ResponseCode>{payload}</m:{operation}ResponseMessage>\
         </m:ResponseMessages></m:{operation}Response></s:Body></s:Envelope>"
        ),
    )
}

async fn reply(
    request: Request<Incoming>,
    auth: Auth,
    step: usize,
    operation: &str,
    payload: &str,
) -> Response<Full<Bytes>> {
    let (parts, body) = request.into_parts();
    assert_eq!(
        parts.uri.path_and_query().map(PathAndQuery::as_str),
        Some(PATH)
    );
    let body = body
        .collect()
        .await
        .expect("read fixture request")
        .to_bytes();
    let body = std::str::from_utf8(&body).expect("fixture body");
    assert!(body.contains(&format!("<m:{operation}")));
    assert_eq!(
        parts
            .headers
            .get("soapaction")
            .and_then(|value| value.to_str().ok()),
        Some(format!("\"{}{operation}\"", crate::ews::soap::SOAP_ACTION_PREFIX).as_str())
    );
    if operation == "FindItem" {
        assert!(body.contains(r#"<t:FolderId Id="fixture-inbox"/>"#));
    }
    let authorization = parts.headers.get(AUTHORIZATION);
    match (auth, step) {
        (Auth::Basic, 0) => {
            let expected = format!(
                "Basic {}",
                BASE64.encode(format!(r"CORP\fixture:{FIXTURE_PASSWORD}"))
            );
            assert!(authorization.is_some_and(|value| value.as_bytes() == expected.as_bytes()));
            success(operation, payload)
        }
        (Auth::Ntlm | Auth::CloseAfterChallenge, 0) => {
            assert!(authorization.is_none());
            challenge_response("NTLM")
        }
        (Auth::Ntlm, 1) => {
            assert_eq!(auth_type(authorization), Some(1));
            challenge_response(&format!("NTLM {}", challenge()))
        }
        (Auth::Ntlm, 2) => {
            assert_eq!(auth_type(authorization), Some(3));
            success(operation, payload)
        }
        _ => panic!("unexpected additional HTTP request"),
    }
}

pub(super) async fn serve_operation(
    listener: &TcpListener,
    auth: Auth,
    operation: &str,
    payload: &str,
) {
    let (socket, _) = listener.accept().await.expect("loopback connection");
    let tls = fixture_acceptor()
        .accept(socket)
        .await
        .expect("fixture TLS");
    let count = AtomicUsize::new(0);
    let service = service_fn(|request| {
        let step = count.fetch_add(1, Ordering::SeqCst);
        async move { Ok::<_, Infallible>(reply(request, auth, step, operation, payload).await) }
    });
    let outcome = server_http1::Builder::new()
        .keep_alive(!matches!(auth, Auth::CloseAfterChallenge))
        .serve_connection(TokioIo::new(tls), service)
        .await;
    // The client can close its TLS connection as soon as it drains the final reply.
    assert!(
        outcome.is_ok()
            || outcome.is_err_and(|error| error.is_incomplete_message()
                || error.is_closed()
                || error.source().is_some_and(|source| source
                    .downcast_ref::<std::io::Error>()
                    .is_some_and(|io| io.kind() == std::io::ErrorKind::UnexpectedEof)))
    );
    let expected = if matches!(auth, Auth::Ntlm) { 3 } else { 1 };
    assert_eq!(
        count.into_inner(),
        expected,
        "requests on a single connection"
    );
}

pub(super) async fn listener() -> TcpListener {
    TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback fixture")
}
