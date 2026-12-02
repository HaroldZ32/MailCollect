use std::fmt;

use iced::widget::{button, column, container, pick_list, row, scrollable, text, text_input};
use iced::{Element, Fill};

use mc_shared::search::{SearchFallback, SearchSource};

use super::{Facet, Field, Message, SearchPage};
use crate::theme::{card_style, ghost_button, primary_button};

#[derive(Debug, Clone)]
struct Choice {
    id: String,
    label: String,
    selected_label: String,
}

impl PartialEq for Choice {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id
    }
}

impl fmt::Display for Choice {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.label)
    }
}

impl SearchPage {
    pub fn view(&self) -> Element<'_, Message> {
        let search = row![
            self.input(
                Field::Query,
                "搜索主题、发件人或正文",
                self.query.q.as_deref()
            ),
            button(text("搜索"))
                .style(primary_button)
                .on_press(Message::Submit),
            button(text("清除筛选"))
                .style(ghost_button)
                .on_press(Message::Reset),
        ]
        .spacing(8);
        let scope = row![
            self.facet(Facet::Account, "邮箱", self.query.account_id.as_deref()),
            self.facet(Facet::Folder, "文件夹", self.query.folder_id.as_deref()),
            self.facet(Facet::Person, "发件人", self.query.person.as_deref()),
        ]
        .spacing(8);
        let chosen_date = self
            .query
            .from_date
            .as_deref()
            .filter(|_| self.query.from_date == self.query.to_date);
        let dates = row![
            self.facet(Facet::Date, "发送日期（档案时区）", chosen_date),
            self.input(
                Field::From,
                "起始日 YYYY-MM-DD",
                self.query.from_date.as_deref()
            ),
            self.input(
                Field::To,
                "结束日 YYYY-MM-DD",
                self.query.to_date.as_deref()
            ),
        ]
        .spacing(8);
        let remote = self.query.source == Some(SearchSource::Server);
        let source = row![
            button(text("本地索引"))
                .style(if remote { ghost_button } else { primary_button })
                .on_press_maybe(remote.then_some(Message::Source(SearchSource::Local))),
            button(text("服务器搜索"))
                .style(if remote { primary_button } else { ghost_button })
                .on_press_maybe(
                    (!remote && self.query.account_id.is_some())
                        .then_some(Message::Source(SearchSource::Server))
                ),
            button(text("同步邮箱"))
                .style(ghost_button)
                .on_press_maybe(self.query.account_id.is_some().then_some(Message::Sync)),
        ]
        .spacing(8);
        let mut body = column![search, scope, dates, source]
            .spacing(10)
            .height(Fill);
        if let Some(error) = &self.accounts_error {
            body = body.push(text(format!("邮箱列表加载失败。{error}")).size(14));
        }
        if let Some(error) = &self.error {
            body = body.push(text(error).size(14));
        }
        if let Some(notice) = &self.sync_notice {
            body = body.push(text(notice).size(13));
        }
        if self.pending {
            body = body.push(text("搜索中…").size(14));
        }
        if let Some(page) = &self.page {
            if !self.pending {
                let label = match (page.source, page.fallback.flatten()) {
                    (Some(SearchSource::Server), _) => "结果来源：服务器搜索",
                    (_, Some(SearchFallback::Unsupported)) => {
                        "结果来源：本地索引 · 服务端不支持此搜索"
                    }
                    (_, Some(SearchFallback::Unavailable)) => {
                        "结果来源：本地索引 · 邮件服务器暂不可用"
                    }
                    (_, Some(SearchFallback::Timeout)) => "结果来源：本地索引 · 服务器搜索超时",
                    (_, Some(SearchFallback::Incomplete)) => {
                        "结果来源：本地索引 · 服务器结果不完整"
                    }
                    (_, None) => "结果来源：本地索引",
                };
                body = body.push(text(label).size(13));
            }
            if !page.items.is_empty() {
                let rows = page.items.iter().fold(column![].spacing(6), |rows, item| {
                    let heading = if item.subject.is_empty() {
                        "（无主题）"
                    } else {
                        &item.subject
                    };
                    let sender = item.from_name.as_deref().unwrap_or(&item.from_email);
                    let date = item.sent_at.split('T').next().unwrap_or(&item.sent_at);
                    let metadata = format!(
                        "{} · {} · {sender} · {date}",
                        self.account_name(&item.account_id),
                        item.folder
                    );
                    rows.push(
                        button(
                            column![
                                text(heading).size(16),
                                text(metadata).size(13),
                                text(&item.snippet).size(14)
                            ]
                            .spacing(3),
                        )
                        .style(ghost_button)
                        .width(Fill)
                        .on_press(Message::Open(
                            item.id.clone(),
                            item.source == Some(mc_shared::api::MessageSource::LocalEml),
                        )),
                    )
                });
                body = body.push(scrollable(rows).height(Fill).width(Fill));
            } else if self.error.is_none() && !self.pending {
                body = body.push(text("没有符合条件的邮件"));
            }
        }
        if self.can_page() {
            body = body.push(
                button(text("加载更多"))
                    .style(ghost_button)
                    .on_press(Message::More),
            );
        }
        container(body)
            .style(card_style)
            .padding(16)
            .width(Fill)
            .height(Fill)
            .into()
    }

    fn input(
        &self,
        field: Field,
        label: &'static str,
        value: Option<&str>,
    ) -> Element<'_, Message> {
        text_input(label, value.unwrap_or_default())
            .width(Fill)
            .on_input(move |value| Message::Edit(field, value))
            .on_submit(Message::Submit)
            .into()
    }

    fn facet(
        &self,
        facet: Facet,
        label: &'static str,
        selected_id: Option<&str>,
    ) -> Element<'_, Message> {
        let mut choices = vec![choice("", "全部")];
        match facet {
            Facet::Account => choices.extend(
                self.accounts
                    .iter()
                    .map(|account| choice(&account.id, &account.label)),
            ),
            Facet::Folder => {
                if let Some(page) = &self.page {
                    choices.extend(
                        page.facets
                            .folders
                            .iter()
                            .filter(|folder| {
                                self.query
                                    .account_id
                                    .as_ref()
                                    .is_none_or(|account| account == &folder.account_id)
                            })
                            .map(|folder| {
                                counted_choice(
                                    &folder.folder_id,
                                    format!(
                                        "{} / {}",
                                        self.account_name(&folder.account_id),
                                        folder.path
                                    ),
                                    folder.count,
                                )
                            }),
                    );
                }
                for folder in &self.folder_choices {
                    if !choices.iter().any(|choice| choice.id == folder.id) {
                        choices.push(choice(&folder.id, &folder.path));
                    }
                }
            }
            Facet::Person => {
                if let Some(page) = &self.page {
                    choices.extend(page.facets.people.iter().map(|person| {
                        counted_choice(&person.email, person.email.clone(), person.count)
                    }));
                }
            }
            Facet::Date => {
                if let Some(page) = &self.page {
                    choices.extend(
                        page.facets
                            .dates
                            .iter()
                            .map(|day| counted_choice(&day.date, day.date.clone(), day.count)),
                    );
                }
            }
        }
        let selected_id = selected_id.unwrap_or_default();
        let mut selected = choices
            .iter()
            .find(|choice| choice.id == selected_id)
            .cloned()
            .unwrap_or_else(|| {
                let label = match facet {
                    Facet::Folder => self.folder_label.as_deref().unwrap_or(selected_id),
                    _ => selected_id,
                };
                choice(selected_id, label)
            });
        selected.label.clone_from(&selected.selected_label);
        if !choices.contains(&selected) {
            choices.push(selected.clone());
        }
        column![
            text(label).size(13),
            pick_list(choices, Some(selected), move |item| Message::Select(
                facet,
                item.id,
                item.selected_label
            ))
            .width(Fill)
        ]
        .spacing(4)
        .width(Fill)
        .into()
    }

    fn account_name<'a>(&'a self, id: &'a str) -> &'a str {
        self.accounts
            .iter()
            .find(|account| account.id == id)
            .map_or(id, |account| account.label.as_str())
    }
}

fn choice(id: &str, label: impl Into<String>) -> Choice {
    let label = label.into();
    Choice {
        id: id.to_owned(),
        selected_label: label.clone(),
        label,
    }
}

fn counted_choice(id: &str, selected_label: String, count: u64) -> Choice {
    Choice {
        id: id.to_owned(),
        label: format!("{selected_label} ({count})"),
        selected_label,
    }
}
