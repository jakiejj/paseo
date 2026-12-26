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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Activity {
    pub id: String,
    pub kind: ActivityKind,
    pub url: String,
    pub updated_at: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangeRequestSnapshot {
    pub status: ChangeRequestStatus,
    pub activity: Vec<Activity>,
}

#[async_trait]
pub trait ChangeRequestSource: Send + Sync {
    fn resolve(&self, url: &str) -> Option<String>;
    fn describe(&self, url: &str) -> String;
    async fn read(&self, url: &str, known: &Revisions) -> ApiResult<ChangeRequestSnapshot>;
}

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

pub type Revisions = BTreeMap<String, String>;
