use iced::Task;
use mc_shared::api::{
    MessageListItem, MessageSource, m2_mail_actions::BulkAction, m2_views::ViewRow,
};

use super::{Action, controls, quick};
use crate::pages::mail::{Mailbox, Message, path_segment};

impl Mailbox {
    pub fn clear_quick(&mut self) -> Task<Message> {
        self.update_quick(quick::Event::Clear)
    }

    pub fn archive_selected(&mut self) -> Task<Message> {
        if !self.online {
            return Task::none();
        }
        self.update_view_controls(controls::Event::Apply(BulkAction::Archive))
    }

    pub fn open_keyboard_target(&mut self) -> Task<Message> {
        let item = if self.m2.active.is_some() {
            self.m2
                .rows
                .iter()
                .flat_map(|row| self.row_items(row))
                .find(|item| self.m2.controls.is_selected(&item.id))
                .or_else(|| self.m2.rows.first().map(ViewRow::latest))
        } else {
            self.rows.first()
        };
        match item {
            Some(item) => self.open(item.id.clone(), is_local(item)),
            None => Task::none(),
        }
    }

    pub fn open_next_unread(&mut self) -> Task<Message> {
        let current = self.reader.id();
        if self.m2.active.is_none() {
            let start = self
                .rows
                .iter()
                .position(|item| Some(item.id.as_str()) == current)
                .map_or(0, |index| index + 1);
            return match self.rows.iter().skip(start).find(|item| !item.is_read) {
                Some(item) => self.open(item.id.clone(), is_local(item)),
                None => Task::none(),
            };
        }
        let thread = self.reader.thread_id();
        let start = self.m2.rows.iter().position(|row| match row {
            ViewRow::Message { message } => Some(message.id.as_str()) == current,
            ViewRow::Thread { id, latest, .. } => {
                Some(id.as_str()) == thread || Some(latest.id.as_str()) == current
            }
        });
        for (index, row) in self.m2.rows.iter().enumerate().skip(start.unwrap_or(0)) {
            let same = Some(index) == start;
            match row {
                ViewRow::Message { message } if !same && !message.is_read => {
                    return self.open(message.id.clone(), is_local(message));
                }
                ViewRow::Thread {
                    id, unread, latest, ..
                } if *unread > 0 => {
                    if let Some(Some(detail)) = self.m2.expanded.get(id) {
                        let skip = if same {
                            detail
                                .items
                                .iter()
                                .position(|item| Some(item.id.as_str()) == current)
                                .map_or(0, |index| index + 1)
                        } else {
                            0
                        };
                        if let Some(item) =
                            detail.items.iter().skip(skip).find(|item| !item.is_read)
                        {
                            return self.open(item.id.clone(), is_local(item));
                        }
                    } else if !same && *unread == 1 && !latest.is_read {
                        return self.open(latest.id.clone(), is_local(latest));
                    } else if !same || current != Some(latest.id.as_str()) {
                        return self.fetch_unread_members(id);
                    }
                }
                _ => {}
            }
        }
        if self.m2.cursor.is_some() && !self.m2.loading {
            self.m2.seeking_unread = true;
            return self.fetch_view(true);
        }
        Task::none()
    }

    fn row_items<'a>(&'a self, row: &'a ViewRow) -> impl Iterator<Item = &'a MessageListItem> {
        match row {
            ViewRow::Thread { id, .. } => self
                .m2
                .expanded
                .get(id)
                .and_then(Option::as_ref)
                .map_or_else(
                    || std::slice::from_ref(row.latest()),
                    |detail| detail.items.as_slice(),
                ),
            ViewRow::Message { message } => std::slice::from_ref(message),
        }
        .iter()
    }

    fn fetch_unread_members(&self, id: &str) -> Task<Message> {
        let (Some(client), Some(view)) = (self.client.clone(), &self.m2.active) else {
            return Task::none();
        };
        let path = format!(
            "/api/threads/{}?viewId={}&{}",
            path_segment(id),
            path_segment(&view.id),
            self.filter_path(None)
        );
        let epoch = self.m2.epoch;
        Task::perform(async move { client.get_json(&path).await }, move |result| {
            Message::Views(Action::NextMembers(epoch, result))
        })
    }
}

fn is_local(item: &MessageListItem) -> bool {
    item.source == Some(MessageSource::LocalEml)
}
