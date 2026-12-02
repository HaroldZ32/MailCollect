use iced::widget::{button, column, image, row, text};
use iced::{Element, Length, Task};
use mc_shared::api::RemoteContentDefault as Action;
use mc_shared::remote_content::{
    ExceptionInput, Plan, Policy, RemovedException, Resource, SavedException, Scope,
};

use super::Message as ReaderMessage;
use crate::net::{ApiClient, NetError, path_segment};
use crate::theme::{self};

mod transport;

const POLICY: &str = "/api/settings/remote-content";

#[derive(Clone)]
pub struct Context {
    pub account: String,
    pub message: String,
    pub sender: String,
}

#[derive(Debug, Clone)]
pub enum Message {
    Ready(u64, Result<Box<(Policy, Plan)>, NetError>),
    Downloaded(u64, String, Result<image::Handle, transport::ImageError>),
    Set(Scope, String, Action),
    Remove(String),
    Changed(Result<String, NetError>),
    Retry,
}

#[derive(Default)]
pub struct Images {
    epoch: u64,
    refreshing_revision: Option<String>,
    pending: Option<iced::task::Handle>,
    plan: Option<Plan>,
    policy: Option<Policy>,
    loaded: Vec<(String, image::Handle)>,
    error: Option<String>,
}

impl Images {
    pub fn clear(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.pending = None;
        self.refreshing_revision = None;
        self.plan = None;
        self.policy = None;
        self.loaded.clear();
        self.error = None;
    }

    pub fn refresh(&mut self, client: ApiClient, context: Context) -> Task<Message> {
        self.clear();
        let epoch = self.epoch;
        let path = format!(
            "/api/messages/{}/remote-content",
            path_segment(&context.message)
        );
        self.track(Task::perform(
            async move {
                let policy: Policy = client.get_json(POLICY).await?;
                let plan: Plan = client.get_json(&path).await?;
                Ok(Box::new((policy, plan)))
            },
            move |result| Message::Ready(epoch, result),
        ))
    }

    pub fn revision_changed(
        &mut self,
        client: ApiClient,
        context: Context,
        revision: String,
    ) -> Task<Message> {
        if self.refreshing_revision.as_ref() == Some(&revision)
            || self
                .plan
                .as_ref()
                .is_some_and(|plan| plan.revision == revision)
        {
            return Task::none();
        }
        let refresh = self.refresh(client, context);
        self.refreshing_revision = Some(revision);
        refresh
    }

    fn track(&mut self, work: Task<Message>) -> Task<Message> {
        let (work, cancel) = work.abortable();
        self.pending = Some(cancel.abort_on_drop());
        work
    }

    pub fn update(
        &mut self,
        message: Message,
        client: ApiClient,
        context: Context,
    ) -> Task<Message> {
        match message {
            Message::Ready(epoch, result) if epoch == self.epoch => {
                self.refreshing_revision = None;
                let (policy, plan) = match result {
                    Ok(result) if result.0.revision == result.1.revision => *result,
                    _ => {
                        self.error = Some("无法确认当前授权，远程图片保持阻止。".to_owned());
                        return Task::none();
                    }
                };
                let downloads = Task::batch(
                    plan.resources
                        .iter()
                        .filter(|resource| {
                            policy.permits(
                                &context.account,
                                &context.message,
                                &context.sender,
                                &resource.origin,
                            )
                        })
                        .take(mc_shared::remote_content::MAX_RESOURCES)
                        .map(|resource| {
                            let client = client.clone();
                            let revision = plan.revision.clone();
                            let resource = resource.clone();
                            Task::perform(
                                async move { download(&client, &revision, resource).await },
                                move |(id, result)| Message::Downloaded(epoch, id, result),
                            )
                        })
                        .collect::<Vec<_>>(),
                );
                self.policy = Some(policy);
                self.plan = Some(plan);
                self.track(downloads)
            }
            Message::Downloaded(epoch, id, result) if epoch == self.epoch => {
                match result {
                    Ok(pixels) => self.loaded.push((id, pixels)),
                    Err(transport::ImageError::Revision) => {
                        self.clear();
                        self.error = Some("授权已变化，远程图片保持阻止。".to_owned());
                    }
                    Err(error) => self.error = Some(format!("一张远程图片无法显示。{error}。")),
                }
                Task::none()
            }
            Message::Set(scope, key, action) if self.policy.is_some() => {
                let input = ExceptionInput {
                    scope,
                    key,
                    action,
                    account_id: context.account,
                };
                self.clear();
                Task::perform(
                    async move {
                        client
                            .put_json::<_, SavedException>(POLICY, &input)
                            .await
                            .map(|saved| saved.revision)
                    },
                    Message::Changed,
                )
            }
            Message::Remove(id) if self.policy.is_some() => {
                let path = format!("{POLICY}/{}", path_segment(&id));
                self.clear();
                Task::perform(
                    async move {
                        client
                            .delete_json::<RemovedException>(&path)
                            .await
                            .map(|removed| removed.revision)
                    },
                    Message::Changed,
                )
            }
            Message::Retry => self.refresh(client, context),
            Message::Changed(Ok(revision)) => self.revision_changed(client, context, revision),
            Message::Changed(Err(_)) => {
                self.clear();
                self.error = Some("无法保存授权。远程图片保持阻止。".to_owned());
                Task::none()
            }
            Message::Ready(..)
            | Message::Downloaded(..)
            | Message::Set(..)
            | Message::Remove(_) => Task::none(),
        }
    }

    pub fn label(&self) -> &'static str {
        if self.loaded.is_empty() {
            "远程内容已阻止"
        } else {
            "正在显示已授权的远程图片"
        }
    }

    pub fn view(&self, context: &Context) -> Element<'_, ReaderMessage> {
        let mut view = column![].spacing(8);
        if let Some(error) = &self.error {
            view =
                view.push(row![text(error).size(12), control("重试", Message::Retry)].spacing(8));
        }
        if let (Some(plan), Some(policy)) = (&self.plan, &self.policy) {
            let origins = plan
                .blocked_origins
                .iter()
                .map(String::as_str)
                .chain(
                    plan.resources
                        .iter()
                        .map(|resource| resource.origin.as_str()),
                )
                .collect::<std::collections::BTreeSet<_>>();
            if !origins.is_empty() {
                view = view.push(text("远程图片授权").size(13).color(theme::tokens().text));
                view = view.push(scope_controls(
                    policy,
                    context,
                    Scope::Message,
                    &context.message,
                    "此邮件",
                ));
                view = view.push(scope_controls(
                    policy,
                    context,
                    Scope::Sender,
                    &context.sender,
                    "此发件人",
                ));
                for origin in origins {
                    view = view.push(scope_controls(policy, context, Scope::Site, origin, origin));
                    for (_, pixels) in plan
                        .resources
                        .iter()
                        .filter(|resource| resource.origin == origin)
                        .filter_map(|resource| {
                            self.loaded.iter().find(|(id, _)| id == &resource.id)
                        })
                    {
                        view = view.push(
                            image(pixels.clone())
                                .width(Length::Shrink)
                                .height(Length::Fixed(220.0)),
                        );
                    }
                }
            }
        }
        view.into()
    }
}

async fn download(
    client: &ApiClient,
    revision: &str,
    resource: Resource,
) -> (String, Result<image::Handle, transport::ImageError>) {
    let result = transport::download(client, revision, &resource)
        .await
        .map(|pixels| image::Handle::from_rgba(pixels.width, pixels.height, pixels.rgba));
    (resource.id, result)
}

fn scope_controls<'a>(
    policy: &Policy,
    context: &Context,
    scope: Scope,
    key: &str,
    label: &str,
) -> Element<'a, ReaderMessage> {
    let exception = policy.exceptions.iter().find(|record| {
        let rule = &record.policy;
        rule.account_id == context.account
            && rule.scope == scope
            && if scope == Scope::Sender {
                rule.key.eq_ignore_ascii_case(key)
            } else {
                rule.key == key
            }
    });
    let state = match exception.map(|record| record.policy.action) {
        Some(Action::Allow) => "允许",
        Some(Action::Block) => "阻止",
        None => "继承",
    };
    let mut line = row![
        text(format!("{label} · {state}"))
            .size(12)
            .width(Length::Fill),
        control("允许", Message::Set(scope, key.to_owned(), Action::Allow)),
        control("阻止", Message::Set(scope, key.to_owned(), Action::Block)),
    ]
    .spacing(8)
    .align_y(iced::Center);
    if let Some(record) = exception {
        line = line.push(control("撤销例外", Message::Remove(record.id.clone())));
    }
    line.into()
}

fn control(label: &'static str, message: Message) -> Element<'static, ReaderMessage> {
    button(text(label).size(12))
        .style(theme::ghost_button)
        .on_press(ReaderMessage::Remote(message))
        .into()
}

#[cfg(test)]
mod tests;
