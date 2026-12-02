use std::collections::HashSet;
use std::io::{BufReader, BufWriter, Seek, Write};

use axum::{
    Json,
    body::Body,
    extract::{Multipart, State, multipart::MultipartRejection},
    http::{Response, StatusCode},
};
use mc_mail::mbox::{self, MAX_ARCHIVE, MAX_MESSAGE};
use mc_store::db::StoreError;

use super::{
    export, import,
    streams::{self, Counts, internal, invalid},
};
use crate::{
    error::{ApiError, ApiJson},
    routes::messages::load_message,
    state::AppState,
};

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Messages {
    message_ids: Vec<String>,
}

pub(super) async fn upload(
    State(state): State<AppState>,
    body: Result<Multipart, MultipartRejection>,
) -> Result<(StatusCode, Json<Counts>), ApiError> {
    let mut body = body.map_err(|_| invalid())?;
    let mut account = None;
    let mut folder = None;
    let mut file = None;
    while let Some(field) = body.next_field().await.map_err(|_| invalid())? {
        match field.name() {
            Some("accountId") if account.is_none() => {
                account = Some(streams::identifier(field).await?)
            }
            Some("folderId") if folder.is_none() => {
                folder = Some(streams::identifier(field).await?)
            }
            Some("file") if file.is_none() => file = Some(streams::spool(field).await?),
            _ => return Err(invalid()),
        }
    }
    let account = account.ok_or_else(invalid)?;
    let mut file = file.ok_or_else(invalid)?;
    let counts = tokio::task::spawn_blocking(move || -> Result<Counts, ApiError> {
        visit(&mut file, |_| Ok(()))?;
        file.rewind().map_err(|_| internal())?;
        let (counts, changes) = state.db.transaction(|tx| {
            let destination = import::destination(tx, &account, folder.as_deref())?;
            let zone = mc_store::repos::profile::get(tx)?
                .map_or_else(|| "UTC".to_owned(), |value| value.timezone);
            let mut counts = Counts::default();
            let mut changes = Vec::new();
            visit(&mut file, |file| {
                let (item, notices) = import::store_one(tx, &account, &destination, file, &zone)?;
                counts.add(item.duplicate);
                changes.extend(notices);
                Ok(())
            })?;
            Ok((counts, changes))
        })?;
        for notice in changes {
            crate::routes::calendar::publish_changes(&state, notice);
        }
        Ok(counts)
    })
    .await
    .map_err(|_| internal())??;
    Ok((counts.status(), Json(counts)))
}

fn visit(
    input: &mut std::fs::File,
    mut accept: impl FnMut(import::ImportFile) -> mc_store::db::Result<()>,
) -> mc_store::db::Result<()> {
    let malformed = || StoreError::Data("归档中的 mbox 邮件不合法或超出限额".to_owned());
    let mut records = mbox::Reader::new(BufReader::new(input));
    while let Some(bytes) = records.next_message().map_err(|_| malformed())? {
        accept(import::parse(bytes, MAX_MESSAGE).map_err(|_| malformed())?)?;
    }
    Ok(())
}

pub(super) async fn download(
    State(state): State<AppState>,
    ApiJson(input): ApiJson<Messages>,
) -> Result<Response<Body>, ApiError> {
    if input.message_ids.is_empty()
        || input.message_ids.len() > 10_000
        || input.message_ids.iter().any(|id| id.trim().is_empty())
    {
        return Err(invalid());
    }
    let mut seen = HashSet::new();
    let ids = input
        .message_ids
        .iter()
        .filter(|id| seen.insert(*id))
        .collect::<Vec<_>>();
    // Validate every ID before retrieving any provider content.
    state.db.read(|conn| {
        for id in &ids {
            if mc_store::repos::mail::get(conn, id)?.is_none() {
                return Err(StoreError::NotFound("邮件不存在".to_owned()));
            }
        }
        Ok(())
    })?;
    let mut output = BufWriter::new(tempfile::tempfile().map_err(|_| internal())?);
    for id in ids {
        let bytes = export::document(&state, &load_message(&state, id)?)
            .await?
            .bytes;
        output = tokio::task::spawn_blocking(move || {
            mbox::write_message(&mut output, &bytes).map_err(|error| match error {
                mbox::Error::Io(_) => internal(),
                _ => invalid(),
            })?;
            if output.stream_position().map_err(|_| internal())? > MAX_ARCHIVE {
                return Err(invalid());
            }
            Ok(output)
        })
        .await
        .map_err(|_| internal())??;
    }
    output.flush().map_err(|_| internal())?;
    let mut file = output.into_inner().map_err(|_| internal())?;
    file.rewind().map_err(|_| internal())?;
    streams::download(file, "application/mbox", "messages.mbox")
}
