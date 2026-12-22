//! GitHub pull requests for change-request watches, read through
//! `gh api graphql` (TS `github-change-requests.ts`). GitHub Enterprise hosts
//! go through `--hostname`, so gh uses that host's login.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use paseo_core::{ApiError, ApiResult, internal, lock};
use serde_json::Value;

use super::source::{
    Activity, ActivityKind, ChangeRequestSnapshot, ChangeRequestSource, ChangeRequestState,
    ChangeRequestStatus, CheckItem, CheckState, Revisions, url_host,
};
use crate::gh::{self, GhRunner};

const PAGE_SIZE: usize = 100;
/// GitHub charges GraphQL points for requested nested connections, even on quiet PRs.
const REVIEW_THREAD_PAGE_SIZE: usize = 20;
/// Pages followed per connection before a read gives up.
const MAX_PAGES: usize = 50;
const CHECK_FIELDS: &str = "__typename \
    ... on CheckRun { id name status conclusion detailsUrl startedAt completedAt \
      checkSuite { workflowRun { databaseId } } } \
    ... on StatusContext { id context state targetUrl createdAt }";
const REVIEW_FIELDS: &str = "id url submittedAt lastEditedAt";
const INLINE_FIELDS: &str = "id url publishedAt lastEditedAt";
/// Merge queue checks run on a queue branch, so their failures never reach the
/// head commit's rollup. A removal is the only signal; a poll never sees more
/// than a few new ones.
const MERGE_QUEUE_REMOVALS: &str = "timelineItems(last: 10, itemTypes: [REMOVED_FROM_MERGE_QUEUE_EVENT]) { \
    nodes { ... on RemovedFromMergeQueueEvent { id reason } } }";

pub struct GitHubSource {
    gh: Arc<dyn GhRunner>,
    /// Hosts whose GraphQL schema has no merge queue (older GitHub Enterprise).
    no_merge_queue: Mutex<HashSet<String>>,
}

/// `https://<host>/<owner>/<repo>/pull/<n>`, lowercased, without a query,
/// fragment or trailing slash.
pub fn resolve(input: &str) -> Option<String> {
    let input = input.trim();
    let host = url_host(input)?;
    let (scheme, rest) = input.split_once("://")?;
    let (authority, path) = rest.split_once('/')?;
    if !scheme.eq_ignore_ascii_case("https")
        || !authority
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-'))
    {
        return None;
    }
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let mut parts = path.strip_suffix('/').unwrap_or(path).split('/');
    let (owner, repo, pull, number) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || !pull.eq_ignore_ascii_case("pull") {
        return None;
    }
    let name_ok = |s: &str, dot: bool| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-' || (dot && b == b'.'))
    };
    if !name_ok(owner, false) || !name_ok(repo, true) || repo == "." || repo == ".." {
        return None;
    }
    let n: u64 = number.parse().ok()?;
    if n < 1 || n > 2_147_483_647 || !number.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(format!(
        "https://{host}/{}/{}/pull/{n}",
        owner.to_ascii_lowercase(),
        repo.to_ascii_lowercase()
    ))
}

struct Identity<'a> {
    host: &'a str,
    owner: &'a str,
    repo: &'a str,
    number: &'a str,
}

fn identity(url: &str) -> Option<Identity<'_>> {
    let rest = url.strip_prefix("https://")?;
    let mut parts = rest.split('/');
    let host = parts.next()?;
    let owner = parts.next()?;
    let repo = parts.next()?;
    parts.next()?;
    let number = parts.next()?;
    Some(Identity {
        host,
        owner,
        repo,
        number,
    })
}

fn quote(s: &str) -> String {
    Value::from(s).to_string()
}

fn connection(name: &str, fields: &str, size: usize, cursor: Option<&str>) -> String {
    let after = cursor
        .map(|c| format!(", after: {}", quote(c)))
        .unwrap_or_default();
    format!(
        "{name}(first: {size}{after}) {{ pageInfo {{ hasNextPage endCursor }} nodes {{ {fields} }} }}"
    )
}

fn conversation(cursor: Option<&str>) -> String {
    let before = cursor
        .map(|c| format!(", before: {}", quote(c)))
        .unwrap_or_default();
    format!(
        "comments(last: {PAGE_SIZE}, orderBy: {{ field: UPDATED_AT, direction: ASC }}{before}) {{ \
         pageInfo {{ hasNextPage: hasPreviousPage endCursor: startCursor }} \
         nodes {{ id url createdAt updatedAt lastEditedAt }} }}"
    )
}

fn check_state(status: Option<&str>) -> CheckState {
    match status {
        Some("SUCCESS") => CheckState::Passed,
        Some("EXPECTED" | "PENDING") => CheckState::Pending,
        // GitHub counts a cancelled run as failing, and GitHub Actions reports a
        // job that exceeded its timeout as cancelled.
        Some(
            "FAILURE" | "ERROR" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE" | "CANCELLED",
        ) => CheckState::Failed,
        _ => CheckState::Neutral,
    }
}

fn http_url(v: &Value) -> Option<String> {
    v.as_str()
        .filter(|s| s.starts_with("https://") || s.starts_with("http://"))
        .map(str::to_string)
}

/// A check and how recent its run is: the newest run of a name is the one
/// GitHub requires to pass.
fn check(node: &Value) -> Option<(i64, CheckItem)> {
    let timestamp = |v: &Value| {
        v.as_str()
            .and_then(|s| s.parse::<jiff::Timestamp>().ok())
            .map_or(0, |t| t.as_millisecond())
    };
    let s = |k: &str| node[k].as_str().map(str::to_string);
    match node["__typename"].as_str()? {
        "CheckRun" => {
            let status = if node["status"] == "COMPLETED" {
                node["conclusion"].as_str()
            } else {
                Some("PENDING")
            };
            let recency = node["checkSuite"]["workflowRun"]["databaseId"]
                .as_i64()
                .unwrap_or_else(|| {
                    if node["completedAt"].is_null() {
                        timestamp(&node["startedAt"])
                    } else {
                        timestamp(&node["completedAt"])
                    }
                });
            Some((
                recency,
                CheckItem {
                    id: s("id")?,
                    name: s("name")?,
                    url: http_url(&node["detailsUrl"]),
                    state: check_state(status),
                },
            ))
        }
        "StatusContext" => Some((
            timestamp(&node["createdAt"]),
            CheckItem {
                id: s("id")?,
                name: s("context")?,
                url: http_url(&node["targetUrl"]),
                state: check_state(node["state"].as_str()),
            },
        )),
        _ => None,
    }
}

fn overall(checks: &[CheckItem]) -> CheckState {
    if checks.is_empty() {
        CheckState::Neutral
    } else if checks.iter().any(|c| c.state == CheckState::Failed) {
        CheckState::Failed
    } else if checks.iter().any(|c| c.state == CheckState::Pending) {
        CheckState::Pending
    } else {
        CheckState::Passed
    }
}

fn nodes(connection: &Value) -> &[Value] {
    connection["nodes"].as_array().map_or(&[], Vec::as_slice)
}

/// The next cursor of a connection with more pages.
fn next_cursor(connection: &Value) -> ApiResult<Option<String>> {
    if connection["pageInfo"]["hasNextPage"] != true {
        return Ok(None);
    }
    connection["pageInfo"]["endCursor"]
        .as_str()
        .map(|c| Some(c.to_string()))
        .ok_or_else(|| ApiError::unavailable("GitHub returned an invalid pagination cursor."))
}

impl GitHubSource {
    pub fn new(gh: Arc<dyn GhRunner>) -> Self {
        Self {
            gh,
            no_merge_queue: Mutex::default(),
        }
    }

    /// `query { <selection> }` on `host`; the `data` object.
    async fn query(&self, host: &str, selection: &str) -> ApiResult<Value> {
        let args: Vec<String> = [
            "api",
            "graphql",
            "--hostname",
            host,
            "-f",
            &format!("query=query {{ {selection} }}"),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let out = self.gh.run(&std::env::temp_dir(), &args).await?;
        let body: Option<Value> = serde_json::from_str(&out.stdout).ok();
        let errors = body
            .as_ref()
            .and_then(|b| b["errors"].as_array())
            .filter(|e| !e.is_empty());
        if let Some(errors) = errors {
            let msg: Vec<&str> = errors
                .iter()
                .filter_map(|e| e["message"].as_str())
                .collect();
            return Err(ApiError::unavailable(format!(
                "GitHub could not read the pull request: {}",
                msg.join("; ")
            )));
        }
        if !out.success() {
            return Err(gh::error("api graphql", &out));
        }
        body.map(|mut b| b["data"].take())
            .ok_or_else(|| internal("gh api graphql returned bad JSON"))
    }

    async fn pull_request(&self, id: &Identity<'_>, fields: &str) -> ApiResult<Value> {
        let sel = format!(
            "repository(owner: {}, name: {}) {{ pullRequest(number: {}) {{ {fields} }} }}",
            quote(id.owner),
            quote(id.repo),
            id.number
        );
        let mut data = self.query(id.host, &sel).await?;
        let pr = data["repository"]["pullRequest"].take();
        if pr.is_null() {
            return Err(ApiError::not_found("GitHub has no such pull request"));
        }
        Ok(pr)
    }

    /// The nodes of a pull request connection's later pages.
    async fn rest(
        &self,
        id: &Identity<'_>,
        first: &Value,
        select: impl Fn(&str) -> String,
        extract: impl Fn(&mut Value) -> ApiResult<Value>,
        mut keep_going: impl FnMut(&[Value]) -> bool,
    ) -> ApiResult<Vec<Value>> {
        let mut out = nodes(first).to_vec();
        if !keep_going(nodes(first)) {
            return Ok(out);
        }
        let mut cursor = next_cursor(first)?;
        let mut seen = HashSet::new();
        while let Some(c) = cursor {
            if !seen.insert(c.clone()) || seen.len() > MAX_PAGES {
                return Err(ApiError::unavailable(
                    "GitHub returned an invalid pagination cursor.",
                ));
            }
            let mut pr = self.pull_request(id, &select(&c)).await?;
            let page = extract(&mut pr)?;
            out.extend(nodes(&page).iter().cloned());
            if !keep_going(nodes(&page)) {
                break;
            }
            cursor = next_cursor(&page)?;
        }
        Ok(out)
    }

    async fn first_page(&self, id: &Identity<'_>) -> ApiResult<Value> {
        let base = format!(
            "state headRefOid reviewDecision \
             statusCheckRollup {{ state {} }} {} {} {}",
            connection("contexts", CHECK_FIELDS, PAGE_SIZE, None),
            conversation(None),
            connection("reviews", REVIEW_FIELDS, PAGE_SIZE, None),
            connection(
                "reviewThreads",
                &format!("id {}", connection("comments", INLINE_FIELDS, 10, None)),
                REVIEW_THREAD_PAGE_SIZE,
                None
            ),
        );
        if lock(&self.no_merge_queue).contains(id.host) {
            return self.pull_request(id, &base).await;
        }
        match self
            .pull_request(id, &format!("{base} {MERGE_QUEUE_REMOVALS}"))
            .await
        {
            Err(e) if e.message.contains("MergeQueue") || e.message.contains("MERGE_QUEUE") => {
                lock(&self.no_merge_queue).insert(id.host.to_string());
                self.pull_request(id, &base).await
            }
            r => r,
        }
    }
}

#[async_trait]
impl ChangeRequestSource for GitHubSource {
    fn resolve(&self, url: &str) -> Option<String> {
        resolve(url)
    }

    fn describe(&self, url: &str) -> String {
        match identity(url) {
            Some(i) if i.host == "github.com" => format!("{}/{} #{}", i.owner, i.repo, i.number),
            Some(i) => format!("{}/{}/{} #{}", i.host, i.owner, i.repo, i.number),
            None => url.to_string(),
        }
    }

    async fn read(&self, url: &str, known: &Revisions) -> ApiResult<ChangeRequestSnapshot> {
        let id = identity(url).ok_or_else(|| ApiError::bad_request("not a pull request URL"))?;
        let pr = self.first_page(&id).await?;
        let state = match pr["state"].as_str() {
            Some("OPEN") => ChangeRequestState::Open,
            Some("CLOSED") => ChangeRequestState::Closed,
            Some("MERGED") => ChangeRequestState::Merged,
            _ => return Err(internal("GitHub returned an unknown pull request state")),
        };
        let head = pr["headRefOid"].as_str().unwrap_or_default().to_string();
        let mut activity: Vec<Activity> = nodes(&pr["timelineItems"])
            .iter()
            .filter_map(|n| {
                let reason = n["reason"].as_str();
                // The queue also records a removal when it merges the PR; the
                // state change reports that.
                if reason == Some("merged") {
                    return None;
                }
                Some(Activity {
                    id: n["id"].as_str()?.to_string(),
                    kind: ActivityKind::MergeQueueRemoval,
                    url: url.to_string(),
                    updated_at: None,
                    message: Some(match reason {
                        Some(r) => format!("Removed from the merge queue ({r})."),
                        None => "Removed from the merge queue.".to_string(),
                    }),
                })
            })
            .collect();

        let rollup = &pr["statusCheckRollup"];
        let mut checks = Vec::new();
        if !rollup.is_null() {
            let rollup_state = rollup["state"].clone();
            let head_for_pages = head.clone();
            let contexts = self
                .rest(
                    &id,
                    &rollup["contexts"],
                    |c| {
                        format!(
                            "headRefOid statusCheckRollup {{ state {} }}",
                            connection("contexts", CHECK_FIELDS, PAGE_SIZE, Some(c))
                        )
                    },
                    |pr| {
                        if pr["headRefOid"] != head_for_pages.as_str()
                            || pr["statusCheckRollup"]["state"] != rollup_state
                        {
                            return Err(ApiError::unavailable(
                                "The pull request checks changed during pagination.",
                            ));
                        }
                        Ok(pr["statusCheckRollup"]["contexts"].take())
                    },
                    |_| true,
                )
                .await?;
            // GitHub's rollup state also counts runs that a newer run of the same
            // check replaced.
            let mut latest: HashMap<String, (usize, i64)> = HashMap::new();
            for (recency, item) in contexts.iter().filter_map(check) {
                match latest.get_mut(&item.name) {
                    Some((i, seen)) if recency > *seen => {
                        *seen = recency;
                        checks[*i] = item;
                    }
                    Some(_) => {}
                    None => {
                        latest.insert(item.name.clone(), (checks.len(), recency));
                        checks.push(item);
                    }
                }
            }
        }

        // Pages run from the most recently updated comment back. Stop once a
        // page reaches comments older than one whose stored revision still
        // matches GitHub's `updatedAt`, after reading every comment that
        // shares that time: a non-edit `updatedAt` bump never cuts off older
        // edits ahead of it.
        let mut committed: Option<String> = None;
        let comments = self
            .rest(
                &id,
                &pr["comments"],
                |c| conversation(Some(c)),
                |pr| Ok(pr["comments"].take()),
                |page| {
                    for c in page.iter().rev() {
                        let (Some(cid), Some(updated)) =
                            (c["id"].as_str(), c["updatedAt"].as_str())
                        else {
                            continue;
                        };
                        if committed.is_none() && known.get(cid).is_some_and(|r| r == updated) {
                            committed = Some(updated.to_string());
                        }
                        if committed.as_deref().is_some_and(|at| updated < at) {
                            return false;
                        }
                    }
                    true
                },
            )
            .await?;
        for c in &comments {
            if let (Some(id), Some(u), Some(created)) =
                (c["id"].as_str(), c["url"].as_str(), c["createdAt"].as_str())
            {
                activity.push(Activity {
                    id: id.into(),
                    kind: ActivityKind::Comment,
                    url: u.into(),
                    updated_at: Some(c["lastEditedAt"].as_str().unwrap_or(created).into()),
                    message: None,
                });
            }
        }

        let reviews = self
            .rest(
                &id,
                &pr["reviews"],
                |c| connection("reviews", REVIEW_FIELDS, PAGE_SIZE, Some(c)),
                |pr| Ok(pr["reviews"].take()),
                |_| true,
            )
            .await?;
        for r in &reviews {
            if let (Some(id), Some(u), Some(submitted)) = (
                r["id"].as_str(),
                r["url"].as_str(),
                r["submittedAt"].as_str(),
            ) {
                activity.push(Activity {
                    id: id.into(),
                    kind: ActivityKind::Review,
                    url: u.into(),
                    updated_at: Some(r["lastEditedAt"].as_str().unwrap_or(submitted).into()),
                    message: None,
                });
            }
        }

        let thread_fields = format!("id {}", connection("comments", INLINE_FIELDS, 10, None));
        let threads = self
            .rest(
                &id,
                &pr["reviewThreads"],
                |c| {
                    connection(
                        "reviewThreads",
                        &thread_fields,
                        REVIEW_THREAD_PAGE_SIZE,
                        Some(c),
                    )
                },
                |pr| Ok(pr["reviewThreads"].take()),
                |_| true,
            )
            .await?;
        for t in &threads {
            let mut inline = nodes(&t["comments"]).to_vec();
            let mut cursor = next_cursor(&t["comments"])?;
            let mut pages = 0;
            while let (Some(c), Some(thread_id)) = (cursor, t["id"].as_str()) {
                pages += 1;
                if pages > MAX_PAGES {
                    return Err(ApiError::unavailable(
                        "GitHub returned an invalid pagination cursor.",
                    ));
                }
                let sel = format!(
                    "node(id: {}) {{ ... on PullRequestReviewThread {{ {} }} }}",
                    quote(thread_id),
                    connection("comments", INLINE_FIELDS, PAGE_SIZE, Some(&c))
                );
                let mut data = self.query(id.host, &sel).await?;
                let page = data["node"]["comments"].take();
                inline.extend(nodes(&page).iter().cloned());
                cursor = next_cursor(&page)?;
            }
            for c in &inline {
                if let (Some(id), Some(u), Some(published)) = (
                    c["id"].as_str(),
                    c["url"].as_str(),
                    c["publishedAt"].as_str(),
                ) {
                    activity.push(Activity {
                        id: id.into(),
                        kind: ActivityKind::InlineComment,
                        url: u.into(),
                        updated_at: Some(c["lastEditedAt"].as_str().unwrap_or(published).into()),
                        message: None,
                    });
                }
            }
        }

        let checks_state = overall(&checks);
        Ok(ChangeRequestSnapshot {
            status: ChangeRequestStatus {
                state,
                head_sha: head,
                checks_state,
                checks,
                review_decision: pr["reviewDecision"].as_str().map(str::to_string),
            },
            activity,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gh::GhOutput;
    use serde_json::json;
    use std::path::Path;

    #[test]
    fn resolves_pull_request_urls_to_one_canonical_address() {
        assert_eq!(
            resolve("https://GitHub.com/Owner/Repo/pull/42/?x=1#issuecomment-1").as_deref(),
            Some("https://github.com/owner/repo/pull/42")
        );
        assert_eq!(
            resolve("https://github.example.com/o/r.js/pull/7").as_deref(),
            Some("https://github.example.com/o/r.js/pull/7")
        );
        assert_eq!(
            resolve("HTTPS://GitHub.com./O/R/PULL/01").as_deref(),
            Some("https://github.com/o/r/pull/1")
        );
        for bad in [
            "https://github.com/o/r/issues/1",
            "https://github.com/o/r/pull/0",
            "https://github.com/o/../pull/1",
            "https://user@github.com/o/r/pull/1",
            "http://github.com/o/r/pull/1",
            "https://github.com:444/o/r/pull/1",
            "https://github.com/o/r/pull/1//",
            "https://gitlab.com/org/app/-/merge_requests/9",
        ] {
            assert_eq!(resolve(bad), None, "{bad}");
        }
        let s = GitHubSource::new(Arc::new(Scripted::default()));
        assert_eq!(s.describe("https://github.com/o/r/pull/4"), "o/r #4");
        assert_eq!(
            s.describe("https://ghe.example.com/o/r/pull/4"),
            "ghe.example.com/o/r #4"
        );
    }

    /// Answers each `gh api graphql` with the next scripted body; records queries.
    #[derive(Default)]
    pub(crate) struct Scripted {
        pub answers: Mutex<Vec<Value>>,
        pub queries: Mutex<Vec<Vec<String>>>,
    }

    #[async_trait]
    impl GhRunner for Scripted {
        async fn run(&self, _cwd: &Path, args: &[String]) -> ApiResult<GhOutput> {
            lock(&self.queries).push(args.to_vec());
            let mut a = lock(&self.answers);
            if a.is_empty() {
                return Ok(GhOutput::fail(1, "no scripted answer"));
            }
            Ok(GhOutput::ok(a.remove(0).to_string()))
        }
    }

    fn page(nodes: Value) -> Value {
        json!({"pageInfo": {"hasNextPage": false, "endCursor": null}, "nodes": nodes})
    }

    pub(crate) fn pr_body(extra: Value) -> Value {
        let mut pr = json!({
            "state": "OPEN",
            "headRefOid": "aaa",
            "reviewDecision": "REVIEW_REQUIRED",
            "statusCheckRollup": {"state": "FAILURE", "contexts": page(json!([
                {"__typename": "CheckRun", "id": "c1", "name": "build", "status": "COMPLETED",
                 "conclusion": "FAILURE", "detailsUrl": "https://github.com/o/r/actions/runs/1",
                 "checkSuite": {"workflowRun": {"databaseId": 1}}},
                {"__typename": "CheckRun", "id": "c2", "name": "build", "status": "COMPLETED",
                 "conclusion": "SUCCESS", "detailsUrl": "javascript:alert(1)",
                 "checkSuite": {"workflowRun": {"databaseId": 2}}},
                {"__typename": "StatusContext", "id": "s1", "context": "lint", "state": "PENDING",
                 "createdAt": "2026-11-27T10:00:00Z"},
            ]))},
            "comments": page(json!([])),
            "reviews": page(json!([
                {"id": "r1", "url": "https://github.com/o/r/pull/4#pullrequestreview-1",
                 "submittedAt": "2026-11-27T10:00:00Z"},
                {"id": "r2", "url": "https://github.com/o/r/pull/4#pullrequestreview-2",
                 "submittedAt": null},
            ])),
            "reviewThreads": page(json!([])),
            "timelineItems": {"nodes": [{"id": "q1", "reason": "CI failed"}, {"id": "q2", "reason": "merged"}]},
        });
        if let (Some(pr), Some(extra)) = (pr.as_object_mut(), extra.as_object()) {
            for (k, v) in extra {
                pr.insert(k.clone(), v.clone());
            }
        }
        json!({"data": {"repository": {"pullRequest": pr}}})
    }

    #[tokio::test]
    async fn reads_checks_reviews_and_merge_queue_removals() -> anyhow::Result<()> {
        let gh = Arc::new(Scripted::default());
        lock(&gh.answers).push(pr_body(json!({})));
        let s = GitHubSource::new(gh.clone());
        let snap = s
            .read("https://ghe.example.com/o/r/pull/4", &Revisions::new())
            .await?;
        assert_eq!(snap.status.state, ChangeRequestState::Open);
        assert_eq!(
            snap.status.review_decision.as_deref(),
            Some("REVIEW_REQUIRED")
        );
        // The newer run of `build` replaces the failed one; an unsafe URL is dropped.
        assert_eq!(
            snap.status.checks,
            [
                CheckItem {
                    id: "c2".into(),
                    name: "build".into(),
                    url: None,
                    state: CheckState::Passed
                },
                CheckItem {
                    id: "s1".into(),
                    name: "lint".into(),
                    url: None,
                    state: CheckState::Pending
                },
            ]
        );
        assert_eq!(snap.status.checks_state, CheckState::Pending);
        let ids: Vec<&str> = snap.activity.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["q1", "r1"]);
        assert_eq!(
            snap.activity[0].message.as_deref(),
            Some("Removed from the merge queue (CI failed).")
        );
        let q = &lock(&gh.queries)[0];
        assert_eq!(&q[..4], ["api", "graphql", "--hostname", "ghe.example.com"]);
        assert!(q[5].contains("pullRequest(number: 4)"), "{}", q[5]);
        Ok(())
    }

    #[tokio::test]
    async fn follows_later_pages() -> anyhow::Result<()> {
        let gh = Arc::new(Scripted::default());
        lock(&gh.answers).push(pr_body(json!({
            "reviews": {"pageInfo": {"hasNextPage": true, "endCursor": "R1"}, "nodes": [
                {"id": "r1", "url": "https://github.com/o/r/pull/4#r1", "submittedAt": "t"}]},
        })));
        lock(&gh.answers).push(json!({"data": {"repository": {"pullRequest": {
            "reviews": page(json!([{"id": "r9", "url": "https://github.com/o/r/pull/4#r9", "submittedAt": "t"}]))
        }}}}));
        let s = GitHubSource::new(gh.clone());
        let snap = s
            .read("https://github.com/o/r/pull/4", &Revisions::new())
            .await?;
        let ids: Vec<&str> = snap.activity.iter().map(|a| a.id.as_str()).collect();
        assert_eq!(ids, ["q1", "r1", "r9"]);
        assert!(lock(&gh.queries)[1][5].contains("after: \"R1\""));
        Ok(())
    }

    /// TS 229e1bd7f: comments carry their edit time; paging stops at the
    /// newest comment whose revision the watch already has.
    #[tokio::test]
    async fn edited_comments_carry_their_revision_and_paging_stops_at_known_ones()
    -> anyhow::Result<()> {
        let comment = |id: &str, created: &str, updated: &str, edited: Option<&str>| {
            json!({"id": id, "url": format!("https://github.com/o/r/pull/4#issuecomment-{id}"),
                   "createdAt": created, "updatedAt": updated,
                   "lastEditedAt": edited})
        };
        let gh = Arc::new(Scripted::default());
        lock(&gh.answers).push(pr_body(json!({
            "comments": {"pageInfo": {"hasNextPage": true, "endCursor": "C1"}, "nodes": [
                comment("old", "2026-11-27T09:00:00Z", "2026-11-27T09:00:00Z", None),
                comment("summary", "2026-11-27T09:00:00Z", "2026-11-27T11:00:00Z", Some("2026-11-27T11:00:00Z")),
            ]},
        })));
        lock(&gh.answers).push(json!({"data": {"repository": {"pullRequest": {
            "comments": {"pageInfo": {"hasNextPage": true, "endCursor": "C2"}, "nodes": [
                comment("ancient", "2026-11-27T08:00:00Z", "2026-11-27T08:00:00Z", None),
            ]},
        }}}}));
        let s = GitHubSource::new(gh.clone());
        let mut known = Revisions::new();
        known.insert("old".into(), "2026-11-27T09:00:00Z".into());
        let snap = s.read("https://github.com/o/r/pull/4", &known).await?;
        // `old` is known at its revision; the page before it holds only older
        // comments, so the third page is never asked for.
        assert_eq!(lock(&gh.queries).len(), 2);
        assert!(lock(&gh.queries)[1][5].contains("before: \"C1\""));
        let revs: Vec<(&str, Option<&str>)> = snap
            .activity
            .iter()
            .filter(|a| a.kind == ActivityKind::Comment)
            .map(|a| (a.id.as_str(), a.updated_at.as_deref()))
            .collect();
        assert_eq!(
            revs,
            [
                ("old", Some("2026-11-27T09:00:00Z")),
                ("summary", Some("2026-11-27T11:00:00Z")),
                ("ancient", Some("2026-11-27T08:00:00Z")),
            ]
        );
        let review = snap.activity.iter().find(|a| a.id == "r1");
        assert_eq!(
            review.and_then(|a| a.updated_at.as_deref()),
            Some("2026-11-27T10:00:00Z")
        );
        Ok(())
    }
}
