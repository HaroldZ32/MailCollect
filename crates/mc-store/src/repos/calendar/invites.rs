use mc_shared::{
    calendar::{CalendarInput, InviteView, Receipt, Respond, Response},
    domain::{OutboxItem, OutgoingMessage},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::json;

use super::{decode, delete, get, id, insert, replace};
use crate::{
    change_log::{self, Op},
    db::{Result, StoreError},
    repos::{accounts, outbox},
};

pub struct Incoming {
    pub account_id: String,
    pub message_id: String,
    pub uid: String,
    pub organizer: String,
    pub sequence: u32,
    pub input: CalendarInput,
    pub cancelled: bool,
    pub actionable: bool,
    pub has_time: bool,
}

#[derive(Default)]
pub struct Changes {
    pub invite: Option<InviteView>,
    pub item: Option<String>,
}

fn stored(conn: &Connection, identifier: &str) -> Result<Option<(InviteView, CalendarInput)>> {
    let value = conn
        .query_row(
            "SELECT view_json,data_json FROM calendar_invites WHERE id=?1",
            [identifier],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    value
        .map(|(view, data)| Ok((decode(&view)?, decode(&data)?)))
        .transpose()
}

pub fn list_invites(conn: &Connection, message: &str) -> Result<Option<Vec<InviteView>>> {
    if !conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE id=?1)",
        [message],
        |row| row.get::<_, bool>(0),
    )? {
        return Ok(None);
    }
    let mut query=conn.prepare("SELECT i.view_json FROM calendar_invite_sources s JOIN calendar_invites i ON i.id=s.invite_id WHERE s.message_id=?1 ORDER BY i.id")?;
    query
        .query_map([message], |row| row.get::<_, String>(0))?
        .map(|value| {
            let mut view: InviteView = decode(&value?)?;
            if view.message_id != message {
                view.message_id = message.to_owned();
                view.actionable = false;
            }
            Ok(view)
        })
        .collect::<Result<Vec<_>>>()
        .map(Some)
}

pub fn receive(conn: &Connection, incoming: Incoming) -> Result<Changes> {
    let matched = conn
        .query_row(
            "SELECT id FROM calendar_invites WHERE account_id=?1 AND organizer=?2 AND uid=?3",
            params![incoming.account_id, incoming.organizer, incoming.uid],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let previous = matched
        .as_deref()
        .map(|id| stored(conn, id))
        .transpose()?
        .flatten();
    let identifier = matched.unwrap_or_else(id);
    let known = previous.is_some();
    let mut view = previous.map_or_else(
        || InviteView {
            id: identifier.clone(),
            account_id: incoming.account_id.clone(),
            message_id: incoming.message_id.clone(),
            uid: incoming.uid.clone(),
            organizer: incoming.organizer.clone(),
            title: incoming.input.title.clone(),
            time: incoming.input.time.clone(),
            sequence: incoming.sequence,
            revision: id(),
            response: Response::Pending,
            event_id: None,
            actionable: incoming.actionable,
        },
        |(view, _)| view,
    );
    let changed = !known
        || incoming.sequence > view.sequence
        || incoming.cancelled
            && incoming.sequence == view.sequence
            && view.response != Response::Cancelled;
    let mut result = Changes::default();
    if changed {
        view.message_id = incoming.message_id.clone();
        view.sequence = incoming.sequence;
        view.revision = id();
        view.actionable = !incoming.cancelled && incoming.actionable;
        if !incoming.cancelled || !known {
            view.title = incoming.input.title.clone();
        }
        if incoming.has_time {
            view.time = incoming.input.time.clone();
        }
        if incoming.cancelled {
            remove_event(conn, &mut view, &mut result)?;
            view.response = Response::Cancelled;
        } else if view.actionable
            && matches!(view.response, Response::Accepted | Response::Tentative)
        {
            write_event(conn, &mut view, &incoming.input, &mut result)?;
        } else if view.response == Response::Cancelled {
            view.response = Response::Pending;
        }
        conn.execute("INSERT INTO calendar_invites(id,account_id,message_id,organizer,uid,sequence,view_json,data_json) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)
            ON CONFLICT(id) DO UPDATE SET message_id=excluded.message_id,sequence=excluded.sequence,view_json=excluded.view_json,data_json=excluded.data_json",
            params![view.id,view.account_id,view.message_id,view.organizer,view.uid,view.sequence,json!(view).to_string(),json!(incoming.input).to_string()])?;
        audit(
            conn,
            "calendar_invites",
            &identifier,
            if known { Op::Update } else { Op::Insert },
        )?;
        result.invite = Some(view);
    }
    if conn.execute(
        "INSERT OR IGNORE INTO calendar_invite_sources(message_id,invite_id) VALUES(?1,?2)",
        params![incoming.message_id, identifier],
    )? > 0
    {
        audit(
            conn,
            "calendar_invite_sources",
            &format!("{}:{identifier}", incoming.message_id),
            Op::Insert,
        )?;
    }
    Ok(result)
}

fn remove_event(conn: &Connection, view: &mut InviteView, changes: &mut Changes) -> Result<()> {
    if let Some(id) = view.event_id.take()
        && delete(conn, &id)?
    {
        changes.item = Some(id);
    }
    Ok(())
}

fn write_event(
    conn: &Connection,
    view: &mut InviteView,
    input: &CalendarInput,
    changes: &mut Changes,
) -> Result<()> {
    match view
        .event_id
        .as_deref()
        .map(|id| get(conn, id))
        .transpose()?
        .flatten()
    {
        Some(item) => {
            let rev = item.revision.clone();
            let item = replace(conn, item, input.clone())?;
            if item.revision != rev {
                changes.item = Some(item.id);
            }
        }
        None => {
            let uid = if super::select(conn, "uid", &view.uid)?.is_none() {
                view.uid.clone()
            } else {
                format!("{}@mailcollect.local", view.id)
            };
            let item = insert(conn, uid, input.clone())?;
            view.event_id = Some(item.id.clone());
            changes.item = Some(item.id);
        }
    }
    Ok(())
}

pub struct ResponseCommit {
    pub receipt: Receipt,
    pub outbox: Option<OutboxItem>,
    pub changes: Changes,
}

pub fn respond(
    conn: &Connection,
    id_: &str,
    request: Respond,
    build: impl FnOnce(&InviteView, &CalendarInput, &str) -> Result<OutgoingMessage>,
) -> Result<Option<ResponseCommit>> {
    let Some((mut view, input)) = stored(conn, id_)? else {
        return Ok(None);
    };
    let status = json!(request.status).to_string();
    if let Some(earlier)=conn.query_row("SELECT receipt_json FROM calendar_rsvps WHERE invite_id=?1 AND request_revision=?2 AND status=?3",params![id_,request.revision,status],|row|row.get::<_,String>(0)).optional()? {
        return Ok(Some(ResponseCommit{receipt:decode(&earlier)?,outbox:None,changes:Changes::default()}));
    }
    let source_exists = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM messages WHERE id=?1 AND account_id=?2)",
        params![view.message_id, view.account_id],
        |row| row.get::<_, bool>(0),
    )?;
    if request.revision != view.revision
        || !view.actionable
        || view.response == Response::Cancelled
        || !source_exists
    {
        return Err(StoreError::Conflict(
            "invitation has changed or is not actionable".to_owned(),
        ));
    }
    let account = accounts::get(conn, &view.account_id)?
        .ok_or_else(|| StoreError::NotFound("invite account".to_owned()))?;
    let message = build(&view, &input, &account.account.email)?;
    let mut changes = Changes::default();
    view.response = request.status.into();
    view.revision = id();
    if view.response == Response::Declined {
        remove_event(conn, &mut view, &mut changes)?;
    } else {
        write_event(conn, &mut view, &input, &mut changes)?;
    }
    let outbox = outbox::enqueue(conn, &view.account_id, &message)?;
    conn.execute(
        "UPDATE calendar_invites SET view_json=?2 WHERE id=?1",
        params![id_, json!(view).to_string()],
    )?;
    audit(conn, "calendar_invites", id_, Op::Update)?;
    let receipt = Receipt {
        invite: view.clone(),
        outbox_id: outbox.id.clone(),
    };
    conn.execute("INSERT INTO calendar_rsvps(invite_id,request_revision,status,receipt_json) VALUES(?1,?2,?3,?4)",params![id_,request.revision,status,json!(receipt).to_string()])?;
    audit(
        conn,
        "calendar_rsvps",
        &format!("{id_}:{}", request.revision),
        Op::Insert,
    )?;
    changes.invite = Some(view);
    Ok(Some(ResponseCommit {
        receipt,
        outbox: Some(outbox),
        changes,
    }))
}

fn audit(conn: &Connection, entity: &str, identifier: &str, op: Op) -> Result<()> {
    change_log::append(
        conn,
        entity,
        identifier,
        op,
        &json!({"id":identifier}).to_string(),
    )?;
    Ok(())
}
