use mc_shared::contacts::{
    Contact, ContactGroup, ContactResponse, CreateContact, CreateGroup, GroupResponse, List,
    UpdateContact, UpdateGroup,
};

use crate::net::{ApiClient, NetError, path_segment};

pub const CONTACTS: &str = "/api/contacts";
pub const GROUPS: &str = "/api/contacts/groups";

#[derive(Debug, Clone)]
pub enum Mutation {
    CreateContact(CreateContact),
    UpdateContact(String, UpdateContact),
    DeleteContact(String),
    CreateGroup(CreateGroup),
    UpdateGroup(String, UpdateGroup),
    DeleteGroup(String),
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub contacts: Vec<Contact>,
    pub groups: Vec<ContactGroup>,
}

pub async fn load(client: ApiClient) -> Result<Snapshot, String> {
    let result = tokio::try_join!(
        client.get_json::<List<Contact>>(CONTACTS),
        client.get_json::<List<ContactGroup>>(GROUPS)
    );
    result
        .map(|(people, groups)| Snapshot {
            contacts: people.items,
            groups: groups.items,
        })
        .map_err(error)
}

pub async fn apply(client: ApiClient, mutation: Mutation) -> Result<(), String> {
    let result = match mutation {
        Mutation::CreateContact(body) => client
            .post_json::<_, ContactResponse>(CONTACTS, &body)
            .await
            .map(|_| ()),
        Mutation::UpdateContact(id, body) => client
            .patch_json::<_, ContactResponse>(&path(CONTACTS, &id), &body)
            .await
            .map(|_| ()),
        Mutation::CreateGroup(body) => client
            .post_json::<_, GroupResponse>(GROUPS, &body)
            .await
            .map(|_| ()),
        Mutation::UpdateGroup(id, body) => client
            .patch_json::<_, GroupResponse>(&path(GROUPS, &id), &body)
            .await
            .map(|_| ()),
        Mutation::DeleteContact(id) => client
            .delete_json::<serde_json::Value>(&path(CONTACTS, &id))
            .await
            .map(|_| ()),
        Mutation::DeleteGroup(id) => client
            .delete_json::<serde_json::Value>(&path(GROUPS, &id))
            .await
            .map(|_| ()),
    };
    result.map_err(error)
}

fn path(base: &str, id: &str) -> String {
    format!("{base}/{}", path_segment(id))
}
fn error(error: NetError) -> String {
    error.user_message().to_owned()
}
