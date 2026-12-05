use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Stable error codes. Clients branch on `code`, never on `message`.
///
/// One situation, one code, in every crate:
///
/// | Situation | Code |
/// | --- | --- |
/// | Malformed params, invalid value, a path that is not a directory | `bad_request` |
/// | Id or path that does not exist (includes a path that won't canonicalise) | `not_found` |
/// | Feature not built in or not configured (no LLM key and no peer) | `unsupported` |
/// | Missing or bad token | `unauthorized` |
/// | Caller lacks the perm or the workspace is outside its scope | `forbidden` |
/// | State clash: id in use, archived target, git refused the operation | `conflict` |
/// | The host is missing something the call needs that the user must set up (no jj, too old a jj) | `failed_precondition` |
/// | Something outside the request failed or is not there right now: spawn failure, timeout, no home directory, a child process exited mid-call | `unavailable` |
/// | The caller cancelled the call | `cancelled` |
/// | Database or invariant failure the caller can't fix | `internal` |
pub mod code {
    pub const BAD_REQUEST: &str = "bad_request";
    pub const NOT_FOUND: &str = "not_found";
    pub const UNKNOWN_METHOD: &str = "unknown_method";
    pub const UNSUPPORTED: &str = "unsupported";
    pub const UNAUTHORIZED: &str = "unauthorized";
    pub const FORBIDDEN: &str = "forbidden";
    pub const CONFLICT: &str = "conflict";
    pub const FAILED_PRECONDITION: &str = "failed_precondition";
    pub const UNAVAILABLE: &str = "unavailable";
    pub const CANCELLED: &str = "cancelled";
    /// A per-connection limit (calls in flight, subscriptions) was hit.
    pub const LIMIT_EXCEEDED: &str = "limit_exceeded";
    pub const VERSION_MISMATCH: &str = "version_mismatch";
    pub const INTERNAL: &str = "internal";
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct ApiError {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl ApiError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_string(),
            message: message.into(),
            data: None,
        }
    }
    pub fn with_data(mut self, data: Value) -> Self {
        self.data = Some(data);
        self
    }
    pub fn bad_request(m: impl Into<String>) -> Self {
        Self::new(code::BAD_REQUEST, m)
    }
    pub fn not_found(m: impl Into<String>) -> Self {
        Self::new(code::NOT_FOUND, m)
    }
    pub fn unsupported(m: impl Into<String>) -> Self {
        Self::new(code::UNSUPPORTED, m)
    }
    pub fn forbidden(m: impl Into<String>) -> Self {
        Self::new(code::FORBIDDEN, m)
    }
    pub fn conflict(m: impl Into<String>) -> Self {
        Self::new(code::CONFLICT, m)
    }
    pub fn failed_precondition(m: impl Into<String>) -> Self {
        Self::new(code::FAILED_PRECONDITION, m)
    }
    pub fn unavailable(m: impl Into<String>) -> Self {
        Self::new(code::UNAVAILABLE, m)
    }
    pub fn cancelled() -> Self {
        Self::new(code::CANCELLED, "cancelled")
    }
    pub fn limit_exceeded(m: impl Into<String>) -> Self {
        Self::new(code::LIMIT_EXCEEDED, m)
    }
    pub fn internal(m: impl Into<String>) -> Self {
        Self::new(code::INTERNAL, m)
    }

    /// Map an I/O error by its kind: `NotFound` → `not_found`,
    /// `PermissionDenied` → `forbidden`, `AlreadyExists` → `conflict`,
    /// `InvalidInput` → `bad_request`, `TimedOut` → `unavailable`, else `internal`.
    pub fn from_io(e: &std::io::Error) -> Self {
        use std::io::ErrorKind as K;
        let code = match e.kind() {
            K::NotFound => code::NOT_FOUND,
            K::PermissionDenied => code::FORBIDDEN,
            K::AlreadyExists => code::CONFLICT,
            K::InvalidInput => code::BAD_REQUEST,
            K::TimedOut => code::UNAVAILABLE,
            _ => code::INTERNAL,
        };
        Self::new(code, e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    #[test]
    fn from_io_maps_kinds() {
        let c = |k| ApiError::from_io(&io::Error::new(k, "x")).code;
        assert_eq!(c(io::ErrorKind::NotFound), code::NOT_FOUND);
        assert_eq!(c(io::ErrorKind::PermissionDenied), code::FORBIDDEN);
        assert_eq!(c(io::ErrorKind::AlreadyExists), code::CONFLICT);
        assert_eq!(c(io::ErrorKind::TimedOut), code::UNAVAILABLE);
        assert_eq!(c(io::ErrorKind::Other), code::INTERNAL);
        assert_eq!(ApiError::cancelled().code, code::CANCELLED);
    }
}
