//! Wire protocol (DESIGN.md D1).
//!
//! One connection carries two primitives: calls and subscriptions. Control
//! messages are JSON. Binary data (terminal output, file chunks, audio) rides on
//! numbered channels. When `hello` negotiates a codec (`zstd`, else
//! `deflate`), every server frame, control included, is a binary WebSocket
//! frame compressed with a per-channel stream (channel 0 carries control JSON).

pub mod codec;
pub mod envelope;
pub mod error;
pub mod frame;
pub mod types;

pub use envelope::*;
pub use error::*;
pub use frame::*;

/// Bumped on any breaking wire change. Every host in a cluster runs the same
/// build; a mismatch is refused (D7).
pub const PROTOCOL_VERSION: u32 = 1;

/// The build version. A cluster member on another version shows
/// `update_required` until `cluster.update` brings it level (V3 W3).
pub const BUILD_VERSION: &str = env!("CARGO_PKG_VERSION");

/// The short commit the build came from (build.rs), or empty when unknown.
pub const BUILD_REVISION: &str = env!("PASEO_BUILD_REVISION");

/// The committer time of [`BUILD_REVISION`], Pacific `YYMMDDHHMM` (build.rs, or PASEO_BUILD_STAMP
/// from the build script). Empty when unknown.
pub const BUILD_STAMP: &str = env!("PASEO_BUILD_STAMP");

/// The one version string shown to people: `<stamp>-<first 8 of revision>` (e.g.
/// `2612140733-c8c76e54`: c8c76e54f, committed 2026-12-14 07:33 Pacific) for a build with a
/// revision, else the plain version (a release). Every display (CLI, `host.info`, `daemon.status`,
/// logs) reads this. Never compare it or key on it: comparisons use [`BUILD_VERSION`] and keys use
/// the full revision. To split it, the first 10 characters are the stamp.
pub fn version_label(version: &str, stamp: &str, revision: &str) -> String {
    match (revision.is_empty(), stamp.is_empty()) {
        (true, _) => version.to_string(),
        (false, true) => format!("{version}-{revision}"),
        (false, false) => format!("{stamp}-{}", revision.get(..8).unwrap_or(revision)),
    }
}

/// The build revision as an optional field: `None` when the build has none. Never compared.
pub fn build_revision() -> Option<&'static str> {
    (!BUILD_REVISION.is_empty()).then_some(BUILD_REVISION)
}

/// [`version_label`] for this binary.
pub fn build_label() -> String {
    version_label(BUILD_VERSION, BUILD_STAMP, BUILD_REVISION)
}

/// Order two versions like semver: dotted numbers compare numerically, a
/// `-pre` suffix sorts before the same version without one, and anything not
/// numeric compares as text.
pub fn version_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    fn split(v: &str) -> (&str, Option<&str>) {
        let v = v.trim().trim_start_matches('v');
        let v = v.split('+').next().unwrap_or(v);
        match v.split_once('-') {
            Some((core, pre)) => (core, Some(pre)),
            None => (v, None),
        }
    }
    let ((ca, pa), (cb, pb)) = (split(a), split(b));
    let mut xs = ca.split('.');
    let mut ys = cb.split('.');
    loop {
        let ord = match (xs.next(), ys.next()) {
            (None, None) => break,
            (x, y) => {
                let (x, y) = (x.unwrap_or("0"), y.unwrap_or("0"));
                match (x.parse::<u64>(), y.parse::<u64>()) {
                    (Ok(x), Ok(y)) => x.cmp(&y),
                    _ => x.cmp(y),
                }
            }
        };
        if ord.is_ne() {
            return ord;
        }
    }
    match (pa, pb) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(x), Some(y)) => x.cmp(y),
    }
}

#[cfg(test)]
mod version_tests {
    use super::{version_cmp, version_label};
    use std::cmp::Ordering::*;

    #[test]
    fn versions_order_like_semver() {
        assert_eq!(version_cmp("0.1.0", "0.1.0"), Equal);
        assert_eq!(version_cmp("0.2.0", "0.10.0"), Less);
        assert_eq!(version_cmp("1.0.0-beta.1", "1.0.0"), Less);
        assert_eq!(version_cmp("v1.2", "1.2.0"), Equal);
        assert_eq!(version_cmp("1.2.1", "1.2.0"), Greater);
    }

    #[test]
    fn version_label_appends_revision_only_when_known() {
        assert_eq!(
            version_label("0.1.0", "2612140748", "c8c76e54f"),
            "2612140748-c8c76e54"
        );
        assert_eq!(version_label("0.1.0", "", "abc123def"), "0.1.0-abc123def");
        assert_eq!(version_label("0.1.0", "2612140748", ""), "0.1.0");
    }
}
