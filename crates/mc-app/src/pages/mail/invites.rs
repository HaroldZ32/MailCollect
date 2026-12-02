use iced::widget::{button, column, container, row, text};
use iced::{Element, Length, Task};
use mc_shared::calendar::{InviteView, Items, Receipt, ReplyStatus, Respond, Response};

use super::{Mailbox, Message, path_segment};
use crate::{net::NetError, theme};

#[derive(Debug, Clone)]
pub enum Event {
    Loaded(u64, Result<Items<InviteView>, NetError>),
    Reply(String, ReplyStatus),
    Replied(u64, Box<Result<Receipt, NetError>>),
}

#[derive(Default)]
pub(super) struct Invites {
    revision: u64,
    items: Vec<InviteView>,
    busy: bool,
    notice: Option<String>,
}

impl Mailbox {
    pub(super) fn load_invites(&mut self, new_message: bool) -> Task<Message> {
        if new_message {
            self.invites.items.clear();
            self.invites.notice = None;
            self.invites.busy = false;
        }
        // A refresh cannot invalidate the token of an RSVP in flight.
        if self.invites.busy {
            return Task::none();
        }
        let (Some(client), Some(id)) = (self.client.clone(), self.reader.id()) else {
            return Task::none();
        };
        self.invites.revision = self.invites.revision.wrapping_add(1);
        let revision = self.invites.revision;
        let path = format!("/api/invites?messageId={}", path_segment(id));
        Task::perform(async move { client.get_json(&path).await }, move |result| {
            Message::Invites(Box::new(Event::Loaded(revision, result)))
        })
    }

    pub(super) fn update_invites(&mut self, event: Event) -> Task<Message> {
        match event {
            Event::Loaded(revision, result) if revision == self.invites.revision => match result {
                Ok(items) => self.invites.items = items.items,
                Err(error) => {
                    tracing::debug!(reason=%error.user_message(),"cannot load invitation projection")
                }
            },
            Event::Reply(id, status) => {
                let Some(client) = self.client.clone() else {
                    return Task::none();
                };
                let Some(invite) = self
                    .invites
                    .items
                    .iter()
                    .find(|invite| invite.id == id && invite.actionable)
                else {
                    return Task::none();
                };
                if self.invites.busy {
                    return Task::none();
                }
                let path = format!("/api/invites/{}/respond", path_segment(&id));
                let input = Respond {
                    status,
                    revision: invite.revision.clone(),
                };
                self.invites.revision = self.invites.revision.wrapping_add(1);
                self.invites.busy = true;
                let revision = self.invites.revision;
                return Task::perform(
                    async move { client.post_json(&path, &input).await },
                    move |result| {
                        Message::Invites(Box::new(Event::Replied(revision, Box::new(result))))
                    },
                );
            }
            Event::Replied(revision, result) if revision == self.invites.revision => {
                self.invites.busy = false;
                self.invites.notice = Some(match *result {
                    Ok(receipt) => {
                        if let Some(slot) = self
                            .invites
                            .items
                            .iter_mut()
                            .find(|invite| invite.id == receipt.invite.id)
                        {
                            *slot = receipt.invite;
                        }
                        "答复已加入发件箱".to_owned()
                    }
                    Err(error) => error.user_message().to_owned(),
                });
                return self.load_invites(false);
            }
            Event::Loaded(..) | Event::Replied(..) => {}
        }
        Task::none()
    }

    pub(super) fn invites_view(&self) -> Element<'_, Message> {
        let mut list = column![].spacing(6);
        for invite in &self.invites.items {
            let status = match invite.response {
                Response::Pending => "待答复",
                Response::Accepted => "已接受",
                Response::Tentative => "暂定",
                Response::Declined => "已拒绝",
                Response::Cancelled => "已取消",
            };
            let enabled = invite.actionable && !self.invites.busy && self.online;
            let mut card = column![
                row![
                    text(&invite.title).size(16).width(Length::Fill),
                    text(status).size(13)
                ]
                .spacing(8),
                text(format!(
                    "{} · {} 至 {} ({})",
                    invite.organizer, invite.time.start, invite.time.end, invite.time.timezone
                ))
                .size(12)
            ]
            .spacing(5);
            if invite.actionable {
                let mut actions = row![].spacing(6);
                for (status, label) in [
                    (ReplyStatus::Accepted, "接受并加入日历"),
                    (ReplyStatus::Tentative, "暂定"),
                    (ReplyStatus::Declined, "拒绝"),
                ] {
                    actions =
                        actions.push(button(label).style(theme::ghost_button).on_press_maybe(
                            enabled.then(|| {
                                Message::Invites(Box::new(Event::Reply(invite.id.clone(), status)))
                            }),
                        ));
                }
                card = card.push(actions);
            }
            list = list.push(
                container(card)
                    .style(theme::card_style)
                    .padding(10)
                    .width(Length::Fill),
            );
        }
        if let Some(notice) = &self.invites.notice {
            list = list.push(text(notice).size(12));
        }
        list.into()
    }
}
