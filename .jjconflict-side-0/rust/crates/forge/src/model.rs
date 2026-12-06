//! `gh pr view --json` output and what the daemon reports from it.
//!
//! gh's JSON is loose: `reviewDecision` is `""` when there is none, pending
//! check runs carry `completedAt: "0001-01-01T00:00:00Z"`, and the rollup mixes
//! check runs and commit statuses. Parsing never fails on an odd field; a check
//! it cannot read is dropped.

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Fields asked of `gh pr view --json`.
pub const PR_FIELDS: &str = "number,url,title,state,isDraft,baseRefName,headRefName,headRefOid,mergedAt,reviewDecision,mergeable,mergeStateStatus,statusCheckRollup";

/// Raw `gh pr view --json PR_FIELDS`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct GhPr {
    number: u64,
    #[serde(default)]
    url: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    is_draft: bool,
    #[serde(default)]
    base_ref_name: String,
    #[serde(default)]
    head_ref_name: String,
    #[serde(default)]
    head_ref_oid: Option<String>,
    #[serde(default)]
    merged_at: Option<String>,
    #[serde(default)]
    review_decision: Option<String>,
    #[serde(default)]
    mergeable: Option<String>,
    #[serde(default)]
    merge_state_status: Option<String>,
    #[serde(default)]
    status_check_rollup: Option<Value>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PrState {
    Open,
    Closed,
    Merged,
}

impl PrState {
    pub fn as_str(self) -> &'static str {
        match self {
            PrState::Open => "open",
            PrState::Closed => "closed",
            PrState::Merged => "merged",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "open" => Some(PrState::Open),
            "closed" => Some(PrState::Closed),
            "merged" => Some(PrState::Merged),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReviewDecision {
    Approved,
    ChangesRequested,
    ReviewRequired,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mergeable {
    Mergeable,
    Conflicting,
    Unknown,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum CheckStatus {
    Pending,
    Success,
    Failure,
    Cancelled,
    Skipped,
}

/// All checks together.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ChecksState {
    /// No checks reported.
    None,
    Pending,
    Success,
    Failure,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct Check {
    pub name: String,
    pub status: CheckStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Actions workflow of a check run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workflow: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct PullRequest {
    pub number: u64,
    pub url: String,
    pub title: String,
    pub state: PrState,
    pub draft: bool,
    pub base: String,
    pub head: String,
    /// The PR's head commit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged_at: Option<String>,
    /// `None` when the repository requires no review.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review_decision: Option<ReviewDecision>,
    pub mergeable: Mergeable,
    /// GitHub's `mergeStateStatus`, lowercased (`clean`, `blocked`, `behind`,
    /// `dirty`, `unstable`, `draft`, `has_hooks`, `unknown`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merge_state: Option<String>,
    pub checks: Vec<Check>,
    pub checks_state: ChecksState,
}

/// `forge.status` result and `forge.status` topic payload.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema, PartialEq)]
pub struct ForgeStatus {
    pub workspace_id: String,
    /// The workspace's bookmark, once it is on a remote; absent before the
    /// first push ("Not pushed").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bookmark: Option<String>,
    /// The bookmark's pull request (open, else the latest closed or merged
    /// one); `None` when there is none.
    #[serde(default)]
    pub pr: Option<PullRequest>,
}

/// gh prints Go's zero time for unset timestamps.
fn time(s: Option<String>) -> Option<String> {
    s.filter(|t| !t.is_empty() && !t.starts_with("0001-01-01"))
}

pub fn parse_pr(json: &str) -> Result<PullRequest, serde_json::Error> {
    let raw: GhPr = serde_json::from_str(json)?;
    let merged_at = time(raw.merged_at);
    let state = match raw.state.to_ascii_uppercase().as_str() {
        _ if merged_at.is_some() => PrState::Merged,
        "MERGED" => PrState::Merged,
        "CLOSED" => PrState::Closed,
        _ => PrState::Open,
    };
    let review_decision = match raw.review_decision.as_deref() {
        Some("APPROVED") => Some(ReviewDecision::Approved),
        Some("CHANGES_REQUESTED") => Some(ReviewDecision::ChangesRequested),
        Some("REVIEW_REQUIRED") => Some(ReviewDecision::ReviewRequired),
        _ => None,
    };
    let mergeable = match raw.mergeable.as_deref() {
        Some("MERGEABLE") => Mergeable::Mergeable,
        Some("CONFLICTING") => Mergeable::Conflicting,
        _ => Mergeable::Unknown,
    };
    let checks = raw
        .status_check_rollup
        .map(|v| parse_rollup(&v))
        .unwrap_or_default();
    let checks_state = checks_state(&checks);
    Ok(PullRequest {
        number: raw.number,
        url: raw.url,
        title: raw.title,
        state,
        draft: raw.is_draft,
        base: raw.base_ref_name,
        head: raw.head_ref_name,
        head_sha: raw.head_ref_oid.filter(|s| !s.is_empty()),
        merged_at,
        review_decision,
        mergeable,
        merge_state: raw
            .merge_state_status
            .filter(|s| !s.is_empty())
            .map(|s| s.to_ascii_lowercase()),
        checks,
        checks_state,
    })
}

/// One rollup node, either kind.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Node {
    #[serde(default, rename = "__typename")]
    typename: String,
    // CheckRun
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    details_url: Option<String>,
    #[serde(default)]
    workflow_name: Option<String>,
    #[serde(default)]
    completed_at: Option<String>,
    // StatusContext
    #[serde(default)]
    context: Option<String>,
    #[serde(default)]
    state: Option<String>,
    #[serde(default)]
    target_url: Option<String>,
    #[serde(default)]
    created_at: Option<String>,
    // Both
    #[serde(default)]
    started_at: Option<String>,
}

/// `statusCheckRollup` is a list of nodes (gh) or `{contexts: [...]}` (the
/// GraphQL shape). A check that ran more than once (a re-run) keeps its latest
/// run.
pub fn parse_rollup(v: &Value) -> Vec<Check> {
    let nodes = match v {
        Value::Array(a) => a,
        Value::Object(o) => match o.get("contexts") {
            Some(Value::Array(a)) => a,
            Some(Value::Object(c)) => match c.get("nodes") {
                Some(Value::Array(a)) => a,
                _ => return Vec::new(),
            },
            _ => return Vec::new(),
        },
        _ => return Vec::new(),
    };
    let mut out: Vec<Check> = Vec::new();
    let mut recency: HashMap<String, (usize, String)> = HashMap::new();
    for n in nodes {
        let Ok(n) = serde_json::from_value::<Node>(n.clone()) else {
            continue;
        };
        let (check, when) = match n.typename.as_str() {
            "CheckRun" => {
                let Some(name) = n.name.filter(|s| !s.is_empty()) else {
                    continue;
                };
                let when = time(n.completed_at)
                    .or(time(n.started_at))
                    .unwrap_or_default();
                let check = Check {
                    name,
                    status: run_status(n.status.as_deref(), n.conclusion.as_deref()),
                    url: n.details_url.filter(|s| !s.is_empty()),
                    workflow: n.workflow_name.filter(|s| !s.is_empty()),
                };
                (check, when)
            }
            "StatusContext" => {
                let Some(name) = n.context.filter(|s| !s.is_empty()) else {
                    continue;
                };
                let when = time(n.created_at)
                    .or(time(n.started_at))
                    .unwrap_or_default();
                let check = Check {
                    name,
                    status: context_status(n.state.as_deref()),
                    url: n.target_url.filter(|s| !s.is_empty()),
                    workflow: None,
                };
                (check, when)
            }
            _ => continue,
        };
        // RFC 3339 UTC strings order like the times they name.
        match recency.get_mut(&check.name) {
            Some((i, seen)) if when >= *seen => {
                *seen = when;
                out[*i] = check;
            }
            Some(_) => {}
            None => {
                recency.insert(check.name.clone(), (out.len(), when));
                out.push(check);
            }
        }
    }
    out
}

fn run_status(status: Option<&str>, conclusion: Option<&str>) -> CheckStatus {
    if status != Some("COMPLETED") {
        return CheckStatus::Pending;
    }
    match conclusion {
        Some("SUCCESS") => CheckStatus::Success,
        Some("FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE") => {
            CheckStatus::Failure
        }
        Some("CANCELLED") => CheckStatus::Cancelled,
        Some("SKIPPED" | "NEUTRAL" | "STALE") => CheckStatus::Skipped,
        _ => CheckStatus::Pending,
    }
}

fn context_status(state: Option<&str>) -> CheckStatus {
    match state {
        Some("SUCCESS") => CheckStatus::Success,
        Some("FAILURE" | "ERROR") => CheckStatus::Failure,
        _ => CheckStatus::Pending,
    }
}

/// Any failure (a cancelled run counts) fails; else anything pending is
/// pending; else success. Only skipped checks count as success too.
pub fn checks_state(checks: &[Check]) -> ChecksState {
    if checks.is_empty() {
        ChecksState::None
    } else if checks
        .iter()
        .any(|c| matches!(c.status, CheckStatus::Failure | CheckStatus::Cancelled))
    {
        ChecksState::Failure
    } else if checks.iter().any(|c| c.status == CheckStatus::Pending) {
        ChecksState::Pending
    } else {
        ChecksState::Success
    }
}

/// `https://github.com/o/r/pull/12` → 12. gh prints the new PR's URL last.
pub fn pr_number_from_url(s: &str) -> Option<u64> {
    let url = s
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.contains("/pull/"))?;
    url.rsplit_once("/pull/")?
        .1
        .split(['/', '?', '#'])
        .next()?
        .parse()
        .ok()
}

/// The new PR's URL from `gh pr create` stdout.
pub fn pr_url(stdout: &str) -> Option<String> {
    stdout
        .lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with("http") && l.contains("/pull/"))
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPEN: &str = include_str!("../tests/fixtures/pr_view_open.json");
    const MERGED: &str = include_str!("../tests/fixtures/pr_view_merged.json");
    const LEGACY: &str = include_str!("../tests/fixtures/pr_view_rollup_contexts.json");

    #[test]
    fn parses_an_open_pr_with_mixed_checks() -> anyhow::Result<()> {
        let pr = parse_pr(OPEN)?;
        assert_eq!(pr.number, 42);
        assert_eq!(pr.state, PrState::Open);
        assert!(!pr.draft);
        assert_eq!(pr.head, "feat/login");
        assert_eq!(pr.base, "main");
        assert_eq!(pr.merged_at, None, "zero time is no time");
        assert_eq!(pr.review_decision, Some(ReviewDecision::ReviewRequired));
        assert_eq!(pr.mergeable, Mergeable::Mergeable);
        assert_eq!(pr.merge_state.as_deref(), Some("blocked"));
        let names: Vec<_> = pr.checks.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["build", "lint", "test", "ci/circleci", "codecov"]);
        let by = |n: &str| pr.checks.iter().find(|c| c.name == n).map(|c| c.status);
        assert_eq!(by("build"), Some(CheckStatus::Success));
        // `test` failed, then a re-run is in progress: the latest run wins.
        assert_eq!(by("test"), Some(CheckStatus::Pending));
        assert_eq!(by("lint"), Some(CheckStatus::Skipped));
        assert_eq!(by("ci/circleci"), Some(CheckStatus::Failure));
        assert_eq!(by("codecov"), Some(CheckStatus::Pending));
        assert_eq!(pr.checks[0].workflow.as_deref(), Some("CI"));
        assert_eq!(pr.checks_state, ChecksState::Failure);
        Ok(())
    }

    #[test]
    fn parses_a_merged_pr() -> anyhow::Result<()> {
        let pr = parse_pr(MERGED)?;
        assert_eq!(pr.state, PrState::Merged);
        assert_eq!(pr.review_decision, Some(ReviewDecision::Approved));
        assert_eq!(pr.mergeable, Mergeable::Unknown);
        assert_eq!(
            pr.head_sha.as_deref(),
            Some("9f2c1e0b7a6d5c4b3a291807f6e5d4c3b2a19080")
        );
        assert_eq!(pr.checks_state, ChecksState::Success);
        Ok(())
    }

    #[test]
    fn parses_the_contexts_rollup_shape_and_empty_review() -> anyhow::Result<()> {
        let pr = parse_pr(LEGACY)?;
        assert_eq!(pr.review_decision, None, "\"\" is no decision");
        assert_eq!(pr.state, PrState::Closed);
        assert!(pr.draft);
        assert_eq!(pr.checks.len(), 1);
        assert_eq!(pr.checks_state, ChecksState::Success);
        Ok(())
    }

    #[test]
    fn tolerates_missing_and_odd_fields() -> anyhow::Result<()> {
        let pr = parse_pr(r#"{"number":7,"statusCheckRollup":null,"mergeable":"WHAT"}"#)?;
        assert_eq!(pr.state, PrState::Open);
        assert_eq!(pr.checks_state, ChecksState::None);
        assert_eq!(pr.mergeable, Mergeable::Unknown);
        assert!(parse_rollup(&serde_json::json!([{"__typename":"Other"}, 5])).is_empty());
        Ok(())
    }

    #[test]
    fn reads_the_created_pr_url() {
        let out = "\nCreating pull request for feat into main in o/r\n\nhttps://github.com/o/r/pull/108\n";
        assert_eq!(
            pr_url(out).as_deref(),
            Some("https://github.com/o/r/pull/108")
        );
        assert_eq!(pr_number_from_url(out), Some(108));
        assert_eq!(
            pr_number_from_url("https://ghe.example.com/o/r/pull/9#x"),
            Some(9)
        );
        assert_eq!(pr_number_from_url("nothing"), None);
    }
}
