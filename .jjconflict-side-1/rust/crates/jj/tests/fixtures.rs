//! The parsers against output captured from a real jj 0.48. Regenerate with
//! `cargo run -p paseo-jj --example capture_fixtures -- crates/jj/tests/fixtures`
//! (from `rust/`) after changing a template; ids and times change, the
//! assertions below don't.

use anyhow::Result;
use paseo_jj::FileStatus;
use paseo_jj::diff::PatchSplitter;
use paseo_jj::template::{parse_bookmarks, parse_changes, parse_diff_entries, parse_operations};

const LOG: &str = include_str!("fixtures/log.jsonl");
const BOOKMARKS: &str = include_str!("fixtures/bookmarks.jsonl");
const OPERATIONS: &str = include_str!("fixtures/operations.jsonl");
const DIFF_ENTRIES: &str = include_str!("fixtures/diff_entries.jsonl");
const DIFF: &str = include_str!("fixtures/diff.patch");
const CONFLICT: &str = include_str!("fixtures/conflict.patch");

#[test]
fn changes() -> Result<()> {
    let c = parse_changes(LOG, "default")?;
    let descs: Vec<&str> = c.iter().map(|c| c.description.as_str()).collect();
    assert_eq!(
        descs,
        [
            "merge\n",
            "right\n",
            "left\n",
            "edits\n\nwith a body line\n",
            "",
            "base\n",
            ""
        ]
    );
    let (merge, right, edits, second, base, root) = (&c[0], &c[1], &c[3], &c[4], &c[5], &c[6]);

    // Two workspaces: jj names them, nothing is added.
    assert_eq!(merge.working_copies, ["default"]);
    assert_eq!(second.working_copies, ["paseo-second"]);
    assert!(right.working_copies.is_empty());

    assert!(merge.conflict && merge.conflicted_paths == ["a.txt"]);
    assert_eq!(
        merge.parents,
        [c[2].change_id.clone(), right.change_id.clone()]
    );
    assert_eq!(right.bookmarks, ["main"]);
    assert_eq!(edits.bookmarks, ["edits"]);
    assert_eq!(edits.author.name, "Fixture User");
    assert_eq!(edits.author.email, "fixture@example.com");
    assert!(edits.author.at > 1_700_000_000_000, "{}", edits.author.at);

    // Pushed to origin, so immutable.
    assert!(base.immutable && !edits.immutable);
    assert!(root.parents.is_empty());

    for ch in &c {
        assert!(ch.change_id.starts_with(&ch.short_change_id), "{ch:?}");
        assert!(!ch.short_change_id.is_empty());
        assert_eq!(ch.commit_id.len(), 40);
        assert!(!ch.divergent && ch.stats.is_some());
    }
    let s = edits.stats.unwrap_or_else(|| unreachable!());
    assert_eq!((s.files, s.additions, s.deletions), (5, 3, 2));
    Ok(())
}

#[test]
fn bookmarks() -> Result<()> {
    let b = parse_bookmarks(BOOKMARKS)?;
    let names: Vec<&str> = b.iter().map(|b| b.name.as_str()).collect();
    assert_eq!(names, ["edits", "main"]);
    // jj's `git` pseudo-remote is dropped.
    assert!(b[0].remotes.is_empty());
    assert!(b[0].change_id.is_some() && b[0].commit_id.is_some());
    let main = &b[1];
    assert!(!main.conflict);
    assert_eq!(main.remotes.len(), 1);
    let origin = &main.remotes[0];
    assert_eq!(origin.remote, "origin");
    assert!(origin.tracked && !origin.synced);
    assert_ne!(origin.change_id, main.change_id);
    Ok(())
}

#[test]
fn operations() -> Result<()> {
    let ops = parse_operations(OPERATIONS)?;
    assert_eq!(ops.len(), 8);
    let first = &ops[0];
    assert!(
        first
            .description
            .starts_with("point bookmark main to commit ")
    );
    assert_eq!(first.username, "fixture");
    assert_eq!(first.hostname, "fixture-host");
    assert_eq!(first.workspace_name, "default");
    assert!(!first.is_snapshot);
    assert_eq!(first.short_id.len(), 12);
    assert!(first.id.starts_with(&first.short_id));
    assert!(
        first
            .args
            .as_deref()
            .is_some_and(|a| a.contains("bookmark set main"))
    );
    // The op log is a chain: each op's parent is the next one down.
    for w in ops.windows(2) {
        assert_eq!(w[0].parents, [w[1].id.clone()]);
    }
    assert_eq!(ops.iter().filter(|o| o.is_snapshot).count(), 2);
    Ok(())
}

#[test]
fn diff_entries_line_up_with_patch_chunks() -> Result<()> {
    let e = parse_diff_entries(DIFF_ENTRIES)?;
    let got: Vec<(&str, Option<&str>, FileStatus)> = e
        .iter()
        .map(|e| (e.path.as_str(), e.old_path.as_deref(), e.status))
        .collect();
    assert_eq!(
        got,
        [
            ("a.txt", None, FileStatus::Modified),
            ("bin.dat", None, FileStatus::Modified),
            ("dir/sp ace.txt", None, FileStatus::Added),
            ("gone.txt", None, FileStatus::Deleted),
            ("new.txt", Some("old.txt"), FileStatus::Renamed),
        ]
    );
    assert_eq!(e[3].file_type, "");

    let mut s = PatchSplitter::new(usize::MAX, usize::MAX, usize::MAX);
    assert!(s.feed(DIFF.as_bytes()));
    let chunks = s.finish();
    let got: Vec<(&str, bool, u32, u32)> = chunks
        .iter()
        .map(|c| (c.status(), c.binary(), c.additions, c.deletions))
        .collect();
    assert_eq!(
        got,
        [
            ("modified", false, 2, 1),
            ("modified", true, 0, 0),
            ("added", false, 1, 0),
            ("deleted", false, 0, 1),
            ("renamed", false, 0, 0),
        ]
    );
    Ok(())
}

#[test]
fn a_conflicted_file_patch_carries_markers() {
    let mut s = PatchSplitter::new(usize::MAX, usize::MAX, usize::MAX);
    assert!(s.feed(CONFLICT.as_bytes()));
    let chunks = s.finish();
    assert_eq!(chunks.len(), 1);
    let text = chunks
        .into_iter()
        .next()
        .map(|c| c.into_text())
        .unwrap_or_default();
    assert!(text.contains("+<<<<<<< conflict 1 of 1\n"), "{text}");
    assert!(text.contains("+>>>>>>> conflict 1 of 1 ends\n"), "{text}");
}
