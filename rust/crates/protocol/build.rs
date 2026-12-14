// Embeds the short build revision (the commit the binary was built from) and the build stamp (when
// the build ran, Pacific time `YYMMDDHHMM`) so every surface that shows a version can show
// `<stamp>-<revision>`. The JS build scripts pass the same values in PASEO_BUILD_REVISION and
// PASEO_BUILD_STAMP (scripts/build-revision.mjs), so there is one answer per build.
//
// Order matches scripts/build-revision.mjs: an explicit PASEO_BUILD_REVISION, then the jj
// working-copy parent, then git.
use std::process::Command;

fn run(program: &str, args: &[&str]) -> Option<String> {
    let out = Command::new(program).args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!text.is_empty()).then_some(text)
}

fn short(id: &str) -> String {
    id.chars().take(9).collect()
}

fn from_jj() -> Option<String> {
    // Use @ when it holds changes, else its parent (the commit the work will land on).
    let empty = run("jj", &["log", "-r", "@", "--no-graph", "-T", "empty"])?;
    let rev = if empty == "true" { "@-" } else { "@" };
    run("jj", &["log", "-r", rev, "--no-graph", "-T", "commit_id"]).map(|id| short(&id))
}

fn from_git() -> Option<String> {
    run("git", &["rev-parse", "--short=9", "HEAD"])
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    // Howard Hinnant's algorithm: days since 1970-01-01 to (year, month, day).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(month <= 2), month, day)
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468
}

/// The `n`th Sunday (1-based) of a month, as days since the epoch.
fn nth_sunday(year: i64, month: i64, n: i64) -> i64 {
    let first = days_from_civil(year, month, 1);
    let weekday = (first + 4).rem_euclid(7); // 0 = Sunday; 1970-01-01 was a Thursday.
    first + (7 - weekday) % 7 + 7 * (n - 1)
}

/// Pacific time (America/Los_Angeles) `YYMMDDHHMM` for a Unix time, matching `buildStamp` in
/// scripts/build-revision.mjs. Computed here, not from the machine's zone: hosts differ. US
/// daylight time runs from 2:00 PST on the second Sunday of March to 2:00 PDT on the first Sunday
/// of November.
fn pacific_stamp(utc_secs: i64) -> String {
    let (year, _, _) = civil_from_days(utc_secs.div_euclid(86_400));
    let dst_start = nth_sunday(year, 3, 2) * 86_400 + 10 * 3600;
    let dst_end = nth_sunday(year, 11, 1) * 86_400 + 9 * 3600;
    let offset = if (dst_start..dst_end).contains(&utc_secs) {
        7
    } else {
        8
    };
    let local = utc_secs - offset * 3600;
    let (y, m, d) = civil_from_days(local.div_euclid(86_400));
    let rem = local.rem_euclid(86_400);
    format!(
        "{:02}{:02}{:02}{:02}{:02}",
        y % 100,
        m,
        d,
        rem / 3600,
        rem % 3600 / 60
    )
}

fn stamp_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    pacific_stamp(secs)
}

/// A local build keeps the stamp of the first build of its revision. A new stamp on every jj
/// snapshot would change this crate's env and recompile every crate above it.
fn local_stamp(revision: &str) -> String {
    let memo = std::path::Path::new(&std::env::var("OUT_DIR").unwrap_or_default()).join("stamp");
    if let Some((rev, stamp)) = std::fs::read_to_string(&memo).ok().and_then(|t| {
        t.trim()
            .split_once(' ')
            .map(|(r, s)| (r.to_string(), s.to_string()))
    }) && rev == revision
    {
        return stamp;
    }
    check_stamps();
    let stamp = stamp_now();
    let _ = std::fs::write(&memo, format!("{revision} {stamp}"));
    stamp
}

fn main() {
    println!("cargo:rerun-if-env-changed=PASEO_BUILD_REVISION");
    println!("cargo:rerun-if-env-changed=PASEO_BUILD_STAMP");
    println!("cargo:rerun-if-changed=../../../.git/HEAD");
    println!("cargo:rerun-if-changed=../../../.jj/repo/op_heads");

    let revision = std::env::var("PASEO_BUILD_REVISION")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .map(|s| short(s.trim()))
        .or_else(from_jj)
        .or_else(from_git)
        .unwrap_or_default();
    println!("cargo:rustc-env=PASEO_BUILD_REVISION={revision}");
    let stamp = std::env::var("PASEO_BUILD_STAMP")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| local_stamp(&revision));
    println!("cargo:rustc-env=PASEO_BUILD_STAMP={stamp}");
}

// build.rs has no test harness of its own; these run when the stamp is computed, so a broken DST
// rule fails the build instead of mislabelling it.
fn check_stamps() {
    // 2026-12-14 15:48 UTC is 07:48 PST.
    assert_eq!(pacific_stamp(1_797_263_280), "2612140748");
    // 2026-07-01 12:00 UTC is 05:00 PDT.
    assert_eq!(pacific_stamp(1_782_907_200), "2607010500");
    // DST 2026 begins 2026-03-08 10:00 UTC and ends 2026-11-01 09:00 UTC.
    assert_eq!(pacific_stamp(1_772_963_999), "2603080159");
    assert_eq!(pacific_stamp(1_772_964_000), "2603080300");
    assert_eq!(pacific_stamp(1_793_523_599), "2611010159");
    assert_eq!(pacific_stamp(1_793_523_600), "2611010100");
}
