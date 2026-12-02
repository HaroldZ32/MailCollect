use std::collections::{HashMap, HashSet};

use mc_shared::contacts::{Suggestion, email_key};
use rusqlite::Connection;

use super::{list, list_groups};
use crate::db::Result;
use crate::normalize::normalize;

/// Returns current matching addresses and group expansions in normalized name order.
///
/// # Errors
/// Returns a store error when the address book cannot be read.
pub fn autocomplete(conn: &Connection, query: &str, limit: usize) -> Result<Vec<Suggestion>> {
    let query = normalize(query.trim());
    let limit = limit.min(50);
    if query.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let contacts = list(conn)?;
    let by_id: HashMap<_, _> = contacts
        .iter()
        .map(|contact| (contact.id.as_str(), &contact.emails))
        .collect();
    let matches_email =
        |email: &str| normalize(email).contains(&query) || email_key(email).contains(&query);
    let mut matches = Vec::new();
    for contact in &contacts {
        let key = normalize(&contact.name);
        let matches_name = key.contains(&query);
        for email in &contact.emails {
            if matches_name || matches_email(email) {
                matches.push((
                    key.clone(),
                    Suggestion::Contact {
                        id: contact.id.clone(),
                        name: contact.name.clone(),
                        email: email.clone(),
                    },
                ));
            }
        }
    }
    for group in list_groups(conn)? {
        let key = normalize(&group.name);
        let mut seen = HashSet::new();
        let emails: Vec<String> = group
            .contact_ids
            .iter()
            .filter_map(|id| by_id.get(id.as_str()))
            .flat_map(|addresses| addresses.iter())
            .filter(|email| seen.insert(email_key(email)))
            .cloned()
            .collect();
        if key.contains(&query) || emails.iter().any(|email| matches_email(email)) {
            matches.push((
                key,
                Suggestion::Group {
                    id: group.id,
                    name: group.name,
                    emails,
                },
            ));
        }
    }
    matches.sort_by(|(left_key, left), (right_key, right)| {
        left_key
            .cmp(right_key)
            .then_with(|| id(left).cmp(id(right)))
    });
    Ok(matches
        .into_iter()
        .take(limit)
        .map(|(_, suggestion)| suggestion)
        .collect())
}

fn id(value: &Suggestion) -> &str {
    match value {
        Suggestion::Contact { id, .. } | Suggestion::Group { id, .. } => id,
    }
}
