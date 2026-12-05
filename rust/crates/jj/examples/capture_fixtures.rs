//! Capture real jj output as parser fixtures.
//!
//! Usage: `cargo run -p paseo-jj --example capture_fixtures -- <out-dir>`
//!
//! Builds a throwaway repo with a git remote and a second workspace, then
//! writes the output of the templates in `paseo_jj::template` to `<out-dir>`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail};
use paseo_jj::template;

/// Run `jj --no-pager --color never <args>` in `dir` and return stdout.
fn jj(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("jj")
        .current_dir(dir)
        .args(["--no-pager", "--color", "never"])
        // Keep the capturing host's login and name out of the fixtures.
        .args(["--config", "operation.username=fixture"])
        .args(["--config", "operation.hostname=fixture-host"])
        .args(args)
        .output()
        .with_context(|| format!("spawn jj {args:?}"))?;
    if !out.status.success() {
        bail!(
            "jj {args:?} failed in {}: {}",
            dir.display(),
            String::from_utf8_lossy(&out.stderr)
        );
    }
    Ok(out.stdout)
}

fn write(path: &Path, contents: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, contents).with_context(|| format!("write {}", path.display()))
}

fn save(out_dir: &Path, name: &str, contents: &[u8]) -> Result<()> {
    write(&out_dir.join(name), contents)
}

fn path_str(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("non-utf8 path {}", path.display()))
}

fn main() -> Result<()> {
    let out_dir = PathBuf::from(
        std::env::args()
            .nth(1)
            .context("usage: capture_fixtures <out-dir>")?,
    );
    fs::create_dir_all(&out_dir)?;
    let out_dir = out_dir.canonicalize()?;

    let tmp = tempfile::tempdir()?;
    let t = tmp.path();
    let repo = t.join("repo");
    let second = t.join("second");
    let remote = t.join("remote.git");

    // Base commit, bookmarked as main.
    jj(t, &["git", "init", "--colocate", "repo"])?;
    jj(
        &repo,
        &["config", "set", "--repo", "user.name", "Fixture User"],
    )?;
    jj(
        &repo,
        &[
            "config",
            "set",
            "--repo",
            "user.email",
            "fixture@example.com",
        ],
    )?;
    write(&repo.join("a.txt"), b"l1\nl2\nl3\n")?;
    write(&repo.join("old.txt"), b"keep\n")?;
    write(&repo.join("gone.txt"), b"bye\n")?;
    write(&repo.join("bin.dat"), &[0u8, 1, 2])?;
    jj(&repo, &["commit", "-m", "base"])?;
    jj(&repo, &["bookmark", "create", "main", "-r", "@-"])?;

    // Remote and second workspace.
    let status = Command::new("git")
        .args(["init", "-q", "--bare"])
        .arg(&remote)
        .status()
        .context("spawn git init --bare")?;
    if !status.success() {
        bail!("git init --bare {} failed", remote.display());
    }
    jj(
        &repo,
        &["git", "remote", "add", "origin", path_str(&remote)?],
    )?;
    jj(&repo, &["git", "push", "-b", "main"])?;
    jj(
        &repo,
        &[
            "workspace",
            "add",
            "--no-colocate",
            "--name",
            "paseo-second",
            "-r",
            "main",
            path_str(&second)?,
        ],
    )?;

    // Edits: rename, delete, modify, binary change, new nested file.
    fs::rename(repo.join("old.txt"), repo.join("new.txt"))?;
    fs::remove_file(repo.join("gone.txt"))?;
    write(&repo.join("a.txt"), b"l1\nL2\nl3\nl4\n")?;
    write(&repo.join("bin.dat"), &[0u8, 3])?;
    write(&repo.join("dir/sp ace.txt"), b"x\n")?;
    jj(&repo, &["describe", "-m", "edits\n\nwith a body line"])?;

    // Captures against the edits commit.
    jj(&repo, &["util", "snapshot"])?;
    let diff = jj(
        &repo,
        &["diff", "--ignore-working-copy", "--git", "-r", "@"],
    )?;
    save(&out_dir, "diff.patch", &diff)?;
    let entries = jj(
        &repo,
        &[
            "diff",
            "--ignore-working-copy",
            "-r",
            "@",
            "--template",
            template::DIFF_ENTRY,
        ],
    )?;
    save(&out_dir, "diff_entries.jsonl", &entries)?;

    // Conflict: left and right both change a.txt, merged in a new commit.
    jj(&repo, &["bookmark", "create", "edits", "-r", "@"])?;
    jj(&repo, &["new", "main", "-m", "left"])?;
    write(&repo.join("a.txt"), b"l1\nLEFT\nl3\n")?;
    jj(&repo, &["new", "main", "-m", "right"])?;
    write(&repo.join("a.txt"), b"l1\nRIGHT\nl3\n")?;
    jj(
        &repo,
        &["new", "description(exact:\"left\\n\")", "@", "-m", "merge"],
    )?;
    jj(
        &repo,
        &[
            "bookmark",
            "set",
            "main",
            "-r",
            "description(exact:\"right\\n\")",
        ],
    )?;

    // Captures after the conflict.
    let change = template::change(true);
    let log = jj(
        &repo,
        &[
            "log",
            "--ignore-working-copy",
            "--no-graph",
            "-r",
            "all()",
            "--template",
            change.as_str(),
        ],
    )?;
    save(&out_dir, "log.jsonl", &log)?;
    let bookmarks = jj(
        &repo,
        &[
            "bookmark",
            "list",
            "--ignore-working-copy",
            "--all-remotes",
            "--template",
            template::BOOKMARK,
        ],
    )?;
    save(&out_dir, "bookmarks.jsonl", &bookmarks)?;
    let operations = jj(
        &repo,
        &[
            "op",
            "log",
            "--ignore-working-copy",
            "--no-graph",
            "--limit",
            "8",
            "--template",
            template::OPERATION,
        ],
    )?;
    save(&out_dir, "operations.jsonl", &operations)?;
    let conflict = jj(
        &repo,
        &[
            "diff",
            "--ignore-working-copy",
            "--git",
            "--from",
            "main",
            "--to",
            "@",
        ],
    )?;
    save(&out_dir, "conflict.patch", &conflict)?;

    println!("wrote fixtures to {}", out_dir.display());
    Ok(())
}
