//! Issue and PR references for the composer. Resolve the repository through
//! the workspace, including detached jj checkouts without a pushed bookmark.
use super::*;
use paseo_core::Permission;

#[derive(Deserialize, JsonSchema)]
struct ForgeSearchParams {
    workspace: String,
    query: String,
    limit: Option<u32>,
    kinds: Option<Vec<ForgeSearchKind>>,
}

#[derive(Clone, Copy, Deserialize, Serialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
enum ForgeSearchKind {
    Issue,
    ChangeRequest,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhItem {
    number: u64,
    title: String,
    url: String,
    state: String,
    body: Option<String>,
    #[serde(default)]
    labels: Vec<Value>,
    base_ref_name: Option<String>,
    head_ref_name: Option<String>,
    updated_at: Option<String>,
}

#[derive(Serialize, JsonSchema)]
struct ForgeReference {
    kind: ForgeSearchKind,
    number: u64,
    title: String,
    url: String,
    state: String,
    body: Option<String>,
    labels: Vec<String>,
    base_ref_name: Option<String>,
    head_ref_name: Option<String>,
    updated_at: Option<String>,
}

pub(super) fn register(reg: &mut Registry, forge: &Arc<Forge>) {
    let f = forge.clone();
    reg.method(
        "forge.search",
        MethodOpts::client("Search GitHub issues and pull requests in this workspace's repository")
            .permission(Permission::WorkspaceRead),
        move |req, p: ForgeSearchParams| {
            let f = f.clone();
            async move { f.search(&req.caller, p).await }
        },
    );
}

fn query_text(query: &str) -> &str {
    let trimmed = query.trim();
    if let Some(path) = trimmed
        .strip_prefix("https://github.com/")
        .or_else(|| trimmed.strip_prefix("http://github.com/"))
    {
        let mut parts = path.split('/');
        if let (Some(owner), Some(repo), Some("issues" | "pull"), Some(raw)) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        {
            let number = raw.split(['?', '#']).next().unwrap_or_default();
            if !owner.is_empty() && !repo.is_empty() && number.parse::<u64>().is_ok() {
                return number;
            }
        }
    }
    trimmed
}

impl Forge {
    async fn search(
        &self,
        caller: &Caller,
        p: ForgeSearchParams,
    ) -> ApiResult<Vec<ForgeReference>> {
        use ForgeSearchKind::*;
        let workspace = self.workspace(caller, &p.workspace).await?;
        let dir = self.gh_dir(&workspace).await?;
        let limit = p.limit.unwrap_or(20).clamp(1, 100).to_string();
        let query = query_text(&p.query);
        let list = async |kind| {
            if p.kinds
                .as_ref()
                .is_some_and(|k| !k.is_empty() && !k.contains(&kind))
            {
                return Ok(None);
            }
            let (command, fields) = match kind {
                Issue => ("issue", "number,title,url,state,body,labels,updatedAt"),
                ChangeRequest => (
                    "pr",
                    "number,title,url,state,body,labels,baseRefName,headRefName,updatedAt",
                ),
            };
            let out = self
                .gh(
                    &dir,
                    &[
                        command, "list", "--search", query, "--json", fields, "--limit", &limit,
                    ],
                )
                .await?;
            if !out.success() {
                return Err(gh::error("list", &out));
            }
            let raw: Vec<GhItem> = serde_json::from_str(&out.stdout).map_err(internal)?;
            Ok(Some(
                raw.into_iter()
                    .map(|r| ForgeReference {
                        kind,
                        number: r.number,
                        title: r.title,
                        url: r.url,
                        state: r.state,
                        body: r.body,
                        labels: r
                            .labels
                            .iter()
                            .filter_map(|v| v["name"].as_str())
                            .filter(|s| !s.is_empty())
                            .map(String::from)
                            .collect(),
                        base_ref_name: r.base_ref_name,
                        head_ref_name: r.head_ref_name,
                        updated_at: r.updated_at,
                    })
                    .collect::<Vec<_>>(),
            ))
        };
        let (issues, prs) = tokio::join!(list(Issue), list(ChangeRequest));
        // Repositories can disable issues while PR references still work.
        let mut items = match (issues, prs) {
            (Ok(Some(mut issues)), Ok(Some(prs))) => {
                issues.extend(prs);
                issues
            }
            (Ok(Some(items)), _) | (_, Ok(Some(items))) => items,
            (Err(e), _) | (_, Err(e)) => return Err(e),
            _ => Vec::new(),
        };
        items.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(items)
    }
}
