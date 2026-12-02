use axum::{
    Json,
    extract::{Multipart, State, multipart::MultipartRejection},
    http::StatusCode,
};
use jiff::Timestamp;
use mc_mail::mime::{ParsedMessage, parse::parse_import};
use mc_shared::{
    api::{EmlImportItem, EmlImportResponse},
    domain::{Folder, FolderRole},
    error::ApiErrorCode,
};
use mc_store::{
    db::StoreError,
    repos::{
        accounts,
        attachments::{self, Disposition, NewAttachment},
        eml,
        folders::{self, FolderRecord},
        mail::{self, NewMessage},
    },
};
use uuid::Uuid;

use crate::{error::ApiError, state::AppState};

pub(super) const MAX_REQUEST: usize = 40 * 1024 * 1024;
const MAX_FILE: usize = 25 * 1024 * 1024;
const MAX_FILES: usize = 32;

pub(super) struct ImportFile {
    original: Vec<u8>,
    parsed: ParsedMessage,
}

fn invalid() -> ApiError {
    ApiError::new(ApiErrorCode::InvalidInput, "无效的 EML 或导入请求超出限制")
}

pub(super) fn parse(bytes: Vec<u8>, max_file: usize) -> Result<ImportFile, ApiError> {
    if bytes.is_empty()
        || bytes.len() > max_file
        || !bytes.windows(2).any(|mark| mark == b"\n\n")
            && !bytes.windows(4).any(|mark| mark == b"\r\n\r\n")
    {
        return Err(invalid());
    }
    let parsed = parse_import(&bytes).map_err(|_| invalid())?;
    if parsed.from_email.is_empty() {
        return Err(invalid());
    }
    Ok(ImportFile {
        original: bytes,
        parsed,
    })
}

pub(super) async fn upload(
    State(state): State<AppState>,
    body: Result<Multipart, MultipartRejection>,
) -> Result<(StatusCode, Json<EmlImportResponse>), ApiError> {
    let mut body = body.map_err(|_| invalid())?;
    let mut account = None;
    let mut folder = None;
    let mut files = Vec::new();
    while let Some(field) = body.next_field().await.map_err(|_| invalid())? {
        match field.name() {
            Some("accountId") if account.is_none() => account = Some(identifier(field).await?),
            Some("folderId") if folder.is_none() => folder = Some(identifier(field).await?),
            Some("files") if files.len() < MAX_FILES => {
                files.push(parse(
                    field.bytes().await.map_err(|_| invalid())?.to_vec(),
                    MAX_FILE,
                )?);
            }
            _ => return Err(invalid()),
        }
    }
    let account = account.filter(|id| !id.is_empty()).ok_or_else(invalid)?;
    if files.is_empty() {
        return Err(invalid());
    }
    let (items, changes) = state.db.transaction(|tx| {
        let destination = destination(tx, &account, folder.as_deref())?;
        let zone = mc_store::repos::profile::get(tx)?
            .map_or_else(|| "UTC".to_owned(), |value| value.timezone);
        let mut items = Vec::new();
        let mut changes = Vec::new();
        for file in files {
            let (item, notices) = store_one(tx, &account, &destination, file, &zone)?;
            items.push(item);
            changes.extend(notices);
        }
        Ok((items, changes))
    })?;
    for notice in changes {
        crate::routes::calendar::publish_changes(&state, notice);
    }
    let status = if items.iter().all(|item| item.duplicate) {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(EmlImportResponse { items })))
}

async fn identifier(field: axum::extract::multipart::Field<'_>) -> Result<String, ApiError> {
    let value = field.text().await.map_err(|_| invalid())?;
    let value = value.trim();
    if value.is_empty() || value.len() > 512 || value.chars().any(char::is_control) {
        return Err(invalid());
    }
    Ok(value.to_owned())
}

pub(super) fn destination(
    tx: &rusqlite::Connection,
    account: &str,
    folder: Option<&str>,
) -> mc_store::db::Result<FolderRecord> {
    if accounts::get(tx, account)?.is_none() {
        return Err(StoreError::NotFound("账号不存在".into()));
    }
    let destination = folders::list_records(tx, account)?
        .into_iter()
        .find(|row| match folder {
            Some(id) => row.id == id,
            None => row.role == FolderRole::Inbox,
        });
    Ok(match (destination, folder) {
        (Some(destination), _) => destination,
        (None, Some(_)) => return Err(StoreError::NotFound("目录不存在".into())),
        (None, None) => folders::upsert(
            tx,
            &Folder {
                account_id: account.to_owned(),
                path: "INBOX".into(),
                role: FolderRole::Inbox,
                unread: 0,
            },
        )?,
    })
}

pub(super) fn store_one(
    conn: &rusqlite::Connection,
    account: &str,
    folder: &FolderRecord,
    file: ImportFile,
    zone: &str,
) -> mc_store::db::Result<(EmlImportItem, Vec<mc_store::repos::calendar::Changes>)> {
    let ImportFile {
        original,
        mut parsed,
    } = file;
    let id = Uuid::new_v4().to_string();
    let key = eml::local_key(&original);
    let sent_at = format!("{:.3}", parsed.date.unwrap_or_else(Timestamp::now));
    let has_attachments = parsed.has_attachments();
    let reply_to = parsed
        .headers
        .remove("reply-to")
        .map_or_else(Vec::new, |value| mc_mail::mime::parse_reply_to(&value));
    let outcome = mail::upsert(
        conn,
        &NewMessage {
            id: id.clone(),
            account_id: account.to_owned(),
            folder_id: Some(folder.id.clone()),
            thread_id: None,
            remote_key: key,
            uid: None,
            uid_validity: None,
            pop3_uidl: None,
            provider_ref: None,
            message_id: parsed.refs.message_id.unwrap_or_default(),
            in_reply_to: parsed.refs.in_reply_to.first().cloned(),
            references: parsed.refs.references,
            from_name: parsed.from_name,
            from_email: parsed.from_email,
            to: parsed.to,
            cc: parsed.cc,
            bcc: Vec::new(),
            reply_to,
            subject: parsed.subject,
            snippet: None,
            body_text: parsed.text,
            body_html: None,
            keywords: Vec::new(),
            has_attachments,
            is_read: false,
            is_starred: false,
            is_junk: false,
            is_draft: false,
            is_answered: false,
            is_forwarded: false,
            size_bytes: Some(original.len() as u64),
            headers: parsed.headers,
            sent_at,
            received_at: None,
        },
    )?;
    if outcome.inserted {
        mc_store::repos::threads::attach_rfc(conn, &outcome.message)?;
        eml::remember_raw(conn, &id, &original)?;
        for (index, part) in parsed.attachments.into_iter().enumerate() {
            attachments::insert(
                conn,
                &NewAttachment {
                    id: Uuid::new_v4().to_string(),
                    message_id: id.clone(),
                    part_id: Some(index.to_string()),
                    filename: part.filename,
                    mime_type: part.mime_type,
                    size_bytes: part.size,
                    content_id: part.content_id,
                    disposition: if part.inline {
                        Disposition::Inline
                    } else {
                        Disposition::Attachment
                    },
                    sha256: None,
                    data: Some(part.data),
                },
            )?;
        }
    }
    let changes = if outcome.inserted {
        crate::routes::calendar::receive(conn, account, &id, &original, zone)?
    } else {
        Vec::new()
    };
    Ok((
        EmlImportItem {
            id: outcome.message.id,
            folder_id: outcome
                .message
                .folder_id
                .ok_or_else(|| StoreError::Data("导入邮件没有目录".into()))?,
            duplicate: !outcome.inserted,
        },
        changes,
    ))
}
