use super::*;
use crate::net::{ConnectionState, NetEvent};
use crate::pages::{onboarding, settings, tasks, timeline};
use mc_shared::domain::InitState;
use mc_shared::events::{ErrorEventData, ResyncEventData, ResyncReason, ServerEvent};

fn deliver(app: &mut McApp, message: live::Message) -> Task<Message> {
    app.update(Message::Live(0, Box::new(message)))
}

fn shell(first_run: bool) -> McApp {
    McApp::new(Page::Inbox, Live::new(true, first_run))
}

#[test]
fn every_page_has_a_unique_id_and_a_cjk_title() {
    let mut ids: Vec<_> = Page::NAV
        .into_iter()
        .chain(Page::MORE)
        .map(Page::id)
        .collect();
    ids.sort_unstable();
    ids.dedup();
    assert_eq!(ids.len(), Page::ALL.len());
    for page in Page::ALL {
        assert_eq!(Page::from_id(page.id()), Some(page));
        assert!(page.title().chars().any(|character| character > '\u{4e00}'));
        assert_eq!(page.glyph().chars().count(), 1);
    }
    assert_eq!(Page::from_id("INBOX"), Some(Page::Inbox));
    assert_eq!(Page::from_id("nope"), None);
}

#[test]
fn initial_state_only_opens_wizard_for_an_uninitialized_profile() {
    for (completed, skipped, route) in [
        (false, false, Page::Onboarding),
        (true, false, Page::Inbox),
        (false, true, Page::Inbox),
    ] {
        let mut app = shell(true);
        let _ = deliver(
            &mut app,
            live::Message::Onboarding(onboarding::Message::Loaded(Ok(InitState {
                completed,
                skipped,
            }))),
        );
        assert_eq!(app.page, route);
    }
}

#[test]
fn a_failed_first_run_read_is_not_treated_as_a_new_profile() {
    let mut app = shell(true);
    let _ = deliver(
        &mut app,
        live::Message::Onboarding(onboarding::Message::Loaded(Err("HTTP 500".into()))),
    );
    assert_eq!(app.page, Page::Inbox);
    assert_eq!(app.toasts.len(), 1);
    let _ = deliver(
        &mut app,
        live::Message::Onboarding(onboarding::Message::Loaded(Ok(InitState {
            completed: false,
            skipped: false,
        }))),
    );
    assert_eq!(app.page, Page::Onboarding);
}

#[test]
fn settings_reopens_the_wizard_and_a_persisted_skip_returns_to_inbox() {
    let mut app = shell(false);
    let _ = app.update(Message::Navigate(Page::Settings));
    let _ = deliver(
        &mut app,
        live::Message::Settings(settings::Message::OpenOnboarding),
    );
    assert_eq!(app.page, Page::Onboarding);
    let _ = deliver(
        &mut app,
        live::Message::Onboarding(onboarding::Message::SkipSaved(Ok(InitState {
            completed: false,
            skipped: true,
        }))),
    );
    assert_eq!(app.page, Page::Inbox);
    assert!(app.title().contains(Page::Inbox.title()));
}

#[test]
fn task_and_timeline_handoffs_change_the_real_route() {
    let mut app = shell(false);
    let _ = app.update(Message::Navigate(Page::Tasks));
    let _ = deliver(&mut app, live::Message::Tasks(tasks::Message::OpenTimeline));
    assert_eq!(app.page, Page::Timeline);
    let _ = deliver(
        &mut app,
        live::Message::Timeline(timeline::Message::OpenTasks),
    );
    assert_eq!(app.page, Page::Tasks);
}

#[test]
fn live_network_status_only_turns_online_after_ready() {
    let mut app = shell(false);
    for (state, online) in [
        (ConnectionState::Connecting, false),
        (ConnectionState::Connected, true),
        (
            ConnectionState::Reconnecting {
                attempt: 2,
                delay: Duration::from_secs(5),
            },
            false,
        ),
        (
            ConnectionState::Unauthorized {
                message: "令牌失效".into(),
            },
            false,
        ),
    ] {
        let _ = app.update(Message::Network(0, NetEvent::State(state)));
        assert_eq!(app.live.online(), online);
    }
}

#[test]
fn messages_from_an_old_connection_are_ignored() {
    let mut app = shell(false);
    let _ = app.update(Message::Network(
        1,
        NetEvent::State(ConnectionState::Connected),
    ));
    assert!(!app.live.online());
}

#[test]
fn a_replay_gap_is_silent_but_a_background_error_surfaces() {
    let mut app = shell(false);
    let _ = app.update(Message::Network(
        0,
        NetEvent::Server(ServerEvent::Resync(ResyncEventData {
            reason: ResyncReason::Epoch,
        })),
    ));
    assert!(app.toasts.is_empty());
    let _ = app.update(Message::Network(
        0,
        NetEvent::Server(ServerEvent::Error(ErrorEventData {
            message: "提取失败".into(),
        })),
    ));
    assert_eq!(
        app.toasts.iter().next().map(|toast| toast.severity),
        Some(Severity::Danger)
    );
    let _ = app.update(Message::Tick(Instant::now() + Duration::from_secs(120)));
    assert!(app.toasts.is_empty());
}

#[test]
fn split_opens_the_inspector_once_and_the_last_pane_cannot_be_closed() {
    let mut app = shell(false);
    let _ = app.update(Message::PaneClosed(app.panes.panes()[0]));
    assert_eq!(app.panes.len(), 1);
    let _ = app.update(Message::PaneSplit);
    let _ = app.update(Message::PaneSplit);
    assert_eq!(app.panes.len(), 2);
    assert_eq!(app.toasts.len(), 2);
}
