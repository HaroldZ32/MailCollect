use std::sync::Arc;
use std::time::Instant;

use iced::Task;
use mc_shared::api::{SaveDraftInput, SaveDraftResponse, SendMessageInput, SendMessageResponse};
use tokio::sync::{Mutex, watch};

use super::{Message, save_draft, send_message};
use crate::net::ApiClient;

pub(super) struct DraftWrites {
    revision: watch::Sender<u64>,
    writes: Arc<Mutex<()>>,
}

impl Default for DraftWrites {
    fn default() -> Self {
        let (revision, _) = watch::channel(0);
        Self {
            revision,
            writes: Arc::default(),
        }
    }
}

impl DraftWrites {
    pub(super) fn invalidate(&self, generation: u64) {
        self.revision.send_replace(generation);
    }

    pub(super) fn save(
        &self,
        generation: u64,
        deadline: Instant,
        client: ApiClient,
        input: SaveDraftInput,
    ) -> Task<Message> {
        let pending = PendingSave {
            generation,
            deadline,
            revision: self.revision.subscribe(),
            writes: Arc::clone(&self.writes),
        };
        Task::future(pending.run(client, input)).then(move |result| {
            result.map_or_else(Task::none, |result| {
                Task::done(Message::DraftSaved(generation, result))
            })
        })
    }

    pub(super) fn send(
        &self,
        client: ApiClient,
        input: SendMessageInput,
    ) -> impl Future<Output = Result<SendMessageResponse, String>> + 'static {
        let writes = Arc::clone(&self.writes);
        async move {
            let _write = writes.lock().await;
            send_message(client, input).await
        }
    }
}

struct PendingSave {
    generation: u64,
    deadline: Instant,
    revision: watch::Receiver<u64>,
    writes: Arc<Mutex<()>>,
}

impl PendingSave {
    fn is_current(&self) -> bool {
        self.revision.has_changed().is_ok() && *self.revision.borrow() == self.generation
    }

    async fn run(
        mut self,
        client: ApiClient,
        input: SaveDraftInput,
    ) -> Option<Result<SaveDraftResponse, String>> {
        tokio::select! {
            _ = self.revision.wait_for(|latest| *latest != self.generation) => return None,
            () = tokio::time::sleep_until(self.deadline.into()) => {}
        }
        let _write = self.writes.lock().await;
        if !self.is_current() {
            return None;
        }
        Some(save_draft(client, input).await)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::net::NetConfig;

    fn snapshot() -> SaveDraftInput {
        SaveDraftInput {
            account_id: "sample-account".to_owned(),
            draft_id: Some("sample-draft".to_owned()),
            message: Default::default(),
        }
    }

    #[tokio::test]
    async fn the_current_snapshot_does_not_send_before_its_deadline() {
        let writes = DraftWrites::default();
        writes.invalidate(1);
        let deadline = Instant::now() + Duration::from_millis(35);
        let pending = PendingSave {
            generation: 1,
            deadline,
            revision: writes.revision.subscribe(),
            writes: Arc::clone(&writes.writes),
        };
        let client = ApiClient::new(NetConfig::local()).expect("local client");
        assert!(matches!(
            pending.run(client, snapshot()).await,
            Some(Err(_))
        ));
        assert!(Instant::now() >= deadline);
    }

    #[tokio::test]
    async fn a_superseded_snapshot_waiting_on_an_active_write_never_sends() {
        let writes = DraftWrites::default();
        writes.invalidate(1);
        let active = writes.writes.lock().await;
        let pending = PendingSave {
            generation: 1,
            deadline: Instant::now(),
            revision: writes.revision.subscribe(),
            writes: Arc::clone(&writes.writes),
        };
        let client = ApiClient::new(NetConfig::local()).expect("local client");
        let draft = tokio::spawn(pending.run(client, snapshot()));
        tokio::task::yield_now().await;
        writes.invalidate(2);
        drop(active);
        assert!(draft.await.expect("draft task joined").is_none());
    }
}
