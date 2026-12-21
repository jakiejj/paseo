//! Client-only reads and actions for the PR sheet. Resolve the target again
//! from the bookmark so the client cannot select an unrelated PR or job.
use super::*;
use paseo_core::Permission;

#[derive(Deserialize, JsonSchema)]
struct PrTarget {
    workspace: String,
    number: u64,
    head_sha: String,
}

#[derive(Deserialize, JsonSchema)]
struct CheckParams {
    target: PrTarget,
    url: String,
}

#[derive(Deserialize, JsonSchema)]
struct AutoParams {
    target: PrTarget,
    enabled: bool,
    method: MergeMethod,
}

#[derive(Serialize, JsonSchema)]
struct PrAutoMerge {
    enabled: bool,
    can_disable: bool,
    methods: Vec<String>,
}

#[derive(Serialize, JsonSchema)]
struct PrComment {
    url: String,
    author: String,
    body: String,
    at: String,
    review: Option<String>,
    path: Option<String>,
    line: Option<u64>,
    resolved: bool,
    outdated: bool,
}

#[derive(Serialize, JsonSchema)]
struct PrConversation {
    items: Vec<PrComment>,
    truncated: bool,
}

#[derive(Serialize, JsonSchema)]
struct PrCheckDetails {
    output: String,
    annotations: Vec<String>,
    failed_jobs: Vec<String>,
    truncated: bool,
}

pub(super) fn register(reg: &mut Registry, forge: &Arc<Forge>) {
    let f = forge.clone();
    reg.method(
        "forge.pr.timeline",
        MethodOpts::client("Read PR reviews, comments and inline threads")
            .permission(Permission::WorkspaceRead),
        move |req, p: PrTarget| {
            let f = f.clone();
            async move {
                let (dir, _) = f.target(&req.caller, &p).await?;
                let repo = f.graph(&dir, &p, TIMELINE).await?;
                Ok(conversation(&repo["pullRequest"]))
            }
        },
    );
    let f = forge.clone();
    reg.method(
        "forge.check.details",
        MethodOpts::client("Read PR check output, annotations and failed job log tails")
            .permission(Permission::WorkspaceRead),
        move |req, p: CheckParams| {
            let f = f.clone();
            async move { f.check_details(&req.caller, p).await }
        },
    );
    let f = forge.clone();
    reg.method(
        "forge.pr.auto_merge",
        MethodOpts::client("Read allowed auto-merge methods for this PR")
            .permission(Permission::WorkspaceRead),
        move |req, p: PrTarget| {
            let f = f.clone();
            async move {
                let (dir, _) = f.target(&req.caller, &p).await?;
                f.auto_merge(&dir, &p).await
            }
        },
    );
    let f = forge.clone();
    reg.method(
        "forge.pr.set_auto_merge",
        MethodOpts::client("Enable or disable PR auto-merge")
            .permission(Permission::WorkspaceWrite),
        move |req, p: AutoParams| {
            let f = f.clone();
            async move { f.set_auto_merge(&req.caller, p).await }
        },
    );
}

const FACTS: &str = "
  autoMergeAllowed mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed
  pullRequest(number: $number) {
    headRefOid state mergeStateStatus mergeable autoMergeRequest { mergeMethod }
    viewerCanEnableAutoMerge viewerCanDisableAutoMerge isMergeQueueEnabled isInMergeQueue
  }";

const TIMELINE: &str = "
  pullRequest(number: $number) {
    headRefOid
    reviews(first: 100) {
      nodes { state body url submittedAt author { login } }
      pageInfo { hasNextPage }
    }
    comments(first: 100) {
      nodes { body url createdAt author { login } }
      pageInfo { hasNextPage }
    }
    reviewThreads(first: 100) {
      nodes {
        path line isResolved isOutdated
        comments(first: 100) {
          nodes { body url createdAt author { login } }
          pageInfo { hasNextPage }
        }
      }
      pageInfo { hasNextPage }
    }
  }";

impl Forge {
    async fn target(&self, caller: &Caller, p: &PrTarget) -> ApiResult<(PathBuf, PullRequest)> {
        let w = self.workspace(caller, &p.workspace).await?;
        let pr = self
            .fetch(&w)
            .await?
            .pr
            .filter(|pr| {
                pr.number == p.number
                    && !p.head_sha.is_empty()
                    && pr.head_sha.as_ref() == Some(&p.head_sha)
            })
            .ok_or_else(|| ApiError::bad_request("Pull request changed. Refresh and retry."))?;
        Ok((self.gh_dir(&w).await?, pr))
    }

    async fn api_json(&self, dir: &Path, args: &[&str]) -> ApiResult<Value> {
        let out = self.gh(dir, args).await?;
        if !out.success() {
            return Err(gh::error("api", &out));
        }
        serde_json::from_str(&out.stdout).map_err(internal)
    }

    async fn graph(&self, dir: &Path, p: &PrTarget, fields: &str) -> ApiResult<Value> {
        let query = format!(
            "query=query($owner:String!,$repo:String!,$number:Int!){{repository(owner:$owner,name:$repo){{{fields}}}}}"
        );
        let mut response = self
            .api_json(
                dir,
                &[
                    "api",
                    "graphql",
                    "-F",
                    "owner={owner}",
                    "-F",
                    "repo={repo}",
                    "-F",
                    &format!("number={}", p.number),
                    "-f",
                    &query,
                ],
            )
            .await?;
        if response["data"]["repository"]["pullRequest"]["headRefOid"] != p.head_sha {
            return Err(ApiError::bad_request(
                "Pull request changed or is inaccessible",
            ));
        }
        Ok(response["data"]["repository"].take())
    }

    async fn auto_merge(&self, dir: &Path, p: &PrTarget) -> ApiResult<PrAutoMerge> {
        let repo = self.graph(dir, p, FACTS).await?;
        let pr = &repo["pullRequest"];
        let enabled = !pr["autoMergeRequest"].is_null();
        let mut methods = Vec::new();
        if !enabled
            && pr["state"] == "OPEN"
            && pr["mergeStateStatus"] == "BLOCKED"
            && pr["mergeable"] != "CONFLICTING"
            && pr["viewerCanEnableAutoMerge"] == true
            && repo["autoMergeAllowed"] == true
            && pr["isMergeQueueEnabled"] == false
            && pr["isInMergeQueue"] == false
        {
            for (key, name) in [
                ("mergeCommitAllowed", "merge"),
                ("squashMergeAllowed", "squash"),
                ("rebaseMergeAllowed", "rebase"),
            ] {
                if repo[key] == true {
                    methods.push(name.into());
                }
            }
        }
        Ok(PrAutoMerge {
            enabled,
            can_disable: enabled && pr["viewerCanDisableAutoMerge"] == true,
            methods,
        })
    }

    async fn set_auto_merge(&self, caller: &Caller, p: AutoParams) -> ApiResult<bool> {
        let (dir, pr) = self.target(caller, &p.target).await?;
        let facts = self.auto_merge(&dir, &p.target).await?;
        let method = match p.method {
            MergeMethod::Merge => "merge",
            MergeMethod::Squash => "squash",
            MergeMethod::Rebase => "rebase",
        };
        let flag = format!("--{method}");
        let number = pr.number.to_string();
        let mut args = vec!["pr", "merge", &number];
        if p.enabled && facts.methods.iter().any(|m| m == method) {
            args.extend(["--auto", &flag, "--match-head-commit", &p.target.head_sha]);
        } else if !p.enabled && facts.can_disable {
            args.push("--disable-auto");
        } else {
            return Err(ApiError::bad_request(
                "GitHub does not allow this auto-merge change",
            ));
        }
        let out = self.gh(&dir, &args).await?;
        if !out.success() {
            return Err(gh::error("pr merge", &out));
        }
        self.poke(&p.target.workspace);
        Ok(p.enabled)
    }

    async fn check_details(&self, caller: &Caller, p: CheckParams) -> ApiResult<PrCheckDetails> {
        let (dir, pr) = self.target(caller, &p.target).await?;
        let url = p.url.split(['?', '#']).next().unwrap_or_default();
        let job = url
            .rsplit_once("/job/")
            .or_else(|| url.rsplit_once("/runs/"))
            .and_then(|(_, n)| n.parse::<u64>().ok())
            .filter(|_| pr.checks.iter().any(|c| c.url.as_ref() == Some(&p.url)))
            .ok_or_else(|| ApiError::bad_request("Unknown check run"))?;
        let root = "repos/{owner}/{repo}";
        let path = format!("{root}/check-runs/{job}");
        let check = self.api_json(&dir, &["api", &path]).await?;
        let notes = self
            .api_json(&dir, &["api", &format!("{path}/annotations?per_page=20")])
            .await?;
        let annotations: Vec<_> = rows(&notes)
            .map(|a| {
                format!(
                    "{}:{} {}",
                    string(&a["path"]),
                    a["start_line"],
                    string(&a["message"])
                )
            })
            .collect();
        let output = ["title", "summary", "text"]
            .iter()
            .filter_map(|k| check["output"][k].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let mut truncated = annotations.len() >= 20;
        let mut failed_jobs = Vec::new();
        if let Some(run) = url
            .split_once("/actions/runs/")
            .and_then(|(_, tail)| tail.split_once("/job/"))
            .and_then(|(run, _)| run.parse::<u64>().ok())
            .or_else(|| check["check_suite"]["workflow_run"]["id"].as_u64())
        {
            let jobs = self
                .api_json(
                    &dir,
                    &[
                        "api",
                        &format!("{root}/actions/runs/{run}/jobs?per_page=100"),
                    ],
                )
                .await?;
            truncated |= rows(&jobs["jobs"]).count() >= 100;
            for job in rows(&jobs["jobs"]).filter(|j| {
                matches!(
                    string(&j["conclusion"]),
                    "failure" | "timed_out" | "action_required" | "startup_failure"
                )
            }) {
                if failed_jobs.len() == 5 {
                    truncated = true;
                    break;
                }
                let Some(id) = job["id"].as_u64() else {
                    continue;
                };
                let out = self
                    .gh(&dir, &["api", &format!("{root}/actions/jobs/{id}/logs")])
                    .await?;
                let log = if out.success() {
                    out.stdout
                } else {
                    out.stderr
                };
                let mut lines = log.lines().rev();
                let mut tail = lines.by_ref().take(200).collect::<Vec<_>>();
                tail.reverse();
                let text = tail.join("\n");
                let start = text.ceil_char_boundary(text.len().saturating_sub(16384));
                truncated |= start > 0 || lines.next().is_some();
                failed_jobs.push(format!("{}\n{}", string(&job["name"]), &text[start..]));
            }
        }
        Ok(PrCheckDetails {
            output,
            annotations,
            failed_jobs,
            truncated,
        })
    }
}

fn string(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}
fn rows(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn conversation(pr: &Value) -> PrConversation {
    let mut items = Vec::new();
    let mut truncated = pr["reviewThreads"]["pageInfo"]["hasNextPage"] == true;
    let mut append = |page: &Value, thread: &Value| {
        truncated |= page["pageInfo"]["hasNextPage"] == true;
        for row in rows(&page["nodes"]) {
            let Some(at) = row["createdAt"]
                .as_str()
                .or_else(|| row["submittedAt"].as_str())
            else {
                continue;
            };
            let body = string(&row["body"]);
            if row["state"] == "PENDING"
                || (body.trim().is_empty()
                    && !matches!(
                        string(&row["state"]),
                        "APPROVED" | "CHANGES_REQUESTED" | "DISMISSED"
                    ))
            {
                continue;
            }
            items.push(PrComment {
                url: string(&row["url"]).into(),
                author: string(&row["author"]["login"]).into(),
                body: body.into(),
                at: at.into(),
                review: row["state"].as_str().map(String::from),
                path: thread["path"].as_str().map(String::from),
                line: thread["line"].as_u64(),
                resolved: thread["isResolved"] == true,
                outdated: thread["isOutdated"] == true,
            });
        }
    };
    append(&pr["reviews"], &Value::Null);
    append(&pr["comments"], &Value::Null);
    for thread in rows(&pr["reviewThreads"]["nodes"]) {
        append(&thread["comments"], thread);
    }
    items.sort_by(|a, b| a.at.cmp(&b.at));
    PrConversation { items, truncated }
}
