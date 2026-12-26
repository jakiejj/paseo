use paseo_protocol::ApiError;
use serde::Deserialize;

use crate::model::{Author, Bookmark, BookmarkRemote, Change, DiffStats, FileStatus, Operation};
use crate::runner::ApiResult;

const CHANGE_FIELDS: &str = r#""change_id" => self.change_id(),
"short_change_id" => self.change_id().shortest().prefix(),
"commit_id" => self.commit_id(),
"parents" => self.parents().map(|p| p.change_id()),
"description" => self.description(),
"author" => self.author(),
"empty" => self.empty(),
"conflict" => self.conflict(),
"divergent" => self.divergent(),
"immutable" => self.immutable(),
"conflicted_paths" => self.conflicted_files().map(|f| f.path()),
"bookmarks" => self.local_bookmarks().map(|b| b.name()),
"working_copies" => self.working_copies().map(|w| w.name()),
"current_working_copy" => self.current_working_copy()"#;

const STATS_FIELD: &str = r#""stats" => {
  "files" => self.diff().files().len(),
  "additions" => self.diff().stat().total_added(),
  "deletions" => self.diff().stat().total_removed()
}"#;

pub fn change(stats: bool) -> String {
    if stats {
        format!("json({{{CHANGE_FIELDS},\n{STATS_FIELD}}}) ++ \"\\n\"")
    } else {
        format!("json({{{CHANGE_FIELDS}}}) ++ \"\\n\"")
    }
}

pub const BOOKMARK: &str = r#"json({
"name" => self.name(),
"remote" => self.remote(),
"present" => self.present(),
"conflict" => self.conflict(),
"tracked" => self.tracked(),
"synced" => self.synced(),
"change_ids" => self.added_targets().filter(|c| c).map(|c| c.change_id()),
"commit_ids" => self.added_targets().filter(|c| c).map(|c| c.commit_id())
}) ++ "\n""#;

pub const OPERATION: &str = r#"json(self) ++ "\n""#;

pub const DIFF_ENTRY: &str = r#"json({
"path" => self.path(),
"source" => self.source().path(),
"status" => self.status(),
"conflicted" => self.target().conflict(),
"file_type" => self.target().file_type()
}) ++ "\n""#;

fn lines(out: &str) -> impl Iterator<Item = &str> {
    out.lines().filter(|l| !l.trim().is_empty())
}

fn bad_output(what: &str, line: &str, e: &serde_json::Error) -> ApiError {
    let mut head: String = line.chars().take(200).collect();
    if head.len() < line.len() {
        head.push('…');
    }
    ApiError::internal(format!("unexpected jj {what} output ({e}): {head}"))
}

#[derive(Deserialize)]
struct RawSignature {
    name: String,
    email: String,
    timestamp: String,
}

#[derive(Deserialize)]
struct RawChange {
    change_id: String,
    short_change_id: String,
    commit_id: String,
    parents: Vec<String>,
    description: String,
    author: RawSignature,
    empty: bool,
    conflict: bool,
    divergent: bool,
    immutable: bool,
    conflicted_paths: Vec<String>,
    bookmarks: Vec<String>,
    working_copies: Vec<String>,
    current_working_copy: bool,
    #[serde(default)]
    stats: Option<DiffStats>,
}

pub fn parse_changes(out: &str, current_workspace: &str) -> ApiResult<Vec<Change>> {
    lines(out)
        .map(|line| {
            let r: RawChange =
                serde_json::from_str(line).map_err(|e| bad_output("log", line, &e))?;
            let mut working_copies = r.working_copies;
            if r.current_working_copy && !working_copies.iter().any(|w| w == current_workspace) {
                working_copies.push(current_workspace.to_string());
            }
            Ok(Change {
                change_id: r.change_id,
                short_change_id: r.short_change_id,
                commit_id: r.commit_id,
                parents: r.parents,
                description: r.description,
                author: Author {
                    name: r.author.name,
                    email: r.author.email,
                    at: epoch_ms(&r.author.timestamp)
                        .ok_or_else(|| bad_time(&r.author.timestamp))?,
                },
                empty: r.empty,
                conflict: r.conflict,
                divergent: r.divergent,
                immutable: r.immutable,
                conflicted_paths: r.conflicted_paths,
                bookmarks: r.bookmarks,
                working_copies,
                stats: r.stats,
            })
        })
        .collect()
}

#[derive(Deserialize)]
struct RawRef {
    name: String,
    remote: Option<String>,
    conflict: bool,
    tracked: bool,
    synced: bool,
    change_ids: Vec<String>,
    commit_ids: Vec<String>,
}

const GIT_PSEUDO_REMOTE: &str = "git";

pub fn parse_bookmarks(out: &str) -> ApiResult<Vec<Bookmark>> {
    let mut res: Vec<Bookmark> = vec![];
    for line in lines(out) {
        let r: RawRef =
            serde_json::from_str(line).map_err(|e| bad_output("bookmark list", line, &e))?;
        if r.remote.as_deref() == Some(GIT_PSEUDO_REMOTE) {
            continue;
        }
        let single = |ids: &[String]| match ids {
            [one] if !r.conflict => Some(one.clone()),
            _ => None,
        };
        let change_id = single(&r.change_ids);
        let commit_id = single(&r.commit_ids);
        let i = match res.iter().position(|b| b.name == r.name) {
            Some(i) => i,
            None => {
                res.push(Bookmark {
                    name: r.name.clone(),
                    change_id: None,
                    commit_id: None,
                    conflict: false,
                    remotes: vec![],
                });
                res.len() - 1
            }
        };
        let b = &mut res[i];
        match r.remote {
            None => {
                b.change_id = change_id;
                b.commit_id = commit_id;
                b.conflict = r.conflict;
            }
            Some(remote) => b.remotes.push(BookmarkRemote {
                remote,
                change_id,
                commit_id,
                tracked: r.tracked,
                synced: r.synced,
            }),
        }
    }
    Ok(res)
}

#[derive(Deserialize)]
struct RawOpTime {
    end: String,
}

#[derive(Deserialize)]
struct RawOperation {
    id: String,
    parents: Vec<String>,
    time: RawOpTime,
    description: String,
    #[serde(default)]
    hostname: String,
    #[serde(default)]
    username: String,
    is_snapshot: bool,
    #[serde(default)]
    workspace_name: Option<String>,
    #[serde(default)]
    attributes: Option<serde_json::Value>,
}

const SHORT_OP_ID: usize = 12;

pub fn parse_operations(out: &str) -> ApiResult<Vec<Operation>> {
    lines(out)
        .map(|line| {
            let r: RawOperation =
                serde_json::from_str(line).map_err(|e| bad_output("op log", line, &e))?;
            let args = r
                .attributes
                .as_ref()
                .and_then(|a| a.get("args"))
                .and_then(|a| a.as_str())
                .map(String::from);
            Ok(Operation {
                short_id: r.id.chars().take(SHORT_OP_ID).collect(),
                id: r.id,
                parents: r.parents,
                description: r.description,
                workspace_name: r.workspace_name.unwrap_or_default(),
                username: r.username,
                hostname: r.hostname,
                at: epoch_ms(&r.time.end).ok_or_else(|| bad_time(&r.time.end))?,
                is_snapshot: r.is_snapshot,
                args,
            })
        })
        .collect()
}

fn bad_time(s: &str) -> ApiError {
    ApiError::internal(format!("unexpected jj timestamp {s:?}"))
}

pub fn epoch_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    let num = |r: std::ops::Range<usize>| -> Option<i64> {
        let t = s.get(r)?;
        t.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| t.parse().ok())?
    };
    if b.len() < 20
        || b[4] != b'-'
        || b[7] != b'-'
        || b[10] != b'T'
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let (y, mo, d) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (h, mi, sec) = (num(11..13)?, num(14..16)?, num(17..19)?);
    let mut i = 19;
    let mut ms = 0;
    if b.get(i) == Some(&b'.') {
        let start = i + 1;
        i = start;
        while b.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        let frac = s.get(start..i)?;
        if frac.is_empty() {
            return None;
        }
        let three: String = frac.chars().chain("000".chars()).take(3).collect();
        ms = three.parse::<i64>().ok()?;
    }
    let offset_min = match b.get(i)? {
        b'Z' if i + 1 == b.len() => 0,
        sign @ (b'+' | b'-') if i + 6 == b.len() && b[i + 3] == b':' => {
            let m = num(i + 1..i + 3)? * 60 + num(i + 4..i + 6)?;
            if *sign == b'-' { -m } else { m }
        }
        _ => return None,
    };
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let y = if mo <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (mo + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let secs = days * 86_400 + h * 3600 + mi * 60 + sec - offset_min * 60;
    Some(secs * 1000 + ms)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffEntry {
    pub path: String,
    pub old_path: Option<String>,
    pub status: FileStatus,
    pub conflicted: bool,
    pub file_type: String,
}

#[derive(Deserialize)]
struct RawDiffEntry {
    path: String,
    source: String,
    status: String,
    conflicted: bool,
    #[serde(default)]
    file_type: String,
}

pub fn parse_diff_entries(out: &str) -> ApiResult<Vec<DiffEntry>> {
    lines(out)
        .map(|line| {
            let r: RawDiffEntry =
                serde_json::from_str(line).map_err(|e| bad_output("diff", line, &e))?;
            let status = match r.status.as_str() {
                "added" => FileStatus::Added,
                "removed" => FileStatus::Deleted,
                "renamed" => FileStatus::Renamed,
                "copied" => FileStatus::Copied,
                _ => FileStatus::Modified,
            };
            let old_path =
                matches!(status, FileStatus::Renamed | FileStatus::Copied).then_some(r.source);
            Ok(DiffEntry {
                path: r.path,
                old_path,
                status,
                conflicted: r.conflicted,
                file_type: r.file_type,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::epoch_ms;

    #[test]
    fn rfc3339_times_become_epoch_milliseconds() {
        assert_eq!(epoch_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(
            epoch_ms("2026-12-04T16:43:45-08:00"),
            Some(1_796_431_425_000)
        );
        assert_eq!(
            epoch_ms("2026-12-05T00:43:45+00:00"),
            Some(1_796_431_425_000)
        );
        assert_eq!(
            epoch_ms("2026-12-05T06:13:45.25+05:30"),
            Some(1_796_431_425_250)
        );
        assert_eq!(epoch_ms("2000-02-29T12:00:00Z"), Some(951_825_600_000));
        assert_eq!(epoch_ms("not a time"), None);
        assert_eq!(epoch_ms("2026-12-04T16:43:45"), None);
    }
}
