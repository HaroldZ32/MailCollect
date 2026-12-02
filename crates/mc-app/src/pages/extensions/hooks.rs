use mc_shared::extensions::{
    ColumnRequest, ColumnResults, CommandHook, CommandInput, CommandResult, ComposeText,
    HookResult, NamedHook,
};

use crate::net::{ApiClient, path_segment};

fn target(extension: &str, kind: &str, hook: &str, action: &str) -> String {
    format!(
        "/api/extensions/{}/{kind}/{}/{action}",
        path_segment(extension),
        path_segment(hook)
    )
}

pub(in crate::pages) async fn run_command(
    client: ApiClient,
    hook: CommandHook,
) -> Result<CommandResult, String> {
    client
        .post_json::<_, HookResult<CommandResult>>(
            &target(&hook.extension_id, "commands", &hook.id, "run"),
            &CommandInput {},
        )
        .await
        .map(|value| value.result)
        .map_err(|error| error.to_string())
}

pub(in crate::pages) async fn run_transform(
    client: ApiClient,
    hook: NamedHook,
    body: ComposeText,
) -> Result<ComposeText, String> {
    client
        .post_json::<_, HookResult<ComposeText>>(
            &target(&hook.extension_id, "transforms", &hook.id, "preview"),
            &body,
        )
        .await
        .map(|value| value.result)
        .map_err(|error| error.to_string())
}

pub(in crate::pages) async fn render_column(
    client: ApiClient,
    hook: NamedHook,
    message_ids: Vec<String>,
) -> Result<ColumnResults, String> {
    client
        .post_json(
            &target(&hook.extension_id, "columns", &hook.id, "render"),
            &ColumnRequest { message_ids },
        )
        .await
        .map_err(|error| error.to_string())
}
