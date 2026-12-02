use super::{Action, KeyManager, Message};
use iced::Task;
use mc_shared::security::KeyResponse;
use zeroize::Zeroizing;

impl KeyManager {
    pub(super) fn run(&mut self, action: Action) -> Task<Message> {
        let Some(client) = self.client.clone().filter(|_| !self.busy) else {
            return Task::none();
        };
        let root = format!("/api/keys/{}", self.scheme.as_str());
        let key = self.selected.as_ref().map(|id| format!("{root}/{id}"));
        let password = std::mem::replace(&mut self.password, Zeroizing::new(String::new()));
        let (label, email, file, destination) = (
            self.label.clone(),
            self.email.clone(),
            self.file.clone(),
            self.destination.clone(),
        );
        self.busy = true;
        self.confirm = false;
        self.notice = None;
        let encoded = self.encoded_password;
        Task::perform(
            async move {
                let password = if encoded
                    && !password.is_empty()
                    && matches!(
                        action,
                        Action::Generate | Action::Import | Action::Unlock | Action::Private
                    ) {
                    Zeroizing::new(
                        serde_json::from_str::<String>(&password)
                            .map_err(|_| "口令必须是带双引号的 JSON 字符串".to_owned())?,
                    )
                } else {
                    password
                };
                let selected = || key.as_deref().ok_or_else(|| "请选择密钥".to_owned());
                match action {
                    Action::Generate => {
                        client.post_json::<_,KeyResponse>(&format!("{root}/generate"),&serde_json::json!({"label":label,"email":email,"passphrase":password.as_str()})).await.map_err(display)?;
                    }
                    Action::Import => {
                        let contents = tokio::fs::read(file)
                            .await
                            .map_err(|_| "无法读取导入文件".to_owned())?;
                        if contents.len() > 2 * 1024 * 1024 {
                            return Err("密钥文件不能超过 2 MiB".into());
                        }
                        let mut form = reqwest::multipart::Form::new().part(
                            "file",
                            reqwest::multipart::Part::bytes(contents).file_name("key"),
                        );
                        if !password.is_empty() {
                            form = form.part(
                                "passphrase",
                                reqwest::multipart::Part::bytes(password.as_bytes().to_vec()),
                            );
                        }
                        client
                            .post_multipart::<KeyResponse>(&format!("{root}/import"), form)
                            .await
                            .map_err(display)?;
                    }
                    Action::Unlock => {
                        client
                            .post_json::<_, serde_json::Value>(
                                &format!("{}/unlock", selected()?),
                                &serde_json::json!({"passphrase":password.as_str()}),
                            )
                            .await
                            .map_err(display)?;
                    }
                    Action::Lock => {
                        client
                            .post_json::<_, serde_json::Value>(
                                &format!("{}/lock", selected()?),
                                &serde_json::json!({}),
                            )
                            .await
                            .map_err(display)?;
                    }
                    Action::Delete => {
                        client
                            .delete_json::<serde_json::Value>(selected()?)
                            .await
                            .map_err(display)?;
                    }
                    Action::Public | Action::Private => {
                        let route = format!("{}/export", selected()?);
                        let bytes = if matches!(action, Action::Public) {
                            client.get_bytes(&route).await
                        } else {
                            client
                                .post_json_bytes(
                                    &route,
                                    &serde_json::json!({"passphrase":password.as_str()}),
                                )
                                .await
                        }
                        .map_err(display)?;
                        let mut options = tokio::fs::OpenOptions::new();
                        options.create_new(true).write(true);
                        #[cfg(unix)]
                        {
                            options.mode(0o600);
                        }
                        let mut file = options
                            .open(destination)
                            .await
                            .map_err(|_| "请选择未使用的导出文件路径".to_owned())?;
                        tokio::io::AsyncWriteExt::write_all(&mut file, &bytes)
                            .await
                            .map_err(|_| "无法写入导出文件".to_owned())?;
                    }
                }
                Ok(())
            },
            Message::Done,
        )
    }
}

fn display(error: crate::net::NetError) -> String {
    error.to_string()
}
