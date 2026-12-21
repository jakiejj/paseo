//! Local feature and RPC usage counts. Design: `docs/feature-usage.md`.
//!
//! Counts are ids and numbers only. The hot path is one map increment under a
//! mutex; disk is touched only by [`start`]'s flusher.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::Permission;
use crate::ids::now_ms;
use crate::registry::{MethodOpts, Registry};
use schemars::JsonSchema;

use crate::{ApiError, Ctx};

/// Capability advertised in `Welcome.capabilities`; the app gates recording on it.
pub const CAPABILITY: &str = "usageFeatures";
const FILE: &str = "feature-usage.json";
const FLUSH_EVERY: Duration = Duration::from_secs(60);
const RETAIN_DAYS: i64 = 90;
const DAY_MS: i64 = 86_400_000;
/// Largest `n` accepted for one id in one record call.
const MAX_N: u64 = 10_000;
/// Most ids accepted in one record call.
const MAX_IDS: usize = 500;
/// Most ids in the app registry.
const MAX_REGISTRY: usize = 2_000;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Total {
    pub count: u64,
    pub first_used_at: i64,
    pub last_used_at: i64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct File {
    version: u32,
    totals: BTreeMap<String, Total>,
    /// Day (`YYYY-MM-DD`, UTC) → key → count.
    daily: BTreeMap<String, BTreeMap<String, u64>>,
    /// Every UI feature id the app last sent, so the readout can list zero-use ids.
    #[serde(default)]
    registry: Vec<String>,
}

#[derive(Default)]
struct State {
    file: File,
    dirty: bool,
}

/// One row of a report.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase")]
pub struct Row {
    pub key: String,
    pub count: u64,
    /// Epoch ms of the last use: exact for all-time, the bucket's day start for a window.
    pub last_used_at: Option<i64>,
}

pub struct Usage {
    path: PathBuf,
    state: Mutex<State>,
}

impl Usage {
    /// Load `home/feature-usage.json`. A file that does not parse is moved aside.
    pub fn open(home: &Path) -> Self {
        let path = home.join(FILE);
        let file = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<File>(&bytes) {
                Ok(f) => f,
                Err(e) => {
                    tracing::warn!("usage file unreadable, starting fresh: {e}");
                    let _ = std::fs::rename(&path, path.with_extension("json.corrupt"));
                    File::default()
                }
            },
            Err(_) => File::default(),
        };
        Self {
            path,
            state: Mutex::new(State { file, dirty: false }),
        }
    }

    /// Add `n` to `key` at the current time.
    pub fn bump(&self, key: &str, n: u64) {
        self.bump_at(key, n, now_ms());
    }

    fn bump_at(&self, key: &str, n: u64, now: i64) {
        if n == 0 {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let t = st.file.totals.entry(key.to_string()).or_insert(Total {
            count: 0,
            first_used_at: now,
            last_used_at: now,
        });
        t.count += n;
        t.last_used_at = now;
        let day = day_key(now);
        *st.file
            .daily
            .entry(day)
            .or_default()
            .entry(key.to_string())
            .or_default() += n;
        st.dirty = true;
    }

    /// Replace the stored app registry with the ids the app just sent.
    pub fn set_registry(&self, ids: Vec<String>) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.file.registry != ids {
            st.file.registry = ids;
            st.dirty = true;
        }
    }

    pub fn registry(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .file
            .registry
            .clone()
    }

    /// Rows for `window_days` (UTC days, including today), or all-time when `None`.
    pub fn report(&self, window_days: Option<u32>, now: i64) -> Vec<Row> {
        let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match window_days {
            None => st
                .file
                .totals
                .iter()
                .map(|(k, t)| Row {
                    key: k.clone(),
                    count: t.count,
                    last_used_at: Some(t.last_used_at),
                })
                .collect(),
            Some(days) => {
                let cutoff = day_key(now - (i64::from(days.max(1)) - 1) * DAY_MS);
                let mut rows: BTreeMap<String, Row> = BTreeMap::new();
                for (day, keys) in st.file.daily.range(cutoff..) {
                    for (k, n) in keys {
                        let row = rows.entry(k.clone()).or_insert_with(|| Row {
                            key: k.clone(),
                            count: 0,
                            last_used_at: None,
                        });
                        row.count += n;
                        let at = day_start_ms(day);
                        row.last_used_at = Some(row.last_used_at.map_or(at, |p| p.max(at)));
                    }
                }
                rows.into_values().collect()
            }
        }
    }

    /// Serialized state if anything changed since the last flush, with the
    /// dirty flag cleared. Pruning happens here so the file stays bounded.
    fn take_snapshot(&self, now: i64) -> Option<Vec<u8>> {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !st.dirty {
            return None;
        }
        let cutoff = day_key(now - (RETAIN_DAYS - 1) * DAY_MS);
        st.file
            .daily
            .retain(|day, _| day.as_str() >= cutoff.as_str());
        st.file.version = 1;
        st.dirty = false;
        serde_json::to_vec_pretty(&st.file).ok()
    }

    /// Write the file if counts changed. Serializes under the lock, writes outside it.
    pub fn flush(&self) -> std::io::Result<()> {
        let Some(bytes) = self.take_snapshot(now_ms()) else {
            return Ok(());
        };
        let res = crate::fsutil::write_private(&self.path, &bytes);
        if res.is_err() {
            self.state.lock().unwrap_or_else(|e| e.into_inner()).dirty = true;
        }
        res
    }
}

/// Flush about every 60 s and once more on shutdown.
pub fn start(ctx: &Ctx) {
    let ctx = ctx.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(FLUSH_EVERY);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ctx.cancel.cancelled() => break,
                _ = tick.tick() => {}
            }
            if let Err(e) = ctx.usage.flush() {
                tracing::warn!("usage flush failed: {e}");
            }
        }
        if let Err(e) = ctx.usage.flush() {
            tracing::warn!("usage flush on shutdown failed: {e}");
        }
    });
}

#[derive(serde::Deserialize, JsonSchema)]
struct RecordParams {
    counts: Vec<Count>,
    /// The app's full registry, sent on the first call of a connection.
    #[serde(default)]
    registry: Option<Vec<String>>,
}

#[derive(serde::Deserialize, JsonSchema)]
struct Count {
    id: String,
    n: u64,
}

#[derive(serde::Deserialize, JsonSchema, Default)]
struct ReportParams {
    #[serde(default)]
    since_days: Option<u32>,
}

#[derive(serde::Serialize, JsonSchema)]
struct RecordResult {
    accepted: usize,
}

#[derive(serde::Serialize, JsonSchema)]
struct ReportResult {
    rows: Vec<Row>,
    registry: Vec<String>,
}

/// A UI feature id: lowerCamel segments joined by dots, e.g. `sidebar.foldAll`.
pub fn valid_feature_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 80
        && id.split('.').all(|seg| {
            let mut ch = seg.chars();
            matches!(ch.next(), Some(c) if c.is_ascii_lowercase())
                && ch.all(|c| c.is_ascii_alphanumeric())
        })
}

pub(crate) fn register(reg: &mut Registry) {
    reg.capability(CAPABILITY);
    reg.method(
        "usage.features.record",
        MethodOpts::client("Count UI feature uses reported by a client")
            .permission(Permission::DaemonRead),
        |req, p: RecordParams| async move {
            if p.counts.len() > MAX_IDS {
                return Err(ApiError::bad_request("too many feature ids in one call"));
            }
            if let Some(ids) = &p.registry
                && (ids.len() > MAX_REGISTRY || ids.iter().any(|id| !valid_feature_id(id)))
            {
                return Err(ApiError::bad_request("invalid registry"));
            }
            let mut accepted = 0;
            for c in &p.counts {
                if !valid_feature_id(&c.id) || c.n > MAX_N {
                    return Err(ApiError::bad_request("invalid feature id or count"));
                }
                req.ctx.usage.bump(&format!("ui:{}", c.id), c.n);
                accepted += 1;
            }
            if let Some(ids) = p.registry {
                req.ctx.usage.set_registry(ids);
            }
            Ok(RecordResult { accepted })
        },
    );
    reg.method(
        "usage.features.report",
        MethodOpts::client("Feature and RPC use counts, all-time or for the last N days")
            .permission(Permission::DaemonRead),
        |req, p: ReportParams| async move {
            let rows = req.ctx.usage.report(p.since_days, now_ms());
            Ok(ReportResult {
                rows,
                registry: req.ctx.usage.registry(),
            })
        },
    );
}

/// `YYYY-MM-DD` (UTC) for an epoch-ms instant.
pub fn day_key(ms: i64) -> String {
    let (y, m, d) = civil_from_days(ms.div_euclid(DAY_MS));
    format!("{y:04}-{m:02}-{d:02}")
}

fn day_start_ms(day: &str) -> i64 {
    let mut parts = day.split('-').map(|p| p.parse::<i64>().unwrap_or(0));
    let (y, m, d) = (
        parts.next().unwrap_or(1970),
        parts.next().unwrap_or(1) as u32,
        parts.next().unwrap_or(1) as u32,
    );
    days_from_civil(y, m, d) * DAY_MS
}

// Howard Hinnant's civil-date algorithms (days since 1970-01-01).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp() -> tempfile::TempDir {
        tempfile::tempdir().expect("usage test")
    }

    #[test]
    fn day_keys_are_utc_calendar_dates() {
        assert_eq!(day_key(0), "1970-01-01");
        assert_eq!(day_key(DAY_MS - 1), "1970-01-01");
        assert_eq!(day_key(DAY_MS), "1970-01-02");
        // 2024-02-29 exists; 2026-12-06 is the session date.
        assert_eq!(day_key(day_start_ms("2024-02-29")), "2024-02-29");
        assert_eq!(day_key(day_start_ms("2026-12-06")), "2026-12-06");
    }

    #[test]
    fn counts_flush_and_reload() {
        let dir = tmp();
        let u = Usage::open(dir.path());
        u.bump("rpc:client:agent.list", 2);
        u.bump("rpc:client:agent.list", 1);
        u.flush().expect("usage test");
        let back = Usage::open(dir.path());
        let rows = back.report(None, now_ms());
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].count, 3);
    }

    #[test]
    fn flush_writes_only_when_dirty() {
        let dir = tmp();
        let u = Usage::open(dir.path());
        u.flush().expect("usage test");
        assert!(!dir.path().join(FILE).exists());
        u.bump("ui:sidebar.sort", 1);
        u.flush().expect("usage test");
        assert!(dir.path().join(FILE).exists());
    }

    #[test]
    fn corrupt_file_is_moved_aside() {
        let dir = tmp();
        std::fs::write(dir.path().join(FILE), b"{not json").expect("usage test");
        let u = Usage::open(dir.path());
        assert!(u.report(None, now_ms()).is_empty());
        assert!(dir.path().join("feature-usage.json.corrupt").exists());
    }

    #[test]
    fn window_sums_recent_days_only() {
        let dir = tmp();
        let u = Usage::open(dir.path());
        let now = day_start_ms("2026-12-06") + 1_000;
        u.bump_at("ui:composer.quoteReply", 4, day_start_ms("2026-12-06") + 5);
        u.bump_at("ui:composer.quoteReply", 2, day_start_ms("2026-11-20") + 5);
        u.bump_at("ui:composer.quoteReply", 9, day_start_ms("2026-10-01") + 5);
        // 30-day window reaches back to 2026-11-07: 4 + 2 count, 9 does not.
        let rows = u.report(Some(30), now);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].count, 6);
        assert_eq!(rows[0].last_used_at, Some(day_start_ms("2026-12-06")));
        // 7-day window: only today's 4.
        assert_eq!(u.report(Some(7), now)[0].count, 4);
        // All-time includes everything.
        assert_eq!(u.report(None, now)[0].count, 15);
    }

    #[test]
    fn old_days_are_pruned_on_flush() {
        let dir = tmp();
        let u = Usage::open(dir.path());
        let now = day_start_ms("2026-12-06");
        u.bump_at("ui:sidebar.sort", 1, day_start_ms("2026-06-01"));
        u.bump_at("ui:sidebar.sort", 1, now);
        u.take_snapshot(now).expect("usage test");
        let st = u.state.lock().expect("usage test");
        assert_eq!(st.file.daily.len(), 1);
        assert_eq!(st.file.totals["ui:sidebar.sort"].count, 2);
    }

    #[test]
    fn registry_survives_reload() {
        let dir = tmp();
        let u = Usage::open(dir.path());
        u.set_registry(vec!["sidebar.foldAll".into(), "sidebar.sort".into()]);
        u.flush().expect("usage test");
        let back = Usage::open(dir.path());
        assert_eq!(back.registry(), vec!["sidebar.foldAll", "sidebar.sort"]);
    }

    #[test]
    fn feature_id_grammar() {
        assert!(valid_feature_id("sidebar.foldAll"));
        assert!(valid_feature_id("shortcut.newAgent"));
        assert!(!valid_feature_id("Sidebar.sort"));
        assert!(!valid_feature_id("sidebar..sort"));
        assert!(!valid_feature_id("sidebar/sort"));
        assert!(!valid_feature_id(""));
    }
}
