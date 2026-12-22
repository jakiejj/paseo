//! Suggest only folders that project.open accepts. A secondary jj workspace
//! belongs to its main checkout, including when a session ran in a subfolder.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::PathBuf;

use super::*;
use paseo_core::Permission;
use paseo_core::agent_api::{RecentSessions, SessionProviderError};

#[derive(Deserialize, JsonSchema)]
struct ProjectSuggestionsParams {
    providers: Option<Vec<String>>,
    since: Option<Timestamp>,
    limit: Option<usize>,
}

#[derive(Serialize, JsonSchema)]
struct ProjectSuggestion {
    root_path: String,
    display_name: String,
    session_count: usize,
    provider_ids: BTreeSet<String>,
    last_activity_at: Timestamp,
}

#[derive(Serialize, JsonSchema)]
struct ProjectSuggestionsResult {
    suggestions: Vec<ProjectSuggestion>,
    provider_errors: Vec<SessionProviderError>,
}

async fn root(cwd: &str) -> Option<PathBuf> {
    let cwd = tokio::fs::canonicalize(cwd).await.ok()?;
    if !cwd.is_dir() {
        return None;
    }
    match repo::find(&cwd).await {
        repo::Found::Main { root } => Some(root),
        repo::Found::Secondary { main, .. } => Some(main),
        repo::Found::Plain => Some(cwd),
        repo::Found::Git { .. } => None,
    }
}

async fn list(ctx: &Ctx, p: ProjectSuggestionsParams) -> ApiResult<ProjectSuggestionsResult> {
    let limit = p.limit.unwrap_or(20);
    if !(1..=100).contains(&limit) {
        return Err(ApiError::bad_request("limit must be between 1 and 100"));
    }
    let since = p.since.unwrap_or_else(|| now_ms() - 30 * 86_400_000);
    let recent: RecentSessions = ctx
        .call_internal(
            "agent.sessions.recent",
            json!({"providers": p.providers,"since":since}),
        )
        .await?;
    let mut excluded: HashSet<_> = store::projects(ctx)
        .await?
        .into_iter()
        .map(|p| PathBuf::from(p.path))
        .collect();
    if let Some(home) = dirs::home_dir() {
        excluded.insert(tokio::fs::canonicalize(&home).await.unwrap_or(home));
    }
    let mut roots = BTreeMap::new();
    let mut groups = BTreeMap::new();
    for session in recent.sessions {
        let path = match roots.entry(session.cwd) {
            std::collections::btree_map::Entry::Occupied(entry) => entry.into_mut(),
            std::collections::btree_map::Entry::Vacant(entry) => {
                let path = root(entry.key()).await;
                entry.insert(path)
            }
        };
        let Some(path) = path.as_ref() else { continue };
        let Some(name) = path.file_name() else {
            continue;
        };
        if excluded.contains(path) {
            continue;
        }
        let group = groups
            .entry(path.clone())
            .or_insert_with(|| ProjectSuggestion {
                root_path: path.to_string_lossy().into_owned(),
                display_name: name.to_string_lossy().into_owned(),
                session_count: 0,
                provider_ids: BTreeSet::new(),
                last_activity_at: session.last_activity_at,
            });
        group.session_count += 1;
        group.provider_ids.insert(session.provider);
        group.last_activity_at = group.last_activity_at.max(session.last_activity_at);
    }
    let mut suggestions: Vec<_> = groups.into_values().collect();
    suggestions.sort_by_key(|s| std::cmp::Reverse(s.last_activity_at));
    suggestions.truncate(limit);
    Ok(ProjectSuggestionsResult {
        suggestions,
        provider_errors: recent.provider_errors,
    })
}

pub fn register(reg: &mut Registry) {
    reg.method(
        "project.suggestions",
        // Host folders outside workspaces: `workspace.write`, not TS's
        // `workspace.read` (docs/rs-accounts.md, "Classification").
        MethodOpts::client("Recent provider session folders that can be added as projects")
            .permission(Permission::WorkspaceWrite),
        |req, p: ProjectSuggestionsParams| async move { list(&req.ctx, p).await },
    );
}
