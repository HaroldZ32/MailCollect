use std::io::{BufReader, BufWriter, Seek, Write};

use axum::{
    Json,
    body::Body,
    extract::{Multipart, State, multipart::MultipartRejection},
    http::{Response, StatusCode},
};
use mc_store::io::vcard_store::{self, Counts, Mode};

use super::streams::{self, internal, invalid};
use crate::{error::ApiError, state::AppState};

pub(super) async fn upload(
    State(state): State<AppState>,
    body: Result<Multipart, MultipartRejection>,
) -> Result<(StatusCode, Json<Counts>), ApiError> {
    let mut body = body.map_err(|_| invalid())?;
    let field = body
        .next_field()
        .await
        .map_err(|_| invalid())?
        .ok_or_else(invalid)?;
    if field.name() != Some("file") {
        return Err(invalid());
    }
    let file = streams::spool(field).await?;
    if body.next_field().await.map_err(|_| invalid())?.is_some() {
        return Err(invalid());
    }
    let counts = tokio::task::spawn_blocking(move || -> Result<Counts, ApiError> {
        let mut input = BufReader::new(file);
        vcard_store::validate(&mut input)?;
        let counts = state
            .db
            .transaction(|tx| vcard_store::apply(tx, &mut input, Mode::Import))?;
        Ok(counts)
    })
    .await
    .map_err(|_| internal())??;
    let status = if counts.imported == 0 {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok((status, Json(counts)))
}

pub(super) async fn download(State(state): State<AppState>) -> Result<Response<Body>, ApiError> {
    let file = tokio::task::spawn_blocking(move || -> Result<std::fs::File, ApiError> {
        let mut output = BufWriter::new(tempfile::tempfile().map_err(|_| internal())?);
        state
            .db
            .read(|conn| vcard_store::write(conn, &mut output))?;
        output.flush().map_err(|_| internal())?;
        let mut file = output.into_inner().map_err(|_| internal())?;
        file.rewind().map_err(|_| internal())?;
        Ok(file)
    })
    .await
    .map_err(|_| internal())??;
    streams::download(file, "text/vcard", "contacts.vcf")
}
