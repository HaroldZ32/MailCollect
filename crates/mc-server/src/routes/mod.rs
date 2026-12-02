//! HTTP route table mounted by `app::router`.

pub mod accounts;
pub mod attachments;
pub mod calendar;
pub mod categories;
pub mod contacts;
pub mod drafts;
pub mod events;
pub mod extensions;
pub mod folders;
pub mod health;
pub mod io;
pub mod keys;
pub mod llm;
pub mod messages;
pub mod onboarding;
pub mod outbox;
pub mod print;
pub mod profile;
pub mod remote_content;
pub mod rules;
pub mod search;
pub mod send;
pub mod settings;
pub mod sync;
pub mod tasks;
pub mod themes;
pub mod views;

use axum::Router;

use crate::state::AppState;

/// Every route module contributes its own sub-router.
pub fn router() -> Router<AppState> {
    Router::new()
        .merge(accounts::router())
        .merge(attachments::router())
        .merge(calendar::router())
        .merge(categories::router())
        .merge(contacts::router())
        .merge(drafts::router())
        .merge(events::router())
        .merge(extensions::router())
        .merge(folders::router())
        .merge(health::router())
        .merge(io::router())
        .merge(keys::router())
        .merge(llm::router())
        .merge(messages::router())
        .merge(onboarding::router())
        .merge(outbox::router())
        .merge(print::router())
        .merge(profile::router())
        .merge(remote_content::router())
        .merge(rules::router())
        .merge(search::router())
        .merge(send::router())
        .merge(settings::router())
        .merge(sync::router())
        .merge(tasks::router())
        .merge(themes::router())
        .merge(views::router())
}
