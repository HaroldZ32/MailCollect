use mc_print::{Calendar, CalendarEntry, Document, Mail, PdfDocument};
use mc_shared::calendar::time;

use super::{internal, invalid, render_error};
use crate::{error::ApiError, routes::messages::missing_message, state::AppState};

pub(super) fn message(state: &AppState, id: &str) -> Result<PdfDocument, ApiError> {
    let (stored,attachments) = state.db.read(|conn| {
        let Some(message) = mc_store::repos::mail::detail(conn,id)? else { return Ok((None,Vec::new())); };
        let mut query = conn.prepare("SELECT filename FROM attachments WHERE message_id=?1 AND is_inline=0 ORDER BY created_at, id")?;
        let attachments = query.query_map([id],|row| row.get::<_,String>(0))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok((Some(message),attachments))
    })?;
    let stored = stored.ok_or_else(missing_message)?;
    let message = stored.message;
    let sender = match message
        .from_name
        .as_deref()
        .filter(|name| !name.trim().is_empty())
    {
        Some(name) => format!("{name} <{}>", message.from_email),
        None => message.from_email,
    };
    let recipients = message.to.join(", ");
    let body = if stored.body.text.trim().is_empty() {
        stored
            .body
            .html
            .as_deref()
            .map(|html| {
                let safe = mc_mail::mime::sanitize_html(html);
                mc_shared::compose::plain_fallback(&safe.html)
            })
            .unwrap_or_default()
    } else {
        stored.body.text
    };
    let names: Vec<_> = attachments.iter().map(String::as_str).collect();
    PdfDocument::render(Document::Mail(Mail {
        subject: &message.subject,
        sender: &sender,
        recipients: &recipients,
        sent_at: &message.sent_at,
        body: &body,
        attachment_names: &names,
    }))
    .map_err(render_error)
}

/// Reuses the same half-open range and recurrence expansion as the calendar API.
pub(super) fn calendar(
    state: &AppState,
    from: &str,
    to: &str,
    timezone: &str,
) -> Result<PdfDocument, ApiError> {
    let (start, end) =
        time::range(from, to).map_err(|_| invalid("打印日历范围无效或超过 366 天"))?;
    time::timezone(timezone).map_err(|_| invalid("打印日历的时区无效"))?;
    let occurrences = state
        .db
        .read(|conn| mc_store::repos::calendar::occurrences(conn, start, end))?;
    let mut entries = Vec::with_capacity(occurrences.len());
    for occurrence in &occurrences {
        let value = &occurrence.item.calendar;
        entries.push(CalendarEntry {
            title: &value.title,
            start: time::absolute(&occurrence.start_at).map_err(|_| internal())?,
            end: time::absolute(&occurrence.end_at).map_err(|_| internal())?,
            location: value.location.as_deref().unwrap_or_default(),
            notes: value.description.as_deref().unwrap_or_default(),
        });
    }
    let document = Calendar::new(start, end, timezone, &entries)
        .map_err(|_| invalid("无法打印该日历范围，请缩小日期范围"))?;
    PdfDocument::render(Document::Calendar(document)).map_err(render_error)
}
