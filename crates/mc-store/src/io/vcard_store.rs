//! Transactional vCard address-book interchange.

use std::collections::BTreeSet;
use std::io::{BufRead, Seek, Write};

use mc_shared::contacts::{CreateContact, CreateGroup, email_key};
use rusqlite::{Connection, OptionalExtension, params};

use super::vcard::{self, Card, Member};
use crate::{
    db::{Result, StoreError},
    repos::contacts,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Import,
    Restore,
}

#[derive(Default, serde::Serialize)]
pub struct Counts {
    pub imported: u64,
    pub duplicates: u64,
}

impl Counts {
    fn add(&mut self, duplicate: bool) {
        if duplicate {
            self.duplicates += 1;
        } else {
            self.imported += 1;
        }
    }
}

fn invalid(_: vcard::Error) -> StoreError {
    StoreError::Data("vCard 内容不合法或超出限额".to_owned())
}

fn conflict() -> StoreError {
    StoreError::Conflict("联系人、邮件组或成员标识存在歧义".to_owned())
}

pub fn validate(input: &mut impl BufRead) -> Result<()> {
    let mut read = vcard::Reader::new(input);
    while let Some(card) = read.next_card().map_err(invalid)? {
        match card {
            Card::Contact { name, emails, .. } => {
                contacts::name(&name)?;
                contacts::checked_emails(&emails)?;
            }
            Card::Group { name, .. } => {
                contacts::name(&name)?;
            }
        }
    }
    Ok(())
}

/// Merges the file in the caller's transaction. The UID crosswalk is temporary
/// SQLite storage so memory is bounded by one card, even when groups precede members.
pub fn apply(conn: &Connection, input: &mut (impl BufRead + Seek), mode: Mode) -> Result<Counts> {
    let mapping = Connection::open("")?;
    mapping
        .execute_batch("CREATE TABLE uid (source TEXT PRIMARY KEY, target TEXT NOT NULL); BEGIN")?;
    let mut counts = Counts::default();
    input.rewind().map_err(|error| invalid(error.into()))?;
    let mut read = vcard::Reader::new(&mut *input);
    while let Some(card) = read.next_card().map_err(invalid)? {
        if let Card::Contact { uid, name, emails } = card {
            let (id, duplicate) = import_contact(conn, name, emails, mode)?;
            if let Some(uid) = uid {
                let updated = mapping.execute(
                    "INSERT INTO uid VALUES (?1,?2) ON CONFLICT(source) DO UPDATE SET target = excluded.target WHERE uid.target = excluded.target",
                    params![uid,id],
                )?;
                if updated != 1 {
                    return Err(conflict());
                }
            }
            counts.add(duplicate);
        }
    }
    input.rewind().map_err(|error| invalid(error.into()))?;
    let mut read = vcard::Reader::new(input);
    while let Some(card) = read.next_card().map_err(invalid)? {
        if let Card::Group { name, members, .. } = card {
            counts.add(import_group(conn, &mapping, name, members)?);
        }
    }
    Ok(counts)
}

fn import_contact(
    conn: &Connection,
    name: String,
    emails: Vec<String>,
    mode: Mode,
) -> Result<(String, bool)> {
    let mut matches = BTreeSet::new();
    for address in &emails {
        matches.extend(contacts::ids_by_email(conn, address)?);
        if matches.len() > 1 {
            return Err(conflict());
        }
    }
    let Some(id) = matches.pop_first() else {
        return Ok((
            contacts::create(conn, &CreateContact { name, emails })?.id,
            false,
        ));
    };
    if mode == Mode::Restore {
        let existing = contacts::get(conn, &id)?;
        let keys = |emails: &[String]| {
            emails
                .iter()
                .map(|value| email_key(value))
                .collect::<BTreeSet<_>>()
        };
        if existing.name != name.trim() || keys(&existing.emails) != keys(&emails) {
            return Err(conflict());
        }
    }
    Ok((id, true))
}

fn import_group(
    conn: &Connection,
    mapping: &Connection,
    name: String,
    members: Vec<Member>,
) -> Result<bool> {
    let mut ids = BTreeSet::new();
    let mut ordered = Vec::new();
    for member in members {
        let id = match member {
            Member::Uid(uid) => mapping
                .query_row("SELECT target FROM uid WHERE source=?1", [uid], |row| {
                    row.get(0)
                })
                .optional()?
                .ok_or_else(conflict)?,
            Member::Mailbox(email) => match contacts::ids_by_email(conn, &email)?.as_slice() {
                [id] => id.clone(),
                _ => return Err(conflict()),
            },
        };
        if ids.insert(id.clone()) {
            ordered.push(id);
        }
    }
    match contacts::group_ids_by_name(conn, name.trim())?.as_slice() {
        [] => {
            contacts::create_group(
                conn,
                &CreateGroup {
                    name,
                    contact_ids: ordered,
                },
            )?;
            Ok(false)
        }
        [existing]
            if existing.name == name.trim()
                && existing
                    .contact_ids
                    .iter()
                    .cloned()
                    .collect::<BTreeSet<_>>()
                    == ids =>
        {
            Ok(true)
        }
        _ => Err(conflict()),
    }
}

pub fn write(conn: &Connection, output: &mut impl Write) -> Result<()> {
    contacts::for_each_contact(conn, |contact| {
        vcard::write_card(
            output,
            &Card::Contact {
                uid: Some(contact.id),
                name: contact.name,
                emails: contact.emails,
            },
        )
        .map_err(invalid)
    })?;
    contacts::for_each_group(conn, |group| {
        vcard::write_card(
            output,
            &Card::Group {
                uid: Some(group.id),
                name: group.name,
                members: group.contact_ids.into_iter().map(Member::Uid).collect(),
            },
        )
        .map_err(invalid)
    })
}
