use std::{
    cell::Cell,
    fmt,
    fs::File,
    io::{BufRead, BufReader, Seek, Write},
};

use mc_rules::seeds;
use mc_shared::{
    api::{CreateCategoryInput, CreateRuleInput},
    domain::{Category, Rule},
    task_rules::{CreateTaskRule, TaskRule},
};
use mc_store::{
    change_log::{self, Op},
    db::{Result, StoreError},
    repos::{categories, rules, task_rules},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde::de::{Deserializer, MapAccess, Visitor};
use serde_json::{Value, json};

use super::json_stream::{self, Array, ArrayWriter, Budget, malformed, strict};

const NAMES: [&str; 4] = ["categories", "mailRules", "taskRules", "seedMarkers"];

pub(super) struct Files([File; 4]);

impl Files {
    pub fn read(input: File) -> Result<Self> {
        let mut files = Self([scratch()?, scratch()?, scratch()?, scratch()?]);
        let limit = Cell::new(0);
        let mut parser = serde_json::Deserializer::from_reader(Budget::new(input, &limit));
        parser
            .deserialize_map(Archive {
                files: &mut files.0,
                limit: &limit,
            })
            .map_err(|_| malformed())?;
        parser.end().map_err(|_| malformed())?;
        for file in &mut files.0 {
            file.rewind().map_err(json_stream::io)?;
        }
        Ok(files)
    }

    pub fn restore(self, conn: &Connection) -> Result<(bool, bool)> {
        let mapping = Connection::open("")?;
        mapping.execute_batch(
            "CREATE TABLE ids (source TEXT PRIMARY KEY, target TEXT NOT NULL UNIQUE); BEGIN",
        )?;
        let [categories, mail, tasks, seeds] = self.0;
        read_lines(seeds, |value| marker(conn, &strict::<String>(value)?))?;
        read_lines(categories, |value| {
            restore_category(conn, &mapping, strict(value)?)
        })?;
        let mut mail_changed = false;
        read_lines(mail, |value| {
            mail_changed |= restore_mail(conn, &mapping, strict(value)?)?;
            Ok(())
        })?;
        let mut tasks_changed = false;
        read_lines(tasks, |value| {
            tasks_changed |= restore_task(conn, &mapping, strict(value)?)?;
            Ok(())
        })?;
        Ok((mail_changed, tasks_changed))
    }
}

fn scratch() -> Result<File> {
    tempfile::tempfile().map_err(json_stream::io)
}

struct Archive<'a> {
    files: &'a mut [File; 4],
    limit: &'a Cell<usize>,
}

impl<'de> Visitor<'de> for Archive<'_> {
    type Value = ();
    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the four rules archive fields")
    }
    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> std::result::Result<(), M::Error> {
        let mut seen = [false; 4];
        while let Some(key) = map.next_key::<String>()? {
            let pos = NAMES
                .iter()
                .position(|name| *name == key)
                .ok_or_else(|| serde::de::Error::custom("unknown rules archive key"))?;
            if seen[pos] {
                return Err(serde::de::Error::custom("duplicate rules archive key"));
            }
            seen[pos] = true;
            let file = &mut self.files[pos];
            map.next_value_seed(Array {
                remaining: self.limit,
                item: |value| {
                    match pos {
                        0 => json_stream::write_one(file, &strict::<Category>(value)?),
                        1 => json_stream::write_one(file, &strict::<Rule>(value)?),
                        2 => json_stream::write_one(file, &strict::<TaskRule>(value)?),
                        _ => {
                            let key = strict::<String>(value)?;
                            if !allowed_marker(&key) {
                                return Err(malformed());
                            }
                            json_stream::write_one(file, &key)
                        }
                    }?;
                    file.write_all(b"\n").map_err(json_stream::io)
                },
            })?;
        }
        if !seen.iter().all(|present| *present) {
            return Err(serde::de::Error::custom("missing rules archive key"));
        }
        Ok(())
    }
}

fn read_lines(file: File, mut item: impl FnMut(Value) -> Result<()>) -> Result<()> {
    for line in BufReader::new(file).lines() {
        item(serde_json::from_str(&line.map_err(json_stream::io)?).map_err(|_| malformed())?)?;
    }
    Ok(())
}

fn allowed_marker(value: &str) -> bool {
    matches!(value, seeds::META_RULES_SEEDED | "seed_personal_managed")
        || [seeds::SEED_RULE_PERSONAL_ID, seeds::SEED_RULE_BROADCAST_ID]
            .iter()
            .any(|id| rules::tombstone_key(id) == value)
}

fn marker(conn: &Connection, key: &str) -> Result<()> {
    if !allowed_marker(key) {
        return Err(malformed());
    }
    if rules::set_seed_marker(conn, key)? {
        change_log::append(
            conn,
            "seed_markers",
            key,
            Op::Insert,
            &json!({"key":key}).to_string(),
        )?;
    }
    Ok(())
}

fn collision() -> StoreError {
    StoreError::Conflict("归档分类、规则或引用已存在不同内容".into())
}

fn restore_category(conn: &Connection, mapping: &Connection, source: Category) -> Result<()> {
    if source.id.trim().is_empty()
        || source.name.trim().is_empty()
        || source.name.trim() != source.name
    {
        return Err(malformed());
    }
    let existing: Option<(String, bool, bool)> = conn
        .query_row(
            "SELECT id,enter_todo,broadcast FROM categories WHERE name=?1",
            [&source.name],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()?;
    let id = match existing {
        Some((id, a, b)) if a == source.enter_todo && b == source.broadcast => id,
        Some(_) => return Err(collision()),
        None => {
            categories::create(
                conn,
                &CreateCategoryInput {
                    name: source.name,
                    enter_todo: source.enter_todo,
                    broadcast: source.broadcast,
                },
            )?
            .id
        }
    };
    let inserted = mapping.execute(
        "INSERT INTO ids VALUES (?1,?2) ON CONFLICT DO NOTHING",
        params![source.id, id],
    )?;
    if inserted != 1 {
        return Err(collision());
    }
    Ok(())
}

fn category(mapping: &Connection, id: &str) -> Result<String> {
    mapping
        .query_row("SELECT target FROM ids WHERE source=?1", [id], |row| {
            row.get(0)
        })
        .optional()?
        .ok_or_else(malformed)
}

fn matches(conn: &Connection, name: &str, task: bool) -> Result<Vec<String>> {
    let mut statement=conn.prepare("SELECT id FROM rules WHERE name=?1 AND COALESCE(json_extract(tree_json,'$.scope')='task',0)=?2 LIMIT 2")?;
    Ok(statement
        .query_map(params![name, task], |row| row.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

fn restore_mail(conn: &Connection, mapping: &Connection, source: Rule) -> Result<bool> {
    let target = category(mapping, &source.category_id)?;
    if source.name.trim().is_empty() || source.name.trim() != source.name {
        return Err(malformed());
    }
    match matches(conn, &source.name, false)?.as_slice() {
        [] => {
            let input = CreateRuleInput {
                name: source.name,
                category_id: target,
                tree: source.tree,
                enabled: Some(source.enabled),
                order: Some(source.order),
            };
            if [seeds::SEED_RULE_PERSONAL_ID, seeds::SEED_RULE_BROADCAST_ID]
                .contains(&source.id.as_str())
            {
                if rules::get(conn, &source.id)?.is_some()
                    || rules::is_tombstoned(conn, &source.id)?
                {
                    return Err(collision());
                }
                rules::create_with_id(conn, &source.id, &input)?;
            } else {
                rules::create(conn, &input)?;
            }
            Ok(true)
        }
        [id] => {
            let known = rules::get(conn, id)?.ok_or_else(collision)?;
            if known.category_id == target
                && known.tree == source.tree
                && known.enabled == source.enabled
                && known.order == source.order
            {
                Ok(false)
            } else {
                Err(collision())
            }
        }
        _ => Err(collision()),
    }
}

fn restore_task(conn: &Connection, mapping: &Connection, source: TaskRule) -> Result<bool> {
    let target = category(mapping, &source.category_id)?;
    if source.name.trim().is_empty() || source.name.trim() != source.name {
        return Err(malformed());
    }
    let tree = crate::routes::rules::task_dates::parse_tree(
        serde_json::to_value(&source.tree).map_err(|_| malformed())?,
    )
    .map_err(|_| malformed())?;
    match matches(conn, &source.name, true)?.as_slice() {
        [] => {
            task_rules::create(
                conn,
                CreateTaskRule {
                    name: source.name,
                    category_id: target,
                    tree,
                    enabled: Some(source.enabled),
                    order: Some(source.order),
                },
            )?;
            Ok(true)
        }
        [id] => {
            let known = task_rules::get(conn, id)?.ok_or_else(collision)?;
            if known.category_id == target
                && known.tree == tree
                && known.enabled == source.enabled
                && known.order == source.order
            {
                Ok(false)
            } else {
                Err(collision())
            }
        }
        _ => Err(collision()),
    }
}

pub(super) fn write(conn: &Connection, output: &mut impl Write) -> Result<()> {
    output
        .write_all(b"{\"categories\":")
        .map_err(json_stream::io)?;
    let mut list = ArrayWriter::new(output)?;
    categories::for_each(conn, |item| list.item(&item))?;
    list.finish()?;
    output
        .write_all(b",\"mailRules\":")
        .map_err(json_stream::io)?;
    let mut list = ArrayWriter::new(output)?;
    rules::for_each(conn, |item| list.item(&item))?;
    list.finish()?;
    output
        .write_all(b",\"taskRules\":")
        .map_err(json_stream::io)?;
    let mut list = ArrayWriter::new(output)?;
    task_rules::for_each(conn, |item| list.item(&item))?;
    list.finish()?;
    output
        .write_all(b",\"seedMarkers\":")
        .map_err(json_stream::io)?;
    let mut list = ArrayWriter::new(output)?;
    for item in rules::seed_markers(conn)?
        .into_iter()
        .filter(|item| allowed_marker(&item.key))
    {
        list.item(&item.key)?;
    }
    list.finish()?;
    output.write_all(b"}").map_err(json_stream::io)
}
