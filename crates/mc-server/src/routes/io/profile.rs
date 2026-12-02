use std::{
    cell::Cell,
    fs::File,
    io::{BufReader, Seek, Write},
};

use axum::{
    Json,
    body::Body,
    extract::{Multipart, State, multipart::MultipartRejection},
    http::Response,
};
use mc_shared::{
    api::UpsertProfileInput, error::ApiErrorCode, events::ServerEvent, themes::ThemeManifest,
};
use mc_store::{
    db::{Result as StoreResult, StoreError},
    io::{
        profile_zip::{self, Payloads},
        vcard_store,
    },
    repos::{calendar, profile, remote_content, settings, themes},
};
use serde::{Deserialize, de::DeserializeSeed};
use serde_json::{Map, Value, json};

use super::streams::{self, internal, invalid};
use crate::{
    error::ApiError,
    routes::{
        calendar::{visit_ics, write_ics},
        rules::{schedule_full_recompute, seeding, task_dates},
    },
    state::AppState,
};

mod json_stream;
mod rule_transfer;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ProfileRecord {
    display_name: String,
    aliases: Vec<String>,
    emails: Vec<String>,
    timezone: String,
    #[serde(default, rename = "id")]
    _id: Option<String>,
    #[serde(default, rename = "createdAt")]
    _created: Option<String>,
    #[serde(default, rename = "updatedAt")]
    _updated: Option<String>,
}

impl From<ProfileRecord> for UpsertProfileInput {
    fn from(record: ProfileRecord) -> Self {
        Self {
            display_name: record.display_name,
            aliases: record.aliases,
            emails: record.emails,
            timezone: record.timezone,
        }
    }
}

fn zip_error(error: profile_zip::Error) -> ApiError {
    match error {
        profile_zip::Error::Io(error)
            if !matches!(
                error.kind(),
                std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::InvalidData
            ) =>
        {
            internal()
        }
        _ => invalid(),
    }
}

pub(super) async fn download(State(state): State<AppState>) -> Result<Response<Body>, ApiError> {
    let file = tokio::task::spawn_blocking(move || -> Result<File, ApiError> {
        let payload = state.db.read(export)?;
        profile_zip::write(payload).map_err(zip_error)
    })
    .await
    .map_err(|_| internal())??;
    streams::download(file, "application/zip", "mailcollect-profile.zip")
}

fn export(conn: &rusqlite::Connection) -> StoreResult<Payloads> {
    let mut files = Payloads::default();
    write_file(&mut files, "profile.json", |file| {
        json_stream::write_one(file, &profile::get(conn)?)
    })?;
    write_file(&mut files, "settings.json", |file| {
        json_stream::write_one(file, &settings::load(conn)?)
    })?;
    write_file(&mut files, "contacts.vcf", |file| {
        vcard_store::write(conn, file)
    })?;
    write_file(&mut files, "calendar.ics", |file| write_ics(conn, file))?;
    write_file(&mut files, "rules.json", |file| {
        rule_transfer::write(conn, file)
    })?;
    write_file(&mut files, "themes.json", |file| {
        let mut list = json_stream::ArrayWriter::new(file)?;
        themes::for_each_custom(conn, |manifest| list.item(&manifest))?;
        list.finish()
    })?;
    Ok(files)
}

fn write_file(
    files: &mut Payloads,
    path: &str,
    write: impl FnOnce(&mut std::io::BufWriter<File>) -> StoreResult<()>,
) -> StoreResult<()> {
    let mut file = std::io::BufWriter::new(tempfile::tempfile().map_err(json_stream::io)?);
    write(&mut file)?;
    file.flush().map_err(json_stream::io)?;
    files
        .insert(
            path,
            file.into_inner()
                .map_err(|err| json_stream::io(err.into_error()))?,
        )
        .map_err(|_| json_stream::malformed())
}

pub(super) async fn restore(
    State(state): State<AppState>,
    body: Result<Multipart, MultipartRejection>,
) -> Result<Json<Value>, ApiError> {
    let mut body = body.map_err(|_| invalid())?;
    let mut confirmed = None;
    let mut file = None;
    while let Some(field) = body.next_field().await.map_err(|_| invalid())? {
        match field.name() {
            Some("confirm") if confirmed.is_none() => {
                confirmed = Some(streams::identifier(field).await? == "true")
            }
            Some("file") if file.is_none() => file = Some(streams::spool(field).await?),
            _ => return Err(invalid()),
        }
    }
    if confirmed != Some(true) {
        return Err(
            ApiError::new(ApiErrorCode::InvalidInput, "恢复需要明确确认")
                .with_status(axum::http::StatusCode::CONFLICT),
        );
    }
    let input = file.ok_or_else(invalid)?;
    tokio::task::spawn_blocking(move || apply(&state, input))
        .await
        .map_err(|_| internal())??;
    Ok(Json(json!({"ok":true})))
}

fn payload(files: &mut Payloads, path: &str) -> Result<File, ApiError> {
    files.take(path).map_err(zip_error)
}

fn apply(state: &AppState, input: File) -> Result<(), ApiError> {
    let mut files = profile_zip::read(input).map_err(zip_error)?;
    let incoming: Option<ProfileRecord> =
        json_stream::read_one(payload(&mut files, "profile.json")?)?;
    let mut prefs: Map<String, Value> =
        json_stream::read_one(payload(&mut files, "settings.json")?)?;
    if prefs
        .remove("schemaVersion")
        .is_some_and(|version| version != json!(1))
        || prefs
            .keys()
            .any(|key| !settings::KEYS.contains(&key.as_str()))
    {
        return Err(invalid());
    }
    let selection = prefs
        .remove("themeId")
        .map(|value| {
            value
                .as_str()
                .filter(|id| !id.is_empty())
                .map(str::to_owned)
                .ok_or_else(invalid)
        })
        .transpose()?;
    let rules = rule_transfer::Files::read(payload(&mut files, "rules.json")?)?;
    let mut cards = BufReader::new(payload(&mut files, "contacts.vcf")?);
    vcard_store::validate(&mut cards)?;
    let mut ics = BufReader::new(payload(&mut files, "calendar.ics")?);
    let zone = match &incoming {
        Some(record) => record.timezone.clone(),
        None => state.db.read(|conn| {
            Ok(profile::get(conn)?.map_or_else(|| "UTC".into(), |user| user.timezone))
        })?,
    };
    visit_ics(&mut ics, &zone, |_, _| Ok(()))?;
    ics.rewind().map_err(|_| internal())?;
    let theme_payload = payload(&mut files, "themes.json")?;
    let (mail_changed, theme, revision, events) = state.db.transaction(|conn| {
        let mut events = Vec::new();
        let old_remote = remote_content::revision(conn)?;
        let current = settings::load(conn)?;
        // Validate all provided values before writes. An effective default stays implicit.
        prefs.retain(|name, value| current.get(name) != Some(value));
        settings::update(conn, &prefs)?;
        let theme = restore_themes(conn, theme_payload, selection.as_deref())?;
        let (mut mail_changed, tasks_changed) = rules.restore(conn)?;
        if let Some(record) = incoming {
            let input = UpsertProfileInput::from(record);
            let previous = profile::get(conn)?;
            let current = match previous {
                Some(user)
                    if (
                        user.display_name.as_str(),
                        &user.aliases,
                        &user.emails,
                        user.timezone.as_str(),
                    ) == (
                        input.display_name.as_str(),
                        &input.aliases,
                        &input.emails,
                        input.timezone.as_str(),
                    ) =>
                {
                    user
                }
                _ => profile::upsert(conn, &input)?,
            };
            mail_changed |= seeding::initialize(conn, Some(&current))?;
        }
        vcard_store::apply(conn, &mut cards, vcard_store::Mode::Restore)?;
        visit_ics(&mut ics, &zone, |uid, input| {
            let (_, mut ids) = calendar::import_items(conn, [(uid, input)])?;
            events.append(&mut ids);
            Ok(())
        })?;
        if tasks_changed {
            task_dates::recompute_in(conn, None)?;
        }
        let current = remote_content::revision(conn)?;
        Ok((
            mail_changed,
            theme,
            (old_remote != current).then_some(current),
            events,
        ))
    })?;
    if mail_changed {
        schedule_full_recompute(state);
    }
    if let Some(active_id) = theme {
        state
            .events
            .publish(ServerEvent::ThemesChanged { active_id });
    }
    if let Some(revision) = revision {
        crate::routes::remote_content::invalidate(state, &revision);
    }
    for item_id in events {
        state
            .events
            .publish(ServerEvent::CalendarChanged { item_id });
    }
    Ok(())
}

fn restore_themes(
    conn: &rusqlite::Connection,
    file: File,
    selection: Option<&str>,
) -> StoreResult<Option<String>> {
    let budget = Cell::new(0);
    let mut decoder =
        serde_json::Deserializer::from_reader(json_stream::Budget::new(file, &budget));
    let mut changed = false;
    let mut problem = None;
    let result = json_stream::Array {
        remaining: &budget,
        item: |value| {
            let outcome = (|| {
                let theme: ThemeManifest = json_stream::strict(value)?;
                theme
                    .validate_import()
                    .map_err(|_| json_stream::malformed())?;
                match themes::get(conn, &theme.id) {
                    Ok(old) if old.manifest == theme => {}
                    Ok(_) => return Err(StoreError::Conflict("同一主题 ID 存在不同清单".into())),
                    Err(StoreError::NotFound(_)) => {
                        themes::install(conn, &theme)?;
                        changed = true;
                    }
                    Err(error) => return Err(error),
                }
                Ok(())
            })();
            if let Err(error) = outcome {
                problem = Some(error);
                return Err(json_stream::malformed());
            }
            Ok(())
        },
    }
    .deserialize(&mut decoder);
    if let Some(error) = problem {
        return Err(error);
    }
    result.map_err(|_| json_stream::malformed())?;
    decoder.end().map_err(|_| json_stream::malformed())?;
    if let Some(choice) = selection {
        let prior = themes::effective_id(conn)?;
        match themes::get(conn, choice) {
            Ok(_) if choice != mc_shared::themes::DEFAULT_ID || prior != choice => {
                changed |= themes::activate(conn, choice)?;
            }
            Ok(_) | Err(StoreError::NotFound(_)) => {
                let current = settings::load(conn)?;
                let value = json!(choice);
                if current.get("themeId") != Some(&value) {
                    settings::set(conn, "themeId", &value)?;
                    changed |= themes::effective_id(conn)? != prior;
                }
            }
            Err(error) => return Err(error),
        }
    }
    if changed {
        Ok(Some(themes::effective_id(conn)?))
    } else {
        Ok(None)
    }
}
