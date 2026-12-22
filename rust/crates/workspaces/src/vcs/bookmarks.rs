//! Bookmarks, and the two commands that talk to a remote through jj:
//! `jj git fetch` and `jj git push`. A workspace pushes the bookmark it owns;
//! a pull request points at that bookmark.

use std::sync::Arc;

use paseo_core::Permission;
use paseo_core::{ApiError, ApiResult, MethodOpts, Registry};
use paseo_jj::model::Bookmark;
use paseo_jj::push_guard;
use paseo_jj::symbol;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::status::{snapshot, write};
use super::{Vcs, WsParams, default_bookmark, jj_ws};

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BookmarkSetParams {
    pub workspace_id: String,
    pub name: String,
    /// The change to point at; default `@`.
    #[serde(default)]
    pub change_id: Option<String>,
    /// Allow the bookmark to move backwards.
    #[serde(default)]
    pub allow_backwards: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BookmarkNameParams {
    pub workspace_id: String,
    pub name: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BookmarkRenameParams {
    pub workspace_id: String,
    pub name: String,
    pub to: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct BookmarkTrackParams {
    pub workspace_id: String,
    pub name: String,
    pub remote: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FetchParams {
    pub workspace_id: String,
    /// Default: every remote.
    #[serde(default)]
    pub remote: Option<String>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct JjOutput {
    pub output: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct PushParams {
    pub workspace_id: String,
    /// Default: the workspace's bookmark, set on the top non-empty committed
    /// change of the stack.
    #[serde(default)]
    pub bookmark: Option<String>,
    /// Push even when it moves a protected bookmark (the trunk, or the project's
    /// `[jj] protected_bookmarks`) backward or sideways and drops commits from the remote.
    /// Only when the user asked for that rewrite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_rewrite: Option<bool>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct JjPushed {
    pub bookmark: String,
    pub commit_id: String,
    pub output: String,
}

/// A bookmark name the daemon may pass to jj: not a flag, no whitespace.
fn name(s: &str) -> ApiResult<&str> {
    let t = s.trim();
    if t.is_empty()
        || t.starts_with('-')
        || t.chars().any(|c| c.is_whitespace() || c.is_ascii_control())
    {
        return Err(ApiError::bad_request(format!(
            "invalid bookmark name {s:?}"
        )));
    }
    Ok(t)
}

/// The bookmark `name` as jj shows it now, or `not_found`.
async fn bookmark(ws: &paseo_jj::Workspace, name: &str) -> ApiResult<Bookmark> {
    ws.bookmarks()
        .await?
        .into_iter()
        .find(|b| b.name == name)
        .ok_or_else(|| ApiError::not_found(format!("no bookmark named {name}")))
}

pub fn register(reg: &mut Registry, vcs: Arc<Vcs>) {
    let v = vcs.clone();
    reg.method(
        "jj.bookmarks",
        MethodOpts::agent("Local bookmarks with their remote counterparts")
            .permission(Permission::WorkspaceRead)
            .mcp(),
        move |req, p: WsParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                ws.bookmarks().await
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.bookmark.set",
        MethodOpts::agent("Point a bookmark at a change (creating it), default the working copy")
            .permission(Permission::WorkspaceWrite),
        move |req, p: BookmarkSetParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                let n = name(&p.name)?.to_string();
                let rev = p.change_id.as_deref().unwrap_or("@").to_string();
                let mut args: Vec<String> = vec![
                    "bookmark".into(),
                    "set".into(),
                    symbol::quote(&n),
                    format!("--revision={rev}"),
                ];
                if p.allow_backwards.unwrap_or(false) {
                    args.push("--allow-backwards".into());
                }
                write(ws, &args).await?;
                bookmark(ws, &n).await
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.bookmark.rename",
        MethodOpts::client("Rename a local bookmark").permission(Permission::WorkspaceWrite),
        move |req, p: BookmarkRenameParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                let from = name(&p.name)?.to_string();
                let to = name(&p.to)?.to_string();
                let (old, new) = (symbol::quote(&from), symbol::quote(&to));
                write(ws, &["bookmark", "rename", &old, &new]).await?;
                bookmark(ws, &to).await
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.bookmark.delete",
        MethodOpts::client(
            "Delete a local bookmark (its remote bookmarks stay until the next push)",
        )
        .permission(Permission::WorkspaceWrite),
        move |req, p: BookmarkNameParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                let n = name(&p.name)?.to_string();
                write(ws, &["bookmark", "delete", &symbol::exact(&n)]).await?;
                Ok(paseo_core::Done::ok())
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.bookmark.track",
        MethodOpts::client("Track a remote bookmark with a local bookmark of the same name")
            .permission(Permission::WorkspaceWrite),
        move |req, p: BookmarkTrackParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                let n = name(&p.name)?.to_string();
                let remote = name(&p.remote)?.to_string();
                let from = symbol::quote_remote(&n, &remote);
                write(ws, &["bookmark", "track", &from]).await?;
                bookmark(ws, &n).await
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.git.fetch",
        MethodOpts::client("Fetch from a remote through jj (the network lane)")
            .permission(Permission::WorkspaceWrite),
        move |req, p: FetchParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let ws = &jw.ws;
                let mut args: Vec<String> = vec!["git".into(), "fetch".into()];
                if let Some(remote) = &p.remote {
                    args.push(format!("--remote={}", name(remote)?));
                }
                let out = ws.write().network().run(&args).await?;
                Ok(JjOutput {
                    output: out.trim().to_string(),
                })
            }
        },
    );

    let v = vcs.clone();
    reg.method(
        "jj.git.push",
        MethodOpts::agent(
            "Push a bookmark through jj: by default the workspace's bookmark, set on the top non-empty committed change of the stack",
        ).permission(Permission::WorkspaceWrite)
        .mcp(),
        move |req, p: PushParams| {
            let v = v.clone();
            async move {
                let jw = jj_ws(&req.ctx, &req.caller, &v, &p.workspace_id).await?;
                let (w, ws) = (&jw.w, &jw.ws);
                // Pushes take the working copy as it is on disk.
                snapshot(ws).await?;
                let (bm, rev) = match p.bookmark.as_deref() {
                    Some(b) => (name(b)?.to_string(), None),
                    None => {
                        let stack = ws.log("trunk()..@-", super::status::STACK_LIMIT, false).await?;
                        let top = stack.into_iter().find(|c| !c.empty).ok_or_else(|| {
                            ApiError::bad_request("nothing to push: every committed change in the stack is empty")
                        })?;
                        super::conflict::require_clean(
                            ws, &format!("trunk()..{}", top.commit_id), "Push blocked",
                        ).await?;
                        (default_bookmark(w), Some(top.change_id))
                    }
                };
                if let Some(rev) = rev {
                    let revision = format!("--revision={rev}");
                    write(ws, &["bookmark", "set", &symbol::quote(&bm), &revision]).await?;
                }
                let push = ["git".to_string(), "push".into(), format!("--bookmark={}", symbol::exact(&bm))];
                if !p.allow_rewrite.unwrap_or(false) {
                    check_push(ws, &push).await?;
                }
                let out = ws.write().network().run(&push).await?;
                let pushed = bookmark(ws, &bm).await?;
                let commit_id = pushed
                    .commit_id
                    .clone()
                    .ok_or_else(|| ApiError::conflict(format!("bookmark {bm} is conflicted or deleted")))?;
                req.ctx.events.emit(
                    "jj.pushed",
                    json!({ "workspace_id": p.workspace_id, "bookmark": bm, "commit_id": commit_id }),
                );
                Ok(JjPushed {
                    bookmark: bm,
                    commit_id,
                    output: out.trim().to_string(),
                })
            }
        },
    );
}

/// The shim's push guard for `jj.git.push` ([`push_guard`]): refuse a push that moves a
/// protected bookmark backward or sideways. A dry run that fails lets the push report it.
async fn check_push(ws: &paseo_jj::Workspace, push: &[String]) -> ApiResult<()> {
    let trunk = ws
        .read()
        .run(&[
            "log",
            "--no-graph",
            "-r",
            "trunk()",
            "-T",
            push_guard::TRUNK_NAMES,
        ])
        .await?;
    let protected = push_guard::protected(ws.root(), &trunk);
    if protected.is_empty() {
        return Ok(());
    }
    let Ok(dry) = ws.write().output(&push_guard::dry_run_args(push)).await else {
        return Ok(());
    };
    let report = format!(
        "{}{}",
        String::from_utf8_lossy(&dry.stderr),
        String::from_utf8_lossy(&dry.stdout)
    );
    let moves = push_guard::lossy_moves(&report, &protected);
    if moves.is_empty() {
        return Ok(());
    }
    let refusal =
        push_guard::refusal(&moves).replace(push_guard::OVERRIDE_FLAG, "allow_rewrite: true");
    Err(ApiError::failed_precondition(refusal))
}
