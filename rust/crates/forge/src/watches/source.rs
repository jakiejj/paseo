//! What a forge tells a change-request watch, and the seam each forge
//! implements (TS `change-request-source.ts` and `change-request-router.ts`).
//! Nothing outside a [`ChangeRequestSource`] knows which forge a URL is on.

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use paseo_core::{ApiError, ApiResult};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ChangeRequestState {
    Open,
    Closed,
    Merged,
}

impl ChangeRequestState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Closed => "closed",
            Self::Merged => "merged",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum CheckState {
    Pending,
    Failed,
    Passed,
    Neutral,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CheckItem {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub state: CheckState,
}

/// The part of a change request a watch keeps as its baseline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ChangeRequestStatus {
    pub state: ChangeRequestState,
    pub head_sha: String,
    pub checks_state: CheckState,
    pub checks: Vec<CheckItem>,
    pub review_decision: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    Comment,
    InlineComment,
    Review,
    Approval,
    MergeQueueRemoval,
}

impl ActivityKind {
    /// As the update lines name it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::InlineComment => "inline comment",
            Self::Review => "review",
            Self::Approval => "approval",
            Self::MergeQueueRemoval => "merge queue removal",
        }
    }
}

/// A comment, review or other event on the change request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    pub id: String,
    pub kind: ActivityKind,
    pub url: String,
    /// The revision of an editable item (its last edit, else its creation),
    /// in a form that orders like time. A later revision of a seen item is an
    /// edit, reported as `Updated <kind>`.
    pub updated_at: Option<String>,
    /// The forge's own line for it; default `New <kind>: <url>`.
    pub message: Option<String>,
}

/// One read of a change request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRequestSnapshot {
    pub status: ChangeRequestStatus,
    pub activity: Vec<Activity>,
}

/// One forge's change requests. A watch polls [`Self::read`]; the source
/// does its own paging and rate limiting.
#[async_trait]
pub trait ChangeRequestSource: Send + Sync {
    /// The canonical address of `url`; `None` when it is not one of this
    /// forge's change requests.
    fn resolve(&self, url: &str) -> Option<String>;
    /// A short name for a canonical address (`owner/repo #42`).
    fn describe(&self, url: &str) -> String;
    /// The change request now. `known` is the activity the watch has seen,
    /// with its revisions: a source may stop paging once it reaches what
    /// it already reported.
    async fn read(&self, url: &str, known: &Revisions) -> ApiResult<ChangeRequestSnapshot>;
}

/// The registered sources by forge id, asked in order.
#[derive(Clone, Default)]
pub struct Router {
    sources: Vec<(String, Arc<dyn ChangeRequestSource>)>,
}

impl Router {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with(mut self, forge: &str, source: Arc<dyn ChangeRequestSource>) -> Self {
        self.sources.push((forge.to_string(), source));
        self
    }

    pub fn source(&self, forge: &str) -> Option<&Arc<dyn ChangeRequestSource>> {
        self.sources
            .iter()
            .find(|(id, _)| id == forge)
            .map(|(_, s)| s)
    }

    pub fn sources(&self) -> impl Iterator<Item = (&str, &Arc<dyn ChangeRequestSource>)> {
        self.sources.iter().map(|(id, s)| (id.as_str(), s))
    }

    /// `(forge, canonical url)` for a URL a user gave.
    pub fn resolve(&self, input: &str) -> ApiResult<(String, String)> {
        let trimmed = input.trim();
        let host = url_host(trimmed)
            .ok_or_else(|| ApiError::bad_request("Enter a supported change request URL."))?;
        self.sources
            .iter()
            .find_map(|(forge, s)| s.resolve(trimmed).map(|url| (forge.clone(), url)))
            .ok_or_else(|| {
                ApiError::bad_request(format!(
                    "Could not recognize a supported forge for host {host}."
                ))
            })
    }
}

/// The lowercase host of an `http(s)` URL without credentials.
pub fn url_host(input: &str) -> Option<String> {
    if input.is_empty() || input.chars().any(char::is_whitespace) {
        return None;
    }
    let (scheme, rest) = input.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return None;
    }
    let host = authority
        .rsplit_once(':')
        .map_or(authority, |(h, _)| h)
        .trim_end_matches('.')
        .to_ascii_lowercase();
    (!host.is_empty()).then_some(host)
}

/// `activity id -> revision` a watch has seen.
pub type Revisions = BTreeMap<String, String>;
