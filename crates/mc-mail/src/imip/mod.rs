//! Reads decoded text/calendar MIME parts and creates ordinary queued replies.

use base64::{Engine, engine::general_purpose::STANDARD};
use mail_parser::MessageParser;
use mc_shared::{
    calendar::{CalendarInput, InviteView, ReplyStatus},
    domain::{AttachmentPayload, OutgoingMessage},
};

use crate::ics::{self, Component, Method};

pub fn invitations(raw: &[u8], zone: &str) -> Vec<(Method, Component)> {
    let Some(message) = MessageParser::new().parse(raw) else {
        return Vec::new();
    };
    let mut invites = Vec::new();
    for part in message.parts() {
        if !part.content_type().is_some_and(|kind| {
            kind.ctype().eq_ignore_ascii_case("text")
                && kind
                    .subtype()
                    .is_some_and(|sub| sub.eq_ignore_ascii_case("calendar"))
        }) {
            continue;
        }
        if part.decoded_len() > 256 * 1024 {
            continue;
        }
        let bytes = part.decoded();
        let mut parsed = Vec::new();
        let result = ics::records(bytes.as_ref(), |method, record| {
            if !matches!(method, Method::Request | Method::Cancel) {
                return Ok(());
            }
            let component = ics::parse_invite(record, zone, method)?;
            if component
                .organizer
                .as_ref()
                .is_some_and(|value| valid_address(value))
            {
                parsed.push((method, component));
            }
            Ok(())
        });
        if result.is_ok() {
            invites.extend(parsed);
        }
    }
    invites
}

fn valid_address(value: &str) -> bool {
    let Some((local, domain)) = value.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.is_empty()
        && !domain.contains('@')
        && !value.contains(['\r', '\n', '\0', ' ', ':', ';', ',', '<', '>', '?'])
}

pub fn outgoing(
    invite: &InviteView,
    input: &CalendarInput,
    attendee: &str,
    status: ReplyStatus,
) -> Result<OutgoingMessage, ics::Invalid> {
    let calendar = ics::reply(
        &invite.uid,
        &invite.organizer,
        attendee,
        invite.sequence,
        input,
        status,
    )?;
    let size = calendar.len().try_into().map_err(|_| ics::Invalid)?;
    Ok(OutgoingMessage {
        to: vec![invite.organizer.clone()],
        subject: format!("Re: {}", invite.title.replace(['\r', '\n'], " ")),
        body_text: match status {
            ReplyStatus::Accepted => "Accepted",
            ReplyStatus::Tentative => "Tentatively accepted",
            ReplyStatus::Declined => "Declined",
        }
        .to_owned(),
        include_signature: false,
        attachments: vec![AttachmentPayload {
            filename: "reply.ics".to_owned(),
            mime_type: "text/calendar; method=REPLY".to_owned(),
            size,
            data_base64: STANDARD.encode(calendar),
        }],
        ..OutgoingMessage::default()
    })
}
