use std::collections::HashSet;

use async_imap::imap_proto::{MailboxDatum, Response, ResponseCode, Status};

use super::{
    ImapSource, MailError, MailFuture, ServerSearchHit, ServerSearchQuery, ServerSearchResult,
    client, search_string,
};

const OPERATION: &str = "IMAP 搜索邮件";

impl ImapSource {
    pub(super) fn search_candidates(
        &self,
        query: ServerSearchQuery,
    ) -> MailFuture<'_, ServerSearchResult> {
        let Some(folder) = query.folder_id else {
            return Box::pin(async { Ok(ServerSearchResult::Unsupported) });
        };
        let Ok(quoted) = search_string(&query.text) else {
            return Box::pin(async { Ok(ServerSearchResult::Unsupported) });
        };
        let (command, literal) = if query.text.is_ascii() {
            (
                format!("UID SEARCH OR SUBJECT {quoted} OR FROM {quoted} BODY {quoted}"),
                None,
            )
        } else {
            (
                format!("UID SEARCH CHARSET UTF-8 TEXT {{{}}}", query.text.len()),
                Some(query.text),
            )
        };
        let mut config = self.config.clone();
        config.timeout = config
            .timeout
            .min(query.timeout.max(std::time::Duration::from_millis(1)));
        config.retries = 0;
        let errors = config.clone();
        Box::pin(async move {
            client::run(
                &config,
                &self.password,
                self.tls.clone(),
                OPERATION,
                move |session| {
                    futures::executor::block_on(async {
                        let mailbox = session.examine(&folder).await.map_err(|error| {
                            client::map_error(&errors, OPERATION, &error, false)
                        })?;
                        let Some(uid_validity) = mailbox.uid_validity.filter(|uid| *uid != 0)
                        else {
                            return Ok(ServerSearchResult::Incomplete);
                        };
                        search(
                            session,
                            &folder,
                            uid_validity,
                            &command,
                            literal.as_deref(),
                            query.limit,
                        )
                        .await
                    })
                },
            )
            .await
        })
    }
}

async fn search(
    session: &mut client::ImapSession,
    folder: &str,
    uid_validity: u32,
    command: &str,
    mut literal: Option<&str>,
    limit: usize,
) -> Result<ServerSearchResult, MailError> {
    // The library's high-level SEARCH parser omits the tagged outcome. An empty
    // set is conclusive only after the matching tagged OK and a SEARCH response.
    let tag = session.run_command(command).await.map_err(|_| failed())?;
    let mut found = HashSet::new();
    let mut received = false;
    while let Some(reply) = session.read_response().await.map_err(|_| failed())? {
        match reply.parsed() {
            Response::Continue(_) => {
                let contents = literal.take().ok_or_else(failed)?;
                session
                    .run_command_untagged(contents)
                    .await
                    .map_err(|_| failed())?;
            }
            Response::MailboxData(MailboxDatum::Search(uids)) => {
                received = true;
                for uid in uids {
                    found.insert(*uid);
                    if found.len() > limit {
                        return Ok(ServerSearchResult::Incomplete);
                    }
                }
            }
            Response::Done {
                tag: reply_tag,
                status,
                outcome,
            } if *reply_tag == tag => {
                return match status {
                    Status::Ok if received => Ok(ServerSearchResult::Complete(
                        found
                            .into_iter()
                            .map(|uid| ServerSearchHit::Imap {
                                folder: folder.to_owned(),
                                uid_validity,
                                uid,
                            })
                            .collect(),
                    )),
                    Status::Ok => Ok(ServerSearchResult::Incomplete),
                    _ if matches!(outcome.code, Some(ResponseCode::BadCharset(_))) => {
                        Ok(ServerSearchResult::Unsupported)
                    }
                    _ => Err(failed()),
                };
            }
            _ => {}
        }
    }
    Err(failed())
}

fn failed() -> MailError {
    MailError::network("IMAP 未能完成服务器搜索")
}
