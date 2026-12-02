//! Native local address book over the frozen contacts API.

mod screen;
mod transport;

use iced::Task;
use mc_shared::contacts::{CreateContact, CreateGroup, UpdateContact, UpdateGroup};

use crate::net::ApiClient;
use transport::{Mutation, Snapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Contacts,
    Groups,
}

#[derive(Debug, Clone)]
pub enum Message {
    Reload,
    Loaded(Result<Snapshot, String>),
    Switch(Tab),
    New,
    Edit(String),
    Name(String),
    Addresses(String),
    Member(String, bool),
    Save,
    RequestDelete,
    CancelDelete,
    Delete,
    Mutated(Result<(), String>),
}

#[derive(Default)]
struct Form {
    id: Option<String>,
    name: String,
    addresses: String,
    members: Vec<String>,
    confirm_delete: bool,
}

pub struct AddressBook {
    client: Option<ApiClient>,
    snapshot: Snapshot,
    tab: Tab,
    form: Option<Form>,
    busy: bool,
    status: Option<Result<&'static str, String>>,
}

impl AddressBook {
    pub fn new(client: Option<ApiClient>) -> Self {
        Self {
            client,
            snapshot: Snapshot::default(),
            tab: Tab::Contacts,
            form: None,
            busy: false,
            status: None,
        }
    }

    pub fn load(&mut self) -> Task<Message> {
        if self.busy {
            return Task::none();
        }
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        self.busy = true;
        Task::perform(transport::load(client), Message::Loaded)
    }

    pub fn update(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Loaded(result) => {
                self.busy = false;
                match result {
                    Ok(snapshot) => {
                        self.snapshot = snapshot;
                        if matches!(self.status, Some(Err(_))) {
                            self.status = None;
                        }
                    }
                    Err(error) => self.status = Some(Err(error)),
                }
            }
            Message::Mutated(result) => {
                self.busy = false;
                match result {
                    Ok(()) => {
                        self.form = None;
                        self.status = Some(Ok("地址簿已更新"));
                        return self.load();
                    }
                    Err(error) => self.status = Some(Err(error)),
                }
            }
            _ if self.busy => {}
            Message::Reload => return self.load(),
            Message::Switch(tab) => {
                self.tab = tab;
                self.form = None;
                self.status = None;
            }
            Message::New => {
                self.form = Some(Form::default());
                self.status = None;
            }
            Message::Edit(id) => {
                self.form = self.edit(&id);
                self.status = None;
            }
            Message::Name(name) => {
                if let Some(form) = &mut self.form {
                    form.name = name;
                }
            }
            Message::Addresses(addresses) => {
                if let Some(form) = &mut self.form {
                    form.addresses = addresses;
                }
            }
            Message::Member(id, checked) => {
                if let Some(form) = &mut self.form {
                    if checked {
                        if !form.members.contains(&id) {
                            form.members.push(id);
                        }
                    } else {
                        form.members.retain(|member| member != &id);
                    }
                }
            }
            Message::RequestDelete => {
                if let Some(form) = &mut self.form {
                    form.confirm_delete = true;
                }
            }
            Message::CancelDelete => {
                if let Some(form) = &mut self.form {
                    form.confirm_delete = false;
                }
            }
            Message::Save => {
                if let Some(form) = &self.form {
                    let name = form.name.trim().to_owned();
                    let addresses = form
                        .addresses
                        .split([',', ';', '，', '；', '\n'])
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_owned)
                        .collect::<Vec<_>>();
                    if name.is_empty() || (self.tab == Tab::Contacts && addresses.is_empty()) {
                        self.status = Some(Err("请填写名称和所需邮箱。".to_owned()));
                    } else {
                        let request = match (self.tab, &form.id) {
                            (Tab::Contacts, None) => Mutation::CreateContact(CreateContact {
                                name,
                                emails: addresses,
                            }),
                            (Tab::Contacts, Some(id)) => Mutation::UpdateContact(
                                id.clone(),
                                UpdateContact {
                                    name: Some(name),
                                    emails: Some(addresses),
                                },
                            ),
                            (Tab::Groups, None) => Mutation::CreateGroup(CreateGroup {
                                name,
                                contact_ids: form.members.clone(),
                            }),
                            (Tab::Groups, Some(id)) => Mutation::UpdateGroup(
                                id.clone(),
                                UpdateGroup {
                                    name: Some(name),
                                    contact_ids: Some(form.members.clone()),
                                },
                            ),
                        };
                        return self.mutate(request);
                    }
                }
            }
            Message::Delete => {
                if let Some(form) = &self.form
                    && form.confirm_delete
                    && let Some(id) = &form.id
                {
                    let request = match self.tab {
                        Tab::Contacts => Mutation::DeleteContact(id.clone()),
                        Tab::Groups => Mutation::DeleteGroup(id.clone()),
                    };
                    return self.mutate(request);
                }
            }
        }
        Task::none()
    }

    fn edit(&self, id: &str) -> Option<Form> {
        match self.tab {
            Tab::Contacts => self
                .snapshot
                .contacts
                .iter()
                .find(|person| person.id == id)
                .map(|person| Form {
                    id: Some(person.id.clone()),
                    name: person.name.clone(),
                    addresses: person.emails.join(", "),
                    ..Form::default()
                }),
            Tab::Groups => self
                .snapshot
                .groups
                .iter()
                .find(|group| group.id == id)
                .map(|group| Form {
                    id: Some(group.id.clone()),
                    name: group.name.clone(),
                    members: group.contact_ids.clone(),
                    ..Form::default()
                }),
        }
    }

    fn mutate(&mut self, request: Mutation) -> Task<Message> {
        let Some(client) = self.client.clone() else {
            return Task::none();
        };
        self.busy = true;
        self.status = None;
        Task::perform(transport::apply(client, request), Message::Mutated)
    }
}
