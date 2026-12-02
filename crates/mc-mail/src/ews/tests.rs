//! SOAP-fixture tests for the EWS adapter.
//!
//! Every request goes through [`FakeTransport`], so the fixtures pin the wire
//! shapes (operations, auth headers, paging, restrictions) without a socket.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;

use super::*;
use crate::errors::MailErrorCode;
use crate::types::MailSource as _;

const SECRET: &str = "s3cret-pass";

/* ------------------------------- harness --------------------------------- */

type Handler = Box<dyn Fn(&EwsRequest) -> Result<EwsResponse, MailError> + Send + Sync>;

struct FakeTransport {
    handler: Handler,
    requests: Mutex<Vec<EwsRequest>>,
}

impl FakeTransport {
    fn new(
        handler: impl Fn(&EwsRequest) -> Result<EwsResponse, MailError> + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            handler: Box::new(handler),
            requests: Mutex::new(Vec::new()),
        })
    }

    fn requests(&self) -> Vec<EwsRequest> {
        self.requests.lock().expect("requests lock").clone()
    }
}

impl EwsTransport for FakeTransport {
    fn open<'a>(
        &'a self,
        _url: &'a str,
        _timeout_ms: u64,
    ) -> MailFuture<'a, Box<dyn EwsSession + 'a>> {
        let session: Box<dyn EwsSession> = Box::new(self);
        Box::pin(async move { Ok(session) })
    }
}

impl EwsSession for &FakeTransport {
    fn post(&mut self, request: EwsRequest) -> MailFuture<'_, EwsResponse> {
        self.requests
            .lock()
            .expect("requests lock")
            .push(request.clone());
        let response = (self.handler)(&request);
        Box::pin(async move { response })
    }
}

fn account(extra: &[(&str, &str)]) -> MailAccount {
    let mut config = BTreeMap::from([
        (
            "ewsUrl".to_owned(),
            "https://exchange.example.com/EWS/Exchange.asmx".to_owned(),
        ),
        ("ewsUser".to_owned(), "CORP\\alice".to_owned()),
    ]);
    for (key, value) in extra {
        config.insert((*key).to_owned(), (*value).to_owned());
    }
    MailAccount::new(
        "acc-1",
        MailProvider::Ews,
        "alice@example.com",
        config,
        SECRET,
    )
}

fn make_source(transport: Arc<FakeTransport>) -> EwsSource {
    EwsSource::new(account(&[]), transport).expect("valid config")
}

fn make_source_with(
    transport: Arc<FakeTransport>,
    extra: &[(&str, &str)],
    options: &EwsOptions,
) -> EwsSource {
    EwsSource::with_options(account(extra), transport, options).expect("valid config")
}

fn body_out(response: EwsResponse) -> Result<EwsResponse, MailError> {
    Ok(response)
}

fn http(status: u16, body: impl Into<String>) -> EwsResponse {
    EwsResponse {
        status,
        headers: Vec::new(),
        body: body.into(),
    }
}

fn soap_envelope(body: &str) -> String {
    format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>",
            "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\" ",
            "xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\" ",
            "xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\">",
            "<s:Header><t:ServerVersionInfo MajorVersion=\"15\" MinorVersion=\"1\" ",
            "Version=\"Exchange2016\"/></s:Header><s:Body>{body}</s:Body></s:Envelope>"
        ),
        body = body
    )
}

fn op_response(operation: &str, inner: &str) -> String {
    soap_envelope(&format!(
        "<m:{operation}Response><m:ResponseMessages>\
         <m:{operation}ResponseMessage ResponseClass=\"Success\">\
         <m:ResponseCode>NoError</m:ResponseCode>{inner}\
         </m:{operation}ResponseMessage></m:ResponseMessages></m:{operation}Response>"
    ))
}

fn find_item_response(items: &[String], includes_last: bool) -> String {
    op_response(
        "FindItem",
        &format!(
            "<m:RootFolder TotalItemsInView=\"{}\" IncludesLastItemInRange=\"{includes_last}\">\
             <t:Items>{}</t:Items></m:RootFolder>",
            items.len(),
            items.concat()
        ),
    )
}

fn find_item_entry(id: &str, received_at: &str) -> String {
    format!(
        "<t:Message><t:ItemId Id=\"{id}\" ChangeKey=\"ck\"/>\
         <t:DateTimeReceived>{received_at}</t:DateTimeReceived></t:Message>"
    )
}

fn mime_message() -> Vec<u8> {
    concat!(
        "Message-ID: <mime-1@example.com>\r\n",
        "From: Alice <alice@example.com>\r\n",
        "To: user@example.com\r\n",
        "Subject: Hello MIME\r\n",
        "Date: Tue, 04 Nov 2026 09:00:00 +0800\r\n",
        "List-Id: <news.example.com>\r\n",
        "MIME-Version: 1.0\r\n",
        "Content-Type: text/plain; charset=\"utf-8\"\r\n",
        "\r\n",
        "Hello world."
    )
    .as_bytes()
    .to_vec()
}

fn mime_item(id: &str, received_at: &str) -> String {
    format!(
        "<t:Message><t:ItemId Id=\"{id}\" ChangeKey=\"ck\"/>\
         <t:DateTimeReceived>{received_at}</t:DateTimeReceived>\
         <t:MimeContent CharacterSet=\"UTF-8\">{}</t:MimeContent></t:Message>",
        BASE64.encode(mime_message())
    )
}

fn field_item() -> String {
    concat!(
        "<t:Message><t:ItemId Id=\"item-9\"/>",
        "<t:Subject>Report</t:Subject>",
        "<t:DateTimeSent>2026-11-04T01:30:00Z</t:DateTimeSent>",
        "<t:DateTimeReceived>2026-11-04T01:31:00Z</t:DateTimeReceived>",
        "<t:IsRead>false</t:IsRead>",
        "<t:HasAttachments>true</t:HasAttachments>",
        "<t:From><t:Mailbox><t:Name>Bob</t:Name><t:EmailAddress>bob@example.com</t:EmailAddress>",
        "</t:Mailbox></t:From>",
        "<t:ToRecipients><t:Mailbox><t:EmailAddress>user@example.com</t:EmailAddress>",
        "</t:Mailbox></t:ToRecipients>",
        "<t:CcRecipients><t:Mailbox><t:EmailAddress>cc@example.com</t:EmailAddress>",
        "</t:Mailbox></t:CcRecipients>",
        "<t:Body BodyType=\"HTML\">&lt;p&gt;Hi &amp;amp; bye&lt;/p&gt;</t:Body>",
        "<t:Attachments><t:FileAttachment><t:AttachmentId Id=\"att-1\"/>",
        "<t:Name>a.txt</t:Name><t:ContentType>text/plain</t:ContentType><t:Size>5</t:Size>",
        "<t:IsInline>false</t:IsInline></t:FileAttachment></t:Attachments>",
        "</t:Message>"
    )
    .to_owned()
}

/* -------------------------------- config --------------------------------- */

#[test]
fn missing_or_invalid_ews_url_is_a_typed_not_configured() {
    let transport = FakeTransport::new(|_| body_out(http(200, "")));
    let missing = MailAccount::new(
        "acc-1",
        MailProvider::Ews,
        "alice@example.com",
        BTreeMap::new(),
        SECRET,
    );
    let error = EwsSource::new(missing, transport.clone()).expect_err("missing url");
    assert_eq!(error.code(), MailErrorCode::NotConfigured);

    for url in [
        "http://exchange/EWS",
        "not-a-url",
        "https://u:p@exchange/EWS",
    ] {
        let mut config = BTreeMap::new();
        config.insert("ewsUrl".to_owned(), url.to_owned());
        let account = MailAccount::new("acc-1", MailProvider::Ews, "a@b.c", config, SECRET);
        let error = EwsSource::new(account, transport.clone()).expect_err(url);
        assert_eq!(error.code(), MailErrorCode::NotConfigured, "{url}");
        assert!(!error.message().contains(SECRET), "{url}");
    }
}

#[test]
fn oauth2_and_m365_hosts_are_refused() {
    let transport = FakeTransport::new(|_| body_out(http(200, "")));
    let oauth =
        EwsSource::new(account(&[("authMode", "oauth2")]), transport.clone()).expect_err("oauth2");
    assert_eq!(oauth.code(), MailErrorCode::NotConfigured);

    let m365 = EwsSource::new(
        account(&[("ewsUrl", "https://outlook.office365.com/EWS/Exchange.asmx")]),
        transport,
    )
    .expect_err("m365");
    assert_eq!(m365.code(), MailErrorCode::NotConfigured);
    assert!(m365.message().contains("Graph"), "{}", m365.message());
}

#[test]
fn configuration_reads_user_domain_timeout_and_page_size() {
    let transport = FakeTransport::new(|_| body_out(http(200, "")));
    let options = EwsOptions {
        timeout_ms: Some(5_000),
        page_size: Some(25),
        ..EwsOptions::default()
    };
    let source = EwsSource::with_options(
        account(&[
            ("ewsUser", "CORP\\alice"),
            ("ewsDomain", "CORP"),
            ("authMode", "ntlm"),
        ]),
        transport,
        &options,
    )
    .expect("valid");
    let config = source.config();
    assert_eq!(config.url, "https://exchange.example.com/EWS/Exchange.asmx");
    assert_eq!(config.host, "exchange.example.com");
    assert_eq!(config.user, "alice");
    assert_eq!(config.domain, "CORP");
    assert_eq!(config.auth_mode, EwsAuthMode::Ntlm);
    assert_eq!(config.timeout_ms, 5_000);
    assert_eq!(config.page_size, 25);
}

/* ------------------------------ transport -------------------------------- */

#[test]
fn verify_uses_get_folder_inbox_with_basic_auth_and_soap_action() {
    let transport =
        FakeTransport::new(|_| body_out(http(200, op_response("GetFolder", "<m:Folders/>"))));
    let source = make_source(transport.clone());
    let outcome = futures::executor::block_on(source.verify()).expect("verify");

    let requests = transport.requests();
    assert_eq!(requests.len(), 1);
    let request = &requests[0];
    assert_eq!(
        request.url,
        "https://exchange.example.com/EWS/Exchange.asmx"
    );
    assert!(request.body.contains("<m:GetFolder>"));
    assert!(
        request
            .body
            .contains("<t:DistinguishedFolderId Id=\"inbox\"/>")
    );
    assert_eq!(
        request
            .headers
            .iter()
            .find(|(key, _)| key == "SOAPAction")
            .map(|(_, value)| value.as_str()),
        Some("\"http://schemas.microsoft.com/exchange/services/2006/messages/GetFolder\"")
    );
    assert_eq!(
        request
            .headers
            .iter()
            .find(|(key, _)| key == "Authorization")
            .map(|(_, value)| value.as_str()),
        Some(&format!("Basic {}", BASE64.encode("CORP\\alice:s3cret-pass")) as &str)
    );
    assert!(outcome.detail.ends_with("（Exchange 15.1）"));
    assert_eq!(outcome.server.as_deref(), Some("15.1"));
}

#[test]
fn verify_falls_back_to_the_symbolic_exchange_version() {
    let transport = FakeTransport::new(|_| {
        let response = op_response("GetFolder", "<m:Folders/>");
        body_out(http(
            200,
            response.replace(" MajorVersion=\"15\" MinorVersion=\"1\"", ""),
        ))
    });
    let outcome = futures::executor::block_on(make_source(transport).verify()).expect("verify");
    assert!(outcome.detail.ends_with("（Exchange2016）"));
    assert_eq!(outcome.server.as_deref(), Some("Exchange2016"));
}

#[test]
fn request_debug_keeps_credentials_and_mail_content_out() {
    let transport = FakeTransport::new(|_| {
        body_out(http(
            200,
            op_response(
                "CreateItem",
                "<m:Items><t:Message><t:ItemId Id=\"sent-1\"/></t:Message></m:Items>",
            ),
        ))
    });
    let source = make_source(transport.clone());
    let result = futures::executor::block_on(source.send_via_ews(send_request())).expect("send");
    assert!(matches!(result, SendResult::Sent { .. }));
    let requests = transport.requests();
    let request = &requests[0];
    let rendered = format!("{request:?}");
    assert!(!rendered.contains("Basic "));
    assert!(!rendered.contains(&BASE64.encode(format!("CORP\\alice:{SECRET}"))));
    assert!(!rendered.contains("MimeContent"));
}

#[test]
fn a_401_maps_to_auth_without_echoing_the_password() {
    let transport = FakeTransport::new(|_| body_out(http(401, "denied")));
    let source = make_source(transport);
    let error = futures::executor::block_on(source.verify()).expect_err("auth");
    assert_eq!(error.code(), MailErrorCode::Auth);
    assert!(!error.message().contains(SECRET), "{}", error.message());
}

#[test]
fn http_statuses_map_to_the_typed_codes() {
    let cases = [
        (500, MailErrorCode::Network),
        (404, MailErrorCode::Protocol),
        (429, MailErrorCode::RateLimited),
    ];
    for (status, expected) in cases {
        let transport = FakeTransport::new(move |_| body_out(http(status, "upstream")));
        let source = make_source(transport);
        let error = futures::executor::block_on(source.verify()).expect_err("status");
        assert_eq!(error.code(), expected, "HTTP {status}");
        assert_eq!(
            error.retryable(),
            expected.default_retryable(),
            "HTTP {status}"
        );
    }
}

#[test]
fn a_soap_fault_with_http_200_is_a_protocol_error() {
    let fault = soap_envelope(
        "<s:Fault><s:faultcode>s:Server</s:faultcode>\
         <s:faultstring>Something exploded</s:faultstring></s:Fault>",
    );
    let transport = FakeTransport::new(move |_| body_out(http(200, fault.clone())));
    let source = make_source(transport);
    let error = futures::executor::block_on(source.verify()).expect_err("fault");
    assert_eq!(error.code(), MailErrorCode::Protocol);
    assert!(
        error.message().contains("Something exploded"),
        "{}",
        error.message()
    );
}

/* --------------------------------- fetch --------------------------------- */

#[test]
fn fetch_walks_find_item_then_get_item_and_returns_an_iso_cursor() {
    let transport = FakeTransport::new(|request| {
        if request.body.contains("FindItem") {
            return body_out(http(
                200,
                find_item_response(&[find_item_entry("item-1", "2026-11-04T01:00:00Z")], true),
            ));
        }
        if request.body.contains("GetItem") {
            return body_out(http(
                200,
                op_response(
                    "GetItem",
                    &format!(
                        "<m:Items>{}</m:Items>",
                        mime_item("item-1", "2026-11-04T01:00:00Z")
                    ),
                ),
            ));
        }
        panic!("unexpected request: {}", request.body);
    });
    let source = make_source(transport);
    let result = futures::executor::block_on(source.fetch(FetchOptions::default())).expect("fetch");

    assert_eq!(result.emails.len(), 1);
    let email = &result.emails[0];
    assert_eq!(email.uid, "item-1");
    assert_eq!(email.message_id, "<mime-1@example.com>");
    assert_eq!(email.subject, "Hello MIME");
    assert_eq!(email.from_email, "alice@example.com");
    assert!(email.body_text.contains("Hello world."));
    assert_eq!(
        email.headers.get("list-id").map(String::as_str),
        Some("<news.example.com>")
    );
    assert_eq!(
        result.cursor.as_ref().map(SyncCursor::as_str),
        Some("2026-11-04T01:00:00.000Z")
    );
    assert!(!result.has_more);
    assert_eq!(result.received_at_by_uid.len(), 1);
}

#[test]
fn since_uses_the_five_minute_overlap_and_an_empty_page_keeps_the_cursor() {
    let transport = FakeTransport::new(|_| body_out(http(200, find_item_response(&[], true))));
    let source = make_source(transport.clone());
    let since = SyncCursor::new("2026-11-04T02:00:00.000Z");
    let result = futures::executor::block_on(source.fetch(FetchOptions {
        since: Some(since.clone()),
        limit: Some(10),
        ..FetchOptions::default()
    }))
    .expect("fetch");

    assert!(result.emails.is_empty());
    assert_eq!(
        result.cursor.as_ref().map(SyncCursor::as_str),
        Some(since.as_str())
    );
    assert!(
        transport.requests()[0]
            .body
            .contains("2026-11-04T01:55:00.000Z")
    );
}

#[test]
fn a_failed_get_item_does_not_advance_the_cursor() {
    let transport = FakeTransport::new(|request| {
        if request.body.contains("FindItem") {
            return body_out(http(
                200,
                find_item_response(
                    &[
                        find_item_entry("item-b", "2026-11-04T01:00:00Z"),
                        find_item_entry("item-c", "2026-11-04T02:00:00Z"),
                    ],
                    true,
                ),
            ));
        }
        // One batch: item-b vanished (error), item-c succeeded.
        body_out(http(
            200,
            soap_envelope(&format!(
                "<m:GetItemResponse><m:ResponseMessages>\
                 <m:GetItemResponseMessage ResponseClass=\"Error\">\
                 <m:ResponseCode>ErrorItemNotFound</m:ResponseCode>\
                 <m:MessageText>gone</m:MessageText></m:GetItemResponseMessage>\
                 <m:GetItemResponseMessage ResponseClass=\"Success\">\
                 <m:ResponseCode>NoError</m:ResponseCode>\
                 <m:Items>{}</m:Items></m:GetItemResponseMessage>\
                 </m:ResponseMessages></m:GetItemResponse>",
                mime_item("item-c", "2026-11-04T02:00:00Z")
            )),
        ))
    });
    let source = make_source(transport);
    let result = futures::executor::block_on(source.fetch(FetchOptions::default())).expect("fetch");
    assert_eq!(
        result
            .emails
            .iter()
            .map(|email| email.uid.as_str())
            .collect::<Vec<_>>(),
        vec!["item-c"]
    );
    // item-b failed at the head of the page: the cursor must not move past it,
    // or the next pass could never fetch it.
    assert_eq!(result.cursor, None);
}

#[test]
fn a_missing_mime_content_falls_back_to_the_typed_fields() {
    let transport = FakeTransport::new(|request| {
        if request.body.contains("FindItem") {
            return body_out(http(
                200,
                find_item_response(&[find_item_entry("item-9", "2026-11-04T01:31:00Z")], true),
            ));
        }
        body_out(http(
            200,
            op_response("GetItem", &format!("<m:Items>{}</m:Items>", field_item())),
        ))
    });
    let source = make_source(transport);
    let result = futures::executor::block_on(source.fetch(FetchOptions::default())).expect("fetch");
    let email = &result.emails[0];
    assert_eq!(email.subject, "Report");
    assert_eq!(email.from_name.as_deref(), Some("Bob"));
    assert_eq!(email.from_email, "bob@example.com");
    assert_eq!(email.to, vec!["user@example.com".to_string()]);
    assert_eq!(email.cc, vec!["cc@example.com".to_string()]);
    assert!(email.has_attachments);
    assert_eq!(email.body_text.trim(), "Hi & bye");
    // DateTimeSent (01:30) is the Date header; DateTimeReceived is separate.
    assert_eq!(email.sent_at.to_string(), "2026-11-04T01:30:00Z");
    assert_eq!(
        result
            .received_at_by_uid
            .get("item-9")
            .map(|value| value.to_string()),
        Some("2026-11-04T01:31:00Z".to_owned())
    );
}

#[test]
fn fetch_limit_caps_the_page_and_sets_has_more() {
    let transport = FakeTransport::new(|request| {
        if request.body.contains("FindItem") {
            return body_out(http(
                200,
                find_item_response(
                    &[
                        find_item_entry("item-a", "2026-11-04T01:00:00Z"),
                        find_item_entry("item-b", "2026-11-04T02:00:00Z"),
                    ],
                    false,
                ),
            ));
        }
        body_out(http(
            200,
            op_response(
                "GetItem",
                &format!(
                    "<m:Items>{}</m:Items>",
                    mime_item("item-a", "2026-11-04T01:00:00Z")
                ),
            ),
        ))
    });
    let source = make_source(transport.clone());
    let result = futures::executor::block_on(source.fetch(FetchOptions {
        limit: Some(1),
        ..FetchOptions::default()
    }))
    .expect("fetch");
    assert_eq!(result.emails.len(), 1);
    assert_eq!(result.emails[0].uid, "item-a");
    assert!(result.has_more);
    let requests = transport.requests();
    assert_eq!(
        requests.len(),
        2,
        "one FindItem page plus one GetItem batch"
    );
    let get_item = requests
        .iter()
        .find(|request| request.body.contains("GetItem"))
        .expect("get item request");
    assert!(
        !get_item.body.contains("item-b"),
        "the capped item is not fetched"
    );
}

/* ------------------------------ read + write ------------------------------ */

#[test]
fn get_message_returns_bodies_recipients_and_attachment_metadata() {
    let transport = FakeTransport::new(|request| {
        assert!(
            request
                .body
                .contains("<t:BaseShape>AllProperties</t:BaseShape>")
        );
        body_out(http(
            200,
            op_response("GetItem", &format!("<m:Items>{}</m:Items>", field_item())),
        ))
    });
    let source = make_source(transport);
    let message = futures::executor::block_on(source.get_message(MessageRef::new("item-9")))
        .expect("message");
    assert_eq!(message.subject, "Report");
    assert_eq!(message.text.trim(), "Hi & bye");
    assert_eq!(
        message.html.as_deref(),
        Some("<p>Hi &amp; bye</p>"),
        "the raw HTML is kept; sanitisation happens at the API boundary"
    );
    assert!(!message.is_read);
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(message.attachments[0].id, "att-1");
    assert_eq!(message.attachments[0].filename, "a.txt");
}

#[test]
fn get_attachment_returns_bytes_and_rejects_item_attachments() {
    let transport = FakeTransport::new(|_| {
        body_out(http(
            200,
            op_response(
                "GetAttachment",
                "<m:Attachments><t:FileAttachment><t:AttachmentId Id=\"att-1\"/>\
                 <t:Name>a.txt</t:Name><t:ContentType>text/plain</t:ContentType>\
                 <t:Size>5</t:Size><t:Content>aGVsbG8=</t:Content>\
                 </t:FileAttachment></m:Attachments>",
            ),
        ))
    });
    let source = make_source(transport);
    let data =
        futures::executor::block_on(source.get_attachment(MessageRef::new("item-9"), "att-1"))
            .expect("attachment");
    assert_eq!(data.content, b"hello");
    assert_eq!(data.info.filename, "a.txt");
    assert_eq!(data.info.size, 5);

    let transport = FakeTransport::new(|_| {
        body_out(http(
            200,
            op_response(
                "GetAttachment",
                "<m:Attachments><t:ItemAttachment/></m:Attachments>",
            ),
        ))
    });
    let source = make_source(transport);
    let error =
        futures::executor::block_on(source.get_attachment(MessageRef::new("item-9"), "att-1"))
            .expect_err("item attachment");
    assert_eq!(error.code(), MailErrorCode::Unsupported);
}

#[test]
fn list_folders_maps_well_knowns_and_skips_missing_ones() {
    let folders = concat!(
        "<m:GetFolderResponse><m:ResponseMessages>",
        "<m:GetFolderResponseMessage><m:ResponseCode>NoError</m:ResponseCode><m:Folders>",
        "<t:Folder><t:FolderId Id=\"f-inbox\"/><t:DisplayName>Inbox</t:DisplayName>",
        "<t:UnreadCount>3</t:UnreadCount></t:Folder></m:Folders></m:GetFolderResponseMessage>",
        "<m:GetFolderResponseMessage><m:ResponseCode>NoError</m:ResponseCode><m:Folders>",
        "<t:Folder><t:FolderId Id=\"f-sent\"/><t:DisplayName>Sent Items</t:DisplayName>",
        "</t:Folder></m:Folders></m:GetFolderResponseMessage>",
        "<m:GetFolderResponseMessage><m:ResponseCode>NoError</m:ResponseCode><m:Folders>",
        "<t:Folder><t:FolderId Id=\"f-drafts\"/><t:DisplayName>Drafts</t:DisplayName>",
        "</t:Folder></m:Folders></m:GetFolderResponseMessage>",
        "<m:GetFolderResponseMessage><m:ResponseCode>NoError</m:ResponseCode><m:Folders>",
        "<t:Folder><t:FolderId Id=\"f-trash\"/><t:DisplayName>Deleted Items</t:DisplayName>",
        "</t:Folder></m:Folders></m:GetFolderResponseMessage>",
        "<m:GetFolderResponseMessage><m:ResponseCode>ErrorFolderNotFound</m:ResponseCode>",
        "<m:MessageText>no archive</m:MessageText></m:GetFolderResponseMessage>",
        "<m:GetFolderResponseMessage><m:ResponseCode>ErrorFolderNotFound</m:ResponseCode>",
        "</m:GetFolderResponseMessage>",
        "</m:ResponseMessages></m:GetFolderResponse>"
    );
    let transport = FakeTransport::new(move |_| body_out(http(200, soap_envelope(folders))));
    let source = make_source(transport);
    let folders = futures::executor::block_on(source.list_folders()).expect("folders");
    assert_eq!(folders.len(), 4, "archive/junk are absent, not fatal");
    assert_eq!(folders[0].role, crate::types::FolderRole::Inbox);
    assert_eq!(folders[0].unread_count, 3);
    assert_eq!(folders[1].role, crate::types::FolderRole::Sent);
}

#[test]
fn set_flags_sends_only_the_provided_fields() {
    let transport = FakeTransport::new(|_| body_out(http(200, op_response("UpdateItem", ""))));
    let source = make_source(transport.clone());
    futures::executor::block_on(source.set_flags(
        MessageRef::new("item-1"),
        MessageFlagsPatch {
            read: Some(true),
            flagged: None,
        },
    ))
    .expect("set flags");
    let request = &transport.requests()[0];
    assert!(request.body.contains("FieldURI=\"message:IsRead\""));
    assert!(!request.body.contains("FlagStatus"));

    futures::executor::block_on(
        source.set_flags(MessageRef::new("item-1"), MessageFlagsPatch::default()),
    )
    .expect("empty patch");
    assert_eq!(
        transport.requests().len(),
        1,
        "an empty patch sends nothing"
    );
}

#[test]
fn move_returns_the_server_side_id_and_delete_picks_the_delete_type() {
    let transport = FakeTransport::new(|request| {
        if request.body.contains("MoveItem") {
            return body_out(http(
                200,
                op_response(
                    "MoveItem",
                    "<m:Items><t:Message><t:ItemId Id=\"moved-1\"/></t:Message></m:Items>",
                ),
            ));
        }
        body_out(http(200, op_response("DeleteItem", "")))
    });
    let source = make_source(transport.clone());
    let moved =
        futures::executor::block_on(source.move_message(MessageRef::new("item-1"), "f-trash"))
            .expect("move")
            .expect("new ref");
    assert_eq!(moved.id, "moved-1");
    assert_eq!(moved.folder_id.as_deref(), Some("f-trash"));

    futures::executor::block_on(source.delete(MessageRef::new("item-1"), DeleteOptions::default()))
        .expect("soft delete");
    futures::executor::block_on(
        source.delete(MessageRef::new("item-1"), DeleteOptions { permanent: true }),
    )
    .expect("hard delete");
    let requests = transport.requests();
    assert!(requests[1].body.contains("DeleteType=\"SoftDelete\""));
    assert!(requests[2].body.contains("DeleteType=\"HardDelete\""));
}

#[test]
fn search_combines_conditions_and_returns_hits() {
    let transport = FakeTransport::new(|request| {
        assert!(request.body.contains("<t:And>"));
        assert!(request.body.contains("FieldURI=\"item:Subject\""));
        assert!(request.body.contains("FieldURI=\"message:IsRead\""));
        body_out(http(
            200,
            op_response(
                "FindItem",
                "<m:RootFolder><t:Items><t:Message><t:ItemId Id=\"hit-1\"/></t:Message>\
                 </t:Items></m:RootFolder>",
            ),
        ))
    });
    let source = make_source(transport);
    let hits = futures::executor::block_on(source.search(MailSearchQuery {
        subject: Some("周报".to_owned()),
        unread_only: true,
        folder_id: Some("f-inbox".to_owned()),
        limit: Some(5),
        ..MailSearchQuery::default()
    }))
    .expect("search");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "hit-1");
    assert_eq!(hits[0].folder_id.as_deref(), Some("f-inbox"));
}

/* ---------------------------------- send --------------------------------- */

fn send_request() -> SendRequest {
    SendRequest {
        mime: b"Subject: hi\r\n\r\nbody".to_vec(),
        to: vec!["bob@example.com".to_owned()],
        cc: Vec::new(),
        bcc: Vec::new(),
        from: "alice@example.com".to_owned(),
        sent_folder_id: None,
    }
}

#[test]
fn send_uses_create_item_and_reports_the_sent_copy() {
    let transport = FakeTransport::new(|request| {
        assert!(
            request
                .body
                .contains("MessageDisposition=\"SendAndSaveCopy\"")
        );
        assert!(request.body.contains("sentitems"));
        body_out(http(
            200,
            op_response(
                "CreateItem",
                "<m:Items><t:Message><t:ItemId Id=\"sent-9\"/></t:Message></m:Items>",
            ),
        ))
    });
    let source = make_source(transport);
    let result = futures::executor::block_on(source.send_via_ews(send_request())).expect("send");
    match result {
        SendResult::Sent {
            transport,
            message_id,
            saved_to_sent,
            ..
        } => {
            assert_eq!(transport, SendTransport::Ews);
            assert_eq!(message_id.as_deref(), Some("sent-9"));
            assert_eq!(saved_to_sent, SentCopyState::Server);
        }
        other => panic!("unexpected result: {other:?}"),
    }
}

#[test]
fn send_failure_is_a_typed_value_with_no_secret() {
    let transport = FakeTransport::new(|_| body_out(http(401, "<html>denied</html>")));
    let source = make_source(transport);
    let result = futures::executor::block_on(source.send_via_ews(send_request())).expect("result");
    match result {
        SendResult::Failed { error, detail, .. } => {
            assert_eq!(error.code(), MailErrorCode::Auth);
            assert!(!detail.contains(SECRET), "{detail}");
            assert!(!error.message().contains(SECRET), "{}", error.message());
        }
        other => panic!("unexpected result: {other:?}"),
    }
}

#[test]
fn the_source_is_send_and_sync() {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<EwsSource>();
}

#[test]
fn fetch_scopes_an_explicit_folder() {
    let transport = FakeTransport::new(|_| body_out(http(200, find_item_response(&[], true))));
    let source = make_source(transport.clone());
    futures::executor::block_on(source.fetch(FetchOptions {
        folder_id: Some("f-archive".to_owned()),
        ..FetchOptions::default()
    }))
    .expect("fetch");
    assert!(
        transport.requests()[0]
            .body
            .contains("<t:FolderId Id=\"f-archive\"/>")
    );
}

#[test]
fn an_m365_host_is_refused_before_any_request() {
    let transport = FakeTransport::new(|_| body_out(http(200, "")));
    for url in [
        "https://outlook.office.com/EWS/Exchange.asmx",
        "https://OUTLOOK.OFFICE365.COM./EWS/Exchange.asmx",
        "https://outlook.com/EWS/Exchange.asmx",
    ] {
        let error = EwsSource::new(account(&[("ewsUrl", url)]), transport.clone())
            .expect_err("Microsoft 365 blocked before opening a connection");
        assert_eq!(error.code(), MailErrorCode::NotConfigured);
    }
    assert!(
        transport.requests().is_empty(),
        "refusing at construction must never send M365 EWS traffic"
    );
}

/* ---------------------------------- NTLM --------------------------------- */

#[test]
fn ntlm_runs_the_three_step_handshake_with_separate_headers() {
    assert_ntlm_handshake(true);
}

#[test]
fn ntlm_runs_the_three_step_handshake_with_combined_headers() {
    assert_ntlm_handshake(false);
}

fn assert_ntlm_handshake(separate_headers: bool) {
    let challenge = {
        // A syntactically valid Type 2 challenge with no target info.
        let mut bytes = vec![0u8; 48];
        bytes[..8].copy_from_slice(&crate::ntlm::NTLM_SIGNATURE);
        bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
        bytes[20..24].copy_from_slice(&crate::ntlm::NTLM_FLAGS.to_le_bytes());
        bytes[24..32].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        BASE64.encode(bytes)
    };
    let challenge = Arc::new(challenge);
    let transport = {
        let challenge = challenge.clone();
        FakeTransport::new(move |request| {
            let authorization = request
                .headers
                .iter()
                .find(|(key, _)| key == "Authorization")
                .map(|(_, value)| value.clone());
            match authorization.as_deref() {
                None => Ok(EwsResponse {
                    status: 401,
                    headers: ntlm_response_headers(separate_headers, "NTLM"),
                    body: String::new(),
                }),
                Some(value)
                    if value.starts_with("NTLM ") && !value.starts_with("NTLM TlRMTVNTUAAD") =>
                {
                    Ok(EwsResponse {
                        status: 401,
                        headers: ntlm_response_headers(
                            separate_headers,
                            &format!("NTLM {challenge}"),
                        ),
                        body: String::new(),
                    })
                }
                Some(value) if value.starts_with("NTLM TlRMTVNTUAAD") => {
                    Ok(http(200, op_response("GetFolder", "<m:Folders/>")))
                }
                Some(_) => panic!("unexpected authorization"),
            }
        })
    };
    let source = make_source_with(
        transport.clone(),
        &[("authMode", "ntlm"), ("ewsDomain", "FALLBACK")],
        &EwsOptions {
            now_ms: Some(1_762_304_400_000),
            client_challenge: Some([0xaa; 8]),
            ..EwsOptions::default()
        },
    );
    let outcome = futures::executor::block_on(source.verify()).expect("ntlm verify");
    assert!(outcome.detail.contains("EWS 已连接"));
    let requests = transport.requests();
    assert_eq!(requests.len(), 3, "anonymous, Type 1, Type 3");
    assert!(
        !requests[0]
            .headers
            .iter()
            .any(|(key, _)| key == "Authorization")
    );
    let type1 = &requests[1]
        .headers
        .iter()
        .find(|(key, _)| key == "Authorization")
        .expect("type1")
        .1;
    assert!(type1.starts_with("NTLM "));
    let type3 = &requests[2]
        .headers
        .iter()
        .find(|(key, _)| key == "Authorization")
        .expect("type3")
        .1;
    let type3 = type3.strip_prefix("NTLM ").expect("scheme");
    let expected = NtlmClient::new(
        "alice",
        SECRET,
        NtlmOptions {
            domain: "CORP".to_owned(),
            now_ms: Some(1_762_304_400_000),
            client_challenge: Some([0xaa; 8]),
            ..NtlmOptions::default()
        },
    )
    .authenticate(&challenge)
    .expect("synthetic challenge");
    assert!(
        type3 == expected,
        "Type 3 must use the canonical CORP\\alice identity"
    );
}

fn ntlm_response_headers(separate: bool, ntlm: &str) -> Vec<(String, String)> {
    if separate {
        vec![
            ("WWW-Authenticate".to_owned(), "Negotiate".to_owned()),
            ("www-authenticate".to_owned(), ntlm.to_owned()),
        ]
    } else {
        vec![(
            "WWW-Authenticate".to_owned(),
            format!(r#"Basic realm="Exchange, On-Prem", {ntlm}, Negotiate"#),
        )]
    }
}

#[test]
fn ntlm_keeps_a_upn_and_uses_the_configured_domain_for_a_bare_user() {
    for (user, expected_domain) in [("alice@example.com", ""), ("alice", "CORP")] {
        let account = account(&[
            ("authMode", "ntlm"),
            ("ewsUser", user),
            ("ewsDomain", "CORP"),
        ]);
        let config = EwsConfig::from_account(&account, &EwsOptions::default()).expect("config");
        assert_eq!(config.user, user);
        assert_eq!(config.domain, expected_domain);
    }
}

/* --------------------------------- parsing -------------------------------- */

#[test]
fn parse_cursor_ignores_garbage_and_reads_rfc3339() {
    assert_eq!(parse_cursor("  "), None);
    assert_eq!(parse_cursor("not-a-date"), None);
    assert_eq!(
        parse_cursor("2026-11-04T01:00:00.000Z").map(|value| value.to_string()),
        Some("2026-11-04T01:00:00Z".to_owned())
    );
}

#[test]
fn escaped_error_bodies_still_map_the_soap_code() {
    let transport = FakeTransport::new(|_| {
        body_out(http(
            500,
            "<soap:Fault><faultstring>busy</faultstring>\
             <m:ResponseCode>ErrorServerBusy</m:ResponseCode>",
        ))
    });
    let source = make_source(transport);
    let error = futures::executor::block_on(source.verify()).expect_err("busy");
    assert_eq!(error.code(), MailErrorCode::RateLimited);
    assert!(error.retryable());
}
