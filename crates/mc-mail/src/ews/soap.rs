//! SOAP 1.1 request builders and response helpers for the EWS adapter.
//!
//! Everything here is a pure function: the XML shape of every operation is
//! asserted by the fixtures in [`super::tests`], and nothing in this module
//! opens a socket. Namespaces: `m` = messages schema, `t` = types schema,
//! exactly as Exchange 2016 expects for `RequestServerVersion="Exchange2016"`.

use chrono::{DateTime, Duration, FixedOffset, NaiveDate, TimeZone as _, Utc};

use crate::autodiscover::{XmlElement, xml_attr, xml_escape, xml_first, xml_text};
use crate::errors::{MailError, redact};
use crate::types::{FolderRole, MailSearchQuery, MessageFlagsPatch, SendRequest};

/// SOAPAction namespace prefix for the messages schema.
pub const SOAP_ACTION_PREFIX: &str =
    "http://schemas.microsoft.com/exchange/services/2006/messages/";

/// The protocol version every envelope declares. On-prem Exchange 2016+ is the
/// only supported target.
pub const EWS_REQUEST_VERSION: &str = "Exchange2016";

/// Well-known folders requested by `list_folders`, with the role the rest of
/// the system uses. Exchange reports `ErrorFolderNotFound` for a well-known
/// folder a deployment does not have (archive / junk); that is skipped.
pub const WELL_KNOWN_FOLDERS: [(&str, FolderRole); 6] = [
    ("inbox", FolderRole::Inbox),
    ("sentitems", FolderRole::Sent),
    ("drafts", FolderRole::Drafts),
    ("deleteditems", FolderRole::Trash),
    ("archive", FolderRole::Archive),
    ("junkemail", FolderRole::Junk),
];

/// `GetItem` shape for the sync path: MIME plus the two timing/identity fields.
const ITEM_SHAPE_SYNC: &str = concat!(
    "<m:ItemShape><t:BaseShape>Default</t:BaseShape>",
    "<t:IncludeMimeContent>true</t:IncludeMimeContent>",
    "<t:AdditionalProperties>",
    "<t:FieldURI FieldURI=\"item:DateTimeSent\"/>",
    "<t:FieldURI FieldURI=\"item:InternetMessageId\"/>",
    "</t:AdditionalProperties></m:ItemShape>"
);

/// `GetItem` shape for one message: every property (bodies + attachments).
const ITEM_SHAPE_ALL: &str = "<m:ItemShape><t:BaseShape>AllProperties</t:BaseShape></m:ItemShape>";

/// Wrap one operation body in the frozen SOAP envelope.
#[must_use]
pub fn envelope(body: &str) -> String {
    format!(
        concat!(
            "<?xml version=\"1.0\" encoding=\"utf-8\"?>",
            "<soap:Envelope xmlns:soap=\"http://schemas.xmlsoap.org/soap/envelope/\" ",
            "xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\" ",
            "xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\">",
            "<soap:Header><t:RequestServerVersion Version=\"{version}\"/></soap:Header>",
            "<soap:Body>{body}</soap:Body></soap:Envelope>"
        ),
        version = EWS_REQUEST_VERSION,
        body = body
    )
}

/// `<m:ItemIds>` for the given ids (`ItemId` elements, escaped).
#[must_use]
pub fn item_ids(ids: &[String]) -> String {
    let mut out = String::from("<m:ItemIds>");
    for id in ids {
        out.push_str(&format!("<t:ItemId Id=\"{}\"/>", xml_escape(id)));
    }
    out.push_str("</m:ItemIds>");
    out
}

/// `ParentFolderIds` for a folder path/id, or the Inbox when none is given.
fn folder_scope(folder_id: Option<&str>) -> String {
    match folder_id.map(str::trim).filter(|value| !value.is_empty()) {
        Some(id) => format!("<t:FolderId Id=\"{}\"/>", xml_escape(id)),
        None => "<t:DistinguishedFolderId Id=\"inbox\"/>".to_owned(),
    }
}

/// `GetFolder(Inbox)` with `IdOnly`: the `verify` probe.
#[must_use]
pub fn get_folder_inbox() -> String {
    concat!(
        "<m:GetFolder><m:FolderShape><t:BaseShape>IdOnly</t:BaseShape></m:FolderShape>",
        "<m:FolderIds><t:DistinguishedFolderId Id=\"inbox\"/></m:FolderIds></m:GetFolder>"
    )
    .to_owned()
}

/// `GetFolder` for every well-known folder, `Default` shape (display name,
/// unread count and id).
#[must_use]
pub fn get_folder_list() -> String {
    let mut ids = String::new();
    for (id, _) in WELL_KNOWN_FOLDERS {
        ids.push_str(&format!("<t:DistinguishedFolderId Id=\"{id}\"/>"));
    }
    format!(
        "<m:GetFolder><m:FolderShape><t:BaseShape>Default</t:BaseShape></m:FolderShape>\
         <m:FolderIds>{ids}</m:FolderIds></m:GetFolder>"
    )
}

/// One ascending page of Inbox items received at/after `since`.
///
/// `since` is already widened by [`super::CURSOR_OVERLAP_MS`]; the caller keeps
/// the overlap and dedupes by uid.
#[must_use]
pub fn find_page(
    since: Option<DateTime<Utc>>,
    offset: usize,
    max: usize,
    folder_id: Option<&str>,
) -> String {
    let restriction = match since {
        Some(since) => format!(
            "<m:Restriction><t:IsGreaterThanOrEqualTo><t:FieldURI \
             FieldURI=\"item:DateTimeReceived\"/><t:FieldURIOrConstant><t:Constant \
             Value=\"{}\"/></t:FieldURIOrConstant></t:IsGreaterThanOrEqualTo></m:Restriction>",
            xml_escape(&format_iso(since))
        ),
        None => String::new(),
    };
    format!(
        "<m:FindItem Traversal=\"Shallow\"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape>\
         <t:AdditionalProperties><t:FieldURI \
         FieldURI=\"item:DateTimeReceived\"/></t:AdditionalProperties></m:ItemShape>\
         <m:IndexedPageItemView MaxEntriesReturned=\"{max}\" Offset=\"{offset}\" \
         BasePoint=\"Beginning\"/>\
         <m:SortOrder><t:FieldOrder Order=\"Ascending\"><t:FieldURI \
         FieldURI=\"item:DateTimeReceived\"/></t:FieldOrder></m:SortOrder>\
         {restriction}<m:ParentFolderIds>{scope}</m:ParentFolderIds></m:FindItem>",
        scope = folder_scope(folder_id)
    )
}

/// `GetItem` for one batch.
#[must_use]
pub fn get_items(ids: &[String], include_mime: bool) -> String {
    let shape = if include_mime {
        ITEM_SHAPE_SYNC
    } else {
        ITEM_SHAPE_ALL
    };
    format!("<m:GetItem>{shape}{}</m:GetItem>", item_ids(ids))
}

/// `GetAttachment` for one attachment id (the id is self-locating).
#[must_use]
pub fn get_attachment(attachment_id: &str) -> String {
    format!(
        "<m:GetAttachment><m:AttachmentIds><t:AttachmentId Id=\"{}\"/>\
         </m:AttachmentIds></m:GetAttachment>",
        xml_escape(attachment_id)
    )
}

/// `UpdateItem(ConflictResolution=AlwaysOverwrite, SaveOnly)` for the given
/// flag patch; only the provided fields become `SetItemField` entries.
#[must_use]
pub fn update_flags(item_id: &str, patch: MessageFlagsPatch) -> String {
    let mut updates = String::new();
    if let Some(read) = patch.read {
        updates.push_str(&format!(
            "<t:SetItemField><t:FieldURI FieldURI=\"message:IsRead\"/>\
             <t:Message><t:IsRead>{}</t:IsRead></t:Message></t:SetItemField>",
            if read { "true" } else { "false" }
        ));
    }
    if let Some(flagged) = patch.flagged {
        updates.push_str(&format!(
            "<t:SetItemField><t:FieldURI FieldURI=\"message:FlagStatus\"/>\
             <t:Message><t:FlagStatus>{}</t:FlagStatus></t:Message></t:SetItemField>",
            if flagged { "Flagged" } else { "NotFlagged" }
        ));
    }
    format!(
        "<m:UpdateItem ConflictResolution=\"AlwaysOverwrite\" \
         MessageDisposition=\"SaveOnly\"><m:ItemChanges><t:ItemChange>\
         <t:ItemId Id=\"{}\"/><t:Updates>{updates}</t:Updates></t:ItemChange>\
         </m:ItemChanges></m:UpdateItem>",
        xml_escape(item_id)
    )
}

/// `MoveItem` into `target_folder_id`.
#[must_use]
pub fn move_item(item_id: &str, target_folder_id: &str) -> String {
    format!(
        "<m:MoveItem><m:ToFolderId><t:FolderId Id=\"{}\"/></m:ToFolderId>{}</m:MoveItem>",
        xml_escape(target_folder_id),
        item_ids(&[item_id.to_owned()])
    )
}

/// `DeleteItem`: transport-level `SoftDelete` (trash) or `HardDelete`.
#[must_use]
pub fn delete_item(item_id: &str, permanent: bool) -> String {
    let delete_type = if permanent {
        "HardDelete"
    } else {
        "SoftDelete"
    };
    format!(
        "<m:DeleteItem DeleteType=\"{delete_type}\" SendMeetingCancellations=\"SendToNone\" \
         AffectedTaskOccurrences=\"AllOccurrences\">{}</m:DeleteItem>",
        item_ids(&[item_id.to_owned()])
    )
}

/// Trimmed, non-empty variant of an optional search field.
fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

/// `FindItem` with a `Restriction` built from the adapter-neutral query.
///
/// `since`/`before` are ISO 8601 strings rendered by the caller; `limit` is the
/// page size the caller already clamped.
#[must_use]
pub fn search(query: &MailSearchQuery, limit: usize) -> String {
    let mut restrictions: Vec<String> = Vec::new();
    let contains = |field: &str, value: &str| {
        format!(
            "<t:Contains ContainmentMode=\"Substring\" ContainmentComparison=\"IgnoreCase\">\
             <t:FieldURI FieldURI=\"{field}\"/><t:Constant Value=\"{}\"/></t:Contains>",
            xml_escape(value)
        )
    };
    if let Some(subject) = non_empty(query.subject.as_deref()) {
        restrictions.push(contains("item:Subject", subject));
    }
    if let Some(from) = non_empty(query.from.as_deref()) {
        restrictions.push(contains("message:From", from));
    }
    if let Some(body) = non_empty(query.body.as_deref()) {
        restrictions.push(contains("item:Body", body));
    }
    if let Some(since) = query.since {
        restrictions.push(format!(
            "<t:IsGreaterThanOrEqualTo><t:FieldURI FieldURI=\"item:DateTimeReceived\"/>\
             <t:FieldURIOrConstant><t:Constant Value=\"{}\"/></t:FieldURIOrConstant>\
             </t:IsGreaterThanOrEqualTo>",
            xml_escape(&format_iso(since.with_timezone(&Utc)))
        ));
    }
    if let Some(before) = query.before {
        restrictions.push(format!(
            "<t:IsLessThan><t:FieldURI FieldURI=\"item:DateTimeReceived\"/>\
             <t:FieldURIOrConstant><t:Constant Value=\"{}\"/></t:FieldURIOrConstant>\
             </t:IsLessThan>",
            xml_escape(&format_iso(before.with_timezone(&Utc)))
        ));
    }
    if query.unread_only {
        restrictions.push(
            "<t:IsEqualTo><t:FieldURI FieldURI=\"message:IsRead\"/>\
             <t:FieldURIOrConstant><t:Constant Value=\"false\"/></t:FieldURIOrConstant>\
             </t:IsEqualTo>"
                .to_owned(),
        );
    }
    let restriction = match restrictions.len() {
        0 => String::new(),
        1 => format!("<m:Restriction>{}</m:Restriction>", restrictions[0]),
        _ => format!(
            "<m:Restriction><t:And>{}</t:And></m:Restriction>",
            restrictions.concat()
        ),
    };
    format!(
        "<m:FindItem Traversal=\"Shallow\"><m:ItemShape><t:BaseShape>IdOnly</t:BaseShape>\
         </m:ItemShape><m:IndexedPageItemView MaxEntriesReturned=\"{limit}\" Offset=\"0\" \
         BasePoint=\"Beginning\"/><m:SortOrder><t:FieldOrder Order=\"Descending\">\
         <t:FieldURI FieldURI=\"item:DateTimeReceived\"/></t:FieldOrder></m:SortOrder>\
         {restriction}<m:ParentFolderIds>{scope}</m:ParentFolderIds></m:FindItem>",
        scope = folder_scope(query.folder_id.as_deref())
    )
}

/// `CreateItem(MessageDisposition=SendAndSaveCopy)` with the caller's MIME
/// bytes: EWS sends the message and writes the Sent copy in one call.
#[must_use]
pub fn send(request: &SendRequest, mime_base64: &str) -> String {
    let saved_folder = match request.sent_folder_id.as_deref().map(str::trim) {
        Some(id) if !id.is_empty() => format!(
            "<m:SavedItemFolderId><t:FolderId Id=\"{}\"/></m:SavedItemFolderId>",
            xml_escape(id)
        ),
        _ => "<m:SavedItemFolderId><t:DistinguishedFolderId Id=\"sentitems\"/>\
              </m:SavedItemFolderId>"
            .to_owned(),
    };
    format!(
        "<m:CreateItem MessageDisposition=\"SendAndSaveCopy\">{saved_folder}\
         <m:Items><t:Message><t:MimeContent CharacterSet=\"UTF-8\">{mime_base64}\
         </t:MimeContent></t:Message></m:Items></m:CreateItem>"
    )
}

/* ----------------------------- response helpers --------------------------- */

/// The `ResponseMessages` children of an `<m:XxxResponse>` element.
#[must_use]
pub fn response_messages<'a>(root: &'a XmlElement, response_name: &str) -> Vec<&'a XmlElement> {
    let response = match xml_first(root, response_name) {
        Some(response) => response,
        None => return Vec::new(),
    };
    match xml_first(response, "ResponseMessages") {
        Some(container) => container.children.iter().collect(),
        None => Vec::new(),
    }
}

/// The `<m:Items>` children of one response message.
#[must_use]
pub fn items_of(message: &XmlElement) -> Vec<&XmlElement> {
    match xml_first(message, "Items") {
        Some(container) => container.children.iter().collect(),
        None => Vec::new(),
    }
}

/// The `Id` attribute of the first `ItemId` descendant.
#[must_use]
pub fn item_id(element: &XmlElement) -> Option<&str> {
    xml_first(element, "ItemId").and_then(|id| xml_attr(id, "Id"))
}

/// The trimmed `ResponseCode` of a response message, when present.
#[must_use]
pub fn message_code(message: &XmlElement) -> Option<String> {
    xml_text(message, "ResponseCode")
}

/// The response message's `MessageText`, when present.
#[must_use]
pub fn message_text(message: &XmlElement) -> Option<String> {
    xml_text(message, "MessageText")
}

/// Require exactly one successful response message.
///
/// Every response message is checked: EWS may answer with several (one per
/// item id) and any `ResponseCode` other than `NoError` is a failure.
pub fn single_response<'a>(
    root: &'a XmlElement,
    response_name: &str,
    operation: &str,
    secrets: &[&str],
) -> Result<&'a XmlElement, MailError> {
    let messages = response_messages(root, response_name);
    if messages.is_empty() {
        return Err(MailError::protocol(format!(
            "EWS {operation} 响应缺少 ResponseMessages"
        )));
    }
    for message in &messages {
        if let Some(code) = message_code(message).filter(|code| code != "NoError") {
            return Err(code_error(
                &code,
                message_text(message).unwrap_or_default().as_str(),
                secrets,
            ));
        }
    }
    messages
        .first()
        .copied()
        .ok_or_else(|| MailError::protocol(format!("EWS {operation} 响应为空")))
}

/// Parse one EWS timestamp (`DateTimeReceived`, `DateTimeSent`).
#[must_use]
pub fn parse_date(raw: Option<String>) -> Option<DateTime<FixedOffset>> {
    let raw = raw?;
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(raw) {
        return Some(parsed);
    }
    // Exchange sometimes omits the zone on older builds: interpret as UTC.
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(raw, format) {
            return Some(Utc.from_utc_datetime(&naive).fixed_offset());
        }
    }
    if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        let naive = date.and_hms_opt(0, 0, 0)?;
        return Some(Utc.from_utc_datetime(&naive).fixed_offset());
    }
    None
}

/// Parse one non-negative integer field (`Size`, `UnreadCount`); `None` = 0.
#[must_use]
pub fn parse_integer(raw: Option<String>) -> u64 {
    raw.and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(0)
}

/// Mailbox addresses inside `container` (`ToRecipients` / `CcRecipients`).
#[must_use]
pub fn mailbox_addresses(element: &XmlElement, container: &str) -> Vec<String> {
    let Some(container) = xml_first(element, container) else {
        return Vec::new();
    };
    container
        .children
        .iter()
        .filter(|child| child.name == "Mailbox")
        .filter_map(|mailbox| xml_text(mailbox, "EmailAddress"))
        .collect()
}

/// Map one SOAP `ResponseCode` onto the typed error model.
///
/// The detail text is redacted with the credential: a server echoing the
/// password must never put it into an error or a log.
#[must_use]
pub fn code_error(code: &str, detail: &str, secrets: &[&str]) -> MailError {
    let text = redact(detail, secrets);
    let suffix = if text.trim().is_empty() {
        String::new()
    } else {
        format!("：{}", text.trim())
    };
    match code {
        "ErrorServerBusy" | "ErrorMailboxStoreUnavailable" => {
            MailError::rate_limited(format!("EWS 服务器限流（{code}）{suffix}，请稍后重试"))
        }
        "ErrorAccessDenied"
        | "ErrorInvalidCredentials"
        | "ErrorAuthenticationFailure"
        | "ErrorAccountDisabled"
        | "ErrorImpersonationFailed"
        | "ErrorInvalidUser"
        | "ErrorWrongServerVersion" => MailError::auth(format!("EWS 认证失败（{code}）{suffix}")),
        "ErrorInvalidOperation"
        | "ErrorUnsupportedPathForOperation"
        | "ErrorNotSupported"
        | "ErrorInvalidRequest" => MailError::unsupported("EWS 操作", format!("{code}{suffix}")),
        "ErrorTimeoutExpired"
        | "ErrorConnectionFailed"
        | "ErrorADUnavailable"
        | "ErrorMailboxMoveInProgress" => {
            MailError::network(format!("EWS 服务器暂时不可用（{code}）{suffix}"))
        }
        "ErrorItemNotFound" | "ErrorFolderNotFound" => MailError::protocol(format!(
            "EWS 找不到目标（{code}）{suffix}：可能已被移动或删除，需要重新同步"
        )),
        _ => MailError::protocol(format!("EWS 返回错误（{code}）{suffix}")),
    }
}

/// Extract a `ResponseCode` from an error body that did not parse as full XML.
///
/// HTTP 500 bodies are usually a complete SOAP fault, but a proxy may truncate
/// one; the fixtures pin both paths.
#[must_use]
pub fn scan_response_code(body: &str) -> Option<String> {
    scan_element_text(body, "ResponseCode")
}

/// Extract a `faultstring` from an error body.
#[must_use]
pub fn scan_fault_string(body: &str) -> Option<String> {
    scan_element_text(body, "faultstring")
}

fn scan_element_text(body: &str, name: &str) -> Option<String> {
    let open = format!(":{name}>");
    let plain = format!("<{name}>");
    let start = body
        .find(&open)
        .map(|index| index + open.len())
        .or_else(|| body.find(&plain).map(|index| index + plain.len()))?;
    let rest = &body[start..];
    let end = rest.find('<')?;
    let value = rest[..end].trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// ISO 8601 with milliseconds and `Z`, the same spelling the reference cursor
/// uses (`Date.prototype.toISOString`).
#[must_use]
pub fn format_iso(value: DateTime<Utc>) -> String {
    value.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Widen a cursor by the overlap window so equal timestamps are not skipped.
#[must_use]
pub fn overlap_since(since: DateTime<Utc>) -> DateTime<Utc> {
    since - Duration::milliseconds(super::CURSOR_OVERLAP_MS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(request: &str, needle: &str) -> bool {
        request.contains(needle)
    }

    #[test]
    fn envelope_declares_exchange_2016_and_both_namespaces() {
        let xml = envelope(&get_folder_inbox());
        assert!(xml.starts_with("<?xml version=\"1.0\" encoding=\"utf-8\"?>"));
        assert!(text_of(
            &xml,
            "xmlns:m=\"http://schemas.microsoft.com/exchange/services/2006/messages\""
        ));
        assert!(text_of(
            &xml,
            "xmlns:t=\"http://schemas.microsoft.com/exchange/services/2006/types\""
        ));
        assert!(text_of(&xml, "Version=\"Exchange2016\""));
        assert!(xml.ends_with("</soap:Body></soap:Envelope>"));
    }

    #[test]
    fn find_page_carries_the_window_overlap_and_ascending_sort() {
        let since = DateTime::parse_from_rfc3339("2026-11-04T02:00:00.000Z")
            .expect("fecha")
            .with_timezone(&Utc);
        let request = find_page(Some(overlap_since(since)), 20, 50, None);
        assert!(text_of(&request, "Offset=\"20\""));
        assert!(text_of(&request, "MaxEntriesReturned=\"50\""));
        assert!(text_of(&request, "Order=\"Ascending\""));
        assert!(text_of(&request, "Value=\"2026-11-04T01:55:00.000Z\""));
        assert!(text_of(&request, "<t:DistinguishedFolderId Id=\"inbox\"/>"));
    }

    #[test]
    fn find_page_marks_an_explicit_folder() {
        let request = find_page(None, 0, 10, Some("folder-42"));
        assert!(text_of(&request, "<t:FolderId Id=\"folder-42\"/>"));
        assert!(!text_of(&request, "<m:Restriction>"));
    }

    #[test]
    fn item_ids_escape_hostile_values_and_keep_the_order() {
        let ids = vec!["a&b".to_owned(), "c\"d".to_owned()];
        let xml = item_ids(&ids);
        assert!(text_of(&xml, "<t:ItemId Id=\"a&amp;b\"/>"));
        assert!(text_of(&xml, "<t:ItemId Id=\"c&quot;d\"/>"));
        assert!(
            xml.find("a&amp;b").expect("first") < xml.find("c&quot;d").expect("second"),
            "{xml}"
        );
    }

    #[test]
    fn search_ands_all_conditions_in_one_restriction() {
        let query = MailSearchQuery {
            subject: Some("周报".to_owned()),
            from: Some("boss@example.com".to_owned()),
            body: Some("deadline".to_owned()),
            since: Some(
                DateTime::parse_from_rfc3339("2026-11-01T00:00:00Z")
                    .expect("fecha")
                    .with_timezone(&Utc)
                    .fixed_offset(),
            ),
            unread_only: true,
            limit: Some(10),
            ..MailSearchQuery::default()
        };
        let request = search(&query, 10);
        assert!(text_of(&request, "<t:And>"));
        assert!(text_of(&request, "FieldURI=\"item:Subject\""));
        assert!(text_of(&request, "FieldURI=\"message:From\""));
        assert!(text_of(&request, "FieldURI=\"item:Body\""));
        assert!(text_of(&request, "FieldURI=\"message:IsRead\""));
        assert!(text_of(&request, "Order=\"Descending\""));
    }

    #[test]
    fn send_uses_create_item_with_saved_items_folder() {
        let request = SendRequest {
            mime: b"Subject: hi\r\n\r\nbody".to_vec(),
            to: vec!["bob@example.com".to_owned()],
            cc: Vec::new(),
            bcc: Vec::new(),
            from: "me@example.com".to_owned(),
            sent_folder_id: None,
        };
        let xml = send(&request, "U3ViamVjdDogaGk=");
        assert!(text_of(&xml, "MessageDisposition=\"SendAndSaveCopy\""));
        assert!(text_of(&xml, "<t:DistinguishedFolderId Id=\"sentitems\"/>"));
        assert!(text_of(
            &xml,
            "<t:MimeContent CharacterSet=\"UTF-8\">U3ViamVjdDogaGk="
        ));
    }

    #[test]
    fn response_helpers_read_the_frozen_shape() {
        let xml = crate::autodiscover::parse_xml_document(
            "<s:Envelope xmlns:s=\"x\" xmlns:m=\"y\" xmlns:t=\"z\"><s:Body>\
             <m:FindItemResponse><m:ResponseMessages>\
             <m:FindItemResponseMessage ResponseClass=\"Success\">\
             <m:ResponseCode>NoError</m:ResponseCode>\
             <m:RootFolder IncludesLastItemInRange=\"false\"><t:Items>\
             <t:Message><t:ItemId Id=\"item-1\"/><t:DateTimeReceived>\
             2026-11-04T01:00:00Z</t:DateTimeReceived></t:Message>\
             </t:Items></m:RootFolder></m:FindItemResponseMessage>\
             </m:ResponseMessages></m:FindItemResponse></s:Body></s:Envelope>",
            "fixture",
        )
        .expect("parses");
        let messages = response_messages(&xml, "FindItemResponse");
        assert_eq!(messages.len(), 1);
        assert_eq!(message_code(messages[0]).as_deref(), Some("NoError"));
        let root = xml_first(messages[0], "RootFolder").expect("root folder");
        assert_eq!(xml_attr(root, "IncludesLastItemInRange"), Some("false"));
        let items = items_of(messages[0]);
        assert_eq!(item_id(items[0]), Some("item-1"));
        assert_eq!(
            parse_date(xml_text(items[0], "DateTimeReceived")).map(|value| value.to_rfc3339()),
            Some("2026-11-04T01:00:00+00:00".to_owned())
        );
    }

    #[test]
    fn code_error_maps_the_frozen_sets() {
        let secrets = ["hunter2"];
        assert_eq!(
            code_error("ErrorServerBusy", "", &secrets).code(),
            crate::errors::MailErrorCode::RateLimited
        );
        assert_eq!(
            code_error("ErrorInvalidCredentials", "", &secrets).code(),
            crate::errors::MailErrorCode::Auth
        );
        assert_eq!(
            code_error("ErrorNotSupported", "", &secrets).code(),
            crate::errors::MailErrorCode::Unsupported
        );
        assert_eq!(
            code_error("ErrorTimeoutExpired", "", &secrets).code(),
            crate::errors::MailErrorCode::Network
        );
        assert_eq!(
            code_error("ErrorItemNotFound", "", &secrets).code(),
            crate::errors::MailErrorCode::Protocol
        );
        let redacted = code_error("ErrorAccessDenied", "密码是 hunter2", &secrets);
        assert!(
            !redacted.message().contains("hunter2"),
            "{}",
            redacted.message()
        );
    }

    #[test]
    fn error_body_scanners_survive_truncated_xml() {
        let body = "<soap:Fault><faultcode>soap:Server</faultcode><faultstring>boom</faultstring>\
                    <m:ResponseCode>ErrorServerBusy</m:ResponseCode>";
        assert_eq!(scan_response_code(body).as_deref(), Some("ErrorServerBusy"));
        assert_eq!(scan_fault_string(body).as_deref(), Some("boom"));
        assert_eq!(scan_response_code("no xml here"), None);
    }
}
