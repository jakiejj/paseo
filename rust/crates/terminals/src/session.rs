//! Shared client terminal commands. Keep native CLI and agent responses unchanged.
use super::*;
use paseo_core::Permission;
use screen::{Colors, Palette};

#[derive(Deserialize, JsonSchema)]
struct TerminalSize {
    cols: u16,
    rows: u16,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct CreateTerminal {
    request_id: String,
    cwd: String,
    workspace_id: Option<String>,
    name: Option<String>,
    command: Option<String>,
    args: Option<Vec<String>>,
    agent_id: Option<String>,
    size: Option<TerminalSize>,
    default_colors: Option<Colors>,
    client: Option<String>,
    /// The new terminal's id, so the client can show it before the answer: 1 to 256 of
    /// `A-Z a-z 0-9 _ -`. A taken one is answered with the error `terminal_id_in_use`.
    terminal_id: Option<String>,
}

fn check_id(id: String) -> ApiResult<String> {
    let safe = |c: u8| c.is_ascii_alphanumeric() || c == b'_' || c == b'-';
    if id.is_empty() || id.len() > 256 || !id.bytes().all(safe) {
        return Err(ApiError::bad_request("terminalId is not a valid id"));
    }
    Ok(id)
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TerminalDescriptor {
    id: String,
    name: String,
    title: String,
    cwd: String,
    workspace_id: String,
    created_at: Option<String>,
    is_script: bool,
    // Spawn precedes any shell activity. The first mark arrives via the directory.
    activity: (),
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TerminalCreated {
    request_id: String,
    terminal: Option<TerminalDescriptor>,
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    created_terminal: Option<Terminal>,
}

async fn launch(
    m: &Arc<Manager>,
    caller: &paseo_core::Caller,
    p: CreateTerminal,
) -> ApiResult<(Terminal, String)> {
    if let Some(id) = p.agent_id.filter(|id| !id.is_empty()) {
        return Err(ApiError::bad_request(format!(
            "Agent-backed terminals are no longer supported for agent {id}"
        )));
    }
    let palette = match p.default_colors {
        Some(colors) => Some((
            p.client
                .filter(|id| !id.is_empty())
                .ok_or_else(|| ApiError::bad_request("a palette requires a client"))?,
            Palette::resolve(colors)?,
        )),
        None => None,
    };
    create(
        m,
        caller,
        CreateParams {
            workspace_id: p.workspace_id,
            cwd: Some(p.cwd),
            title: p.name,
            command: p.command,
            args: p.args,
            env: None,
            cols: p.size.as_ref().map(|s| s.cols),
            rows: p.size.map(|s| s.rows),
        },
        palette,
        p.terminal_id.map(check_id).transpose()?,
    )
    .await
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct RenameTerminal {
    request_id: String,
    terminal_id: String,
    title: String,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TerminalRenamed {
    request_id: String,
    success: bool,
    error: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct CloseTerminal {
    request_id: String,
    terminal_id: String,
}

#[derive(Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TerminalClosed {
    request_id: String,
    terminal_id: String,
    success: bool,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
struct TerminalPalette {
    id: String,
    client: String,
    default_colors: Colors,
    #[serde(default)]
    intent: ResizeIntent,
}

pub(super) fn register(reg: &mut Registry, manager: &Arc<Manager>) {
    reg.capability("terminal_session_commands");
    reg.capability("terminal_create_with_id");
    let mm = manager.clone();
    reg.method(
        "terminal.session.create",
        MethodOpts::client("Create a terminal and return its launch directory and directory row")
            .permission(Permission::WorkspaceWrite),
        move |req, p: CreateTerminal| {
            let m = mm.clone();
            async move {
                let request_id = p.request_id.clone();
                ApiResult::Ok(match launch(&m, &req.caller, p).await {
                    Ok((t, cwd)) => TerminalCreated {
                        request_id,
                        terminal: Some(TerminalDescriptor {
                            id: t.id.clone(),
                            name: t.title.clone(),
                            title: t.title.clone(),
                            cwd,
                            workspace_id: t.workspace_id.clone(),
                            created_at: jiff::Timestamp::from_millisecond(t.created_at)
                                .ok()
                                .map(|time| format!("{time:.3}")),
                            is_script: t.script.is_some(),
                            activity: (),
                        }),
                        error: None,
                        created_terminal: Some(t),
                    },
                    Err(e) => TerminalCreated {
                        request_id,
                        terminal: None,
                        created_terminal: None,
                        error: Some(e.message),
                    },
                })
            }
        },
    );
    let mm = manager.clone();
    reg.method(
        "terminal.session.rename",
        MethodOpts::client("Rename a terminal tab").permission(Permission::WorkspaceWrite),
        move |req, p: RenameTerminal| {
            let m = mm.clone();
            async move {
                let result = async {
                    let title = check_title(&p.title)?;
                    let t = m.get(&req.caller, &p.terminal_id).await?;
                    m.rename(&t, title).await
                }
                .await;
                ApiResult::Ok(TerminalRenamed {
                    request_id: p.request_id,
                    success: result.is_ok(),
                    error: result.err().map(|e| {
                        if e.code == "not_found" {
                            "Terminal not found".into()
                        } else {
                            e.message
                        }
                    }),
                })
            }
        },
    );
    let mm = manager.clone();
    reg.method(
        "terminal.session.close",
        MethodOpts::client("Stop and forget a terminal tab").permission(Permission::WorkspaceWrite),
        move |req, p: CloseTerminal| {
            let m = mm.clone();
            async move {
                let success = match m.get(&req.caller, &p.terminal_id).await {
                    Ok(t) => m.remove(t).await.is_ok(),
                    Err(e) => e.code == "not_found",
                };
                ApiResult::Ok(TerminalClosed {
                    request_id: p.request_id,
                    terminal_id: p.terminal_id,
                    success,
                })
            }
        },
    );
    reg.capability("terminal_palette");
    let mm = manager.clone();
    reg.method(
        "terminal.palette",
        MethodOpts::client("Claim or update a terminal palette")
            .permission(Permission::WorkspaceWrite)
            .ordered(),
        move |req, p: TerminalPalette| {
            let m = mm.clone();
            async move {
                let t = m.get(&req.caller, &p.id).await?;
                m.palette(t, p.client, p.intent, Palette::resolve(p.default_colors)?)?;
                ApiResult::Ok(Done::ok())
            }
        },
    );
}
