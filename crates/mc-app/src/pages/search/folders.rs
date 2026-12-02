use iced::Task;
use mc_shared::api::m2_folders::{FolderDetails, FolderView};

use super::{Message, SearchPage};
use crate::net::path_segment;

impl SearchPage {
    pub(super) fn load_folder_choices(&mut self) -> Task<Message> {
        let Some((client, account)) = self.client.clone().zip(self.query.account_id.clone()) else {
            self.folder_choices.clear();
            return Task::none();
        };
        let path = format!(
            "/api/folders?accountId={}&details=1",
            path_segment(&account)
        );
        Task::perform(
            async move {
                client
                    .get_json::<FolderDetails>(&path)
                    .await
                    .map(|reply| reply.items)
            },
            move |result| Message::Folders(account.clone(), result),
        )
    }

    pub(super) fn accept_folders(
        &mut self,
        account: &str,
        result: Result<Vec<FolderView>, crate::net::NetError>,
    ) {
        if self.query.account_id.as_deref() == Some(account)
            && let Ok(rows) = result
        {
            self.folder_choices = rows;
        }
    }
}
