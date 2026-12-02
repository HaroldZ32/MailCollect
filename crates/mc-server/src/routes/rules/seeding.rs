use mc_rules::seeds::{self, SeedIdentity, SeedPersonalPlan, SeedPersonalState, SeedRule};
use mc_shared::{
    api::{CreateCategoryInput, CreateRuleInput, UpdateRuleInput},
    domain::UserProfile,
    rules::RuleTree,
};
use mc_store::{
    change_log::{self, Op},
    db::{Result, StoreError},
    repos::{
        categories,
        rules::{self, Connection},
    },
};
use serde_json::json;

// Older Rust stores have the first-pass marker but used random rule ids. A
// missing stable id in those stores cannot distinguish never-created from deleted.
const MANAGED_PERSONAL_SEED: &str = "seed_personal_managed";

pub(in crate::routes) fn initialize(
    conn: &Connection,
    profile: Option<&UserProfile>,
) -> Result<bool> {
    if initialized(conn)? {
        return Ok(false);
    }
    let personal = match profile {
        Some(profile) => reconcile_personal(conn, profile)?,
        None => false,
    };
    let broadcast = create_seed(conn, seeds::seed_broadcast_rule())?.is_some();
    mark(conn, MANAGED_PERSONAL_SEED)?;
    mark(conn, seeds::META_RULES_SEEDED)?;
    Ok(personal || broadcast)
}

pub(super) fn initialized(conn: &Connection) -> Result<bool> {
    Ok(rules::seed_marker(conn, seeds::META_RULES_SEEDED)?.is_some())
}

pub(in crate::routes) fn profile_saved(conn: &Connection, profile: &UserProfile) -> Result<bool> {
    if !initialized(conn)? {
        return initialize(conn, Some(profile));
    }
    if rules::seed_marker(conn, MANAGED_PERSONAL_SEED)?.is_none() {
        return Ok(false);
    }
    reconcile_personal(conn, profile)
}

fn reconcile_personal(conn: &Connection, profile: &UserProfile) -> Result<bool> {
    let id = seeds::SEED_RULE_PERSONAL_ID;
    let hash_key = seeds::META_SEED_PERSONAL_HASH;
    let existing = rules::get(conn, id)?;
    let identity = SeedIdentity {
        names: std::iter::once(profile.display_name.clone())
            .chain(profile.aliases.iter().cloned())
            .collect(),
        emails: profile.emails.clone(),
    };
    let edited = match existing.as_ref() {
        Some(rule) => rules::seed_tree_edited(conn, hash_key, &rule.tree)?,
        None => false,
    };
    let state = SeedPersonalState {
        tree: existing.map(|rule| RuleTree::new(rule.tree)),
        edited,
        deleted: rules::is_tombstoned(conn, id)?,
    };
    let plan = seeds::plan_personal_reconcile(Some(&identity), &state).map_err(|error| {
        tracing::error!(error = %error, "built-in personal seed could not be built");
        StoreError::Data("seed rules could not be built".to_owned())
    })?;
    let changed = match plan {
        SeedPersonalPlan::Skip(_) => None,
        SeedPersonalPlan::Create(seed) => create_seed(conn, seed)?,
        SeedPersonalPlan::Update(seed) => rules::update(
            conn,
            id,
            &UpdateRuleInput {
                tree: Some(seed.tree.root),
                ..UpdateRuleInput::default()
            },
        )?,
    };
    if let Some(rule) = changed {
        rules::remember_seed_tree(conn, hash_key, &rule.tree)?;
        return Ok(true);
    }
    Ok(false)
}

fn create_seed(conn: &Connection, seed: SeedRule) -> Result<Option<mc_shared::domain::Rule>> {
    if rules::is_tombstoned(conn, &seed.id)?
        || rules::list(conn)?
            .iter()
            .any(|rule| rule.id == seed.id || rule.name == seed.name)
    {
        return Ok(None);
    }
    let category_id = match categories::list(conn)?
        .into_iter()
        .find(|category| category.id == seed.category.id || category.name == seed.category.name)
    {
        Some(category) => category.id,
        None => {
            categories::create_with_id(
                conn,
                &seed.category.id,
                &CreateCategoryInput {
                    name: seed.category.name,
                    enter_todo: seed.category.enter_todo,
                    broadcast: seed.category.broadcast,
                },
            )?
            .id
        }
    };
    rules::create_with_id(
        conn,
        &seed.id,
        &CreateRuleInput {
            name: seed.name,
            category_id,
            tree: seed.tree.root,
            enabled: Some(seed.enabled),
            order: Some(seed.order),
        },
    )
    .map(Some)
}

fn mark(conn: &Connection, key: &str) -> Result<()> {
    if rules::set_seed_marker(conn, key)? {
        change_log::append(
            conn,
            "seed_markers",
            key,
            Op::Insert,
            &json!({"key": key}).to_string(),
        )?;
    }
    Ok(())
}
