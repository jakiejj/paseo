//! Populate against a real jj in temp repositories. The platform's clone
//! call runs where the temp dir supports it (APFS on macOS); a byte-copy
//! stand-in exercises the same steps everywhere else, and a failing one
//! the fallback. Set `PASEO_TEST_REFLINK_DIR` to a reflink-capable mount
//! (btrfs, XFS with `reflink=1`) to run the platform call there on Linux.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use paseo_jj::{Jj, Tools};
use paseo_protocol::types::PopulateMethod;

use super::{AddWorkspace, Cloner, PLATFORM, add_with, detect, fill, probe};

fn run(program: &str, dir: &Path, args: &[&str]) -> String {
    let out = std::process::Command::new(program)
        .args(args)
        .current_dir(dir)
        .output()
        .expect("tool is on PATH");
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn jj(dir: &Path, args: &[&str]) -> String {
    let mut all = vec!["--no-pager", "--color", "never"];
    all.extend(args);
    run("jj", dir, &all)
}

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().expect("a file path")).expect("mkdir");
    std::fs::write(path, text).expect("write");
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).expect("readable file")
}

struct Repo {
    _tmp: tempfile::TempDir,
    /// The Main workspace.
    main: PathBuf,
    /// Where new workspaces go (a `worktree_root/<hash>` stand-in).
    root: PathBuf,
    jj: Jj,
    colocate: bool,
}

/// A colocated repo with tracked files (one over jj's 1 MiB new-file limit,
/// an executable, a symlink) and ignored ones (`.env`, `node_modules`),
/// all committed, with `@` empty on top.
async fn repo_in(base: &Path) -> anyhow::Result<Repo> {
    let tmp = tempfile::tempdir_in(base)?;
    let main = tmp.path().join("main");
    let root = tmp.path().join("wt");
    std::fs::create_dir_all(&root)?;
    write(&main.join("a.txt"), "one\n");
    write(&main.join("src/lib.rs"), "fn f() {}\n");
    write(&main.join("big.bin"), &"x".repeat(2 << 20));
    write(&main.join("run.sh"), "#!/bin/sh\n");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(main.join("run.sh"), std::fs::Permissions::from_mode(0o755))?;
        std::os::unix::fs::symlink("src/lib.rs", main.join("link.rs"))?;
    }
    write(&main.join(".gitignore"), ".env\nnode_modules/\n");
    write(&main.join(".env"), "SECRET=1\n");
    write(
        &main.join("node_modules/pkg/index.js"),
        "module.exports = 1\n",
    );
    // Committed with git, as a repo converted by hand is: jj would refuse
    // to start tracking `big.bin` (over `snapshot.max-new-file-size`).
    run("git", &main, &["init", "-q", "-b", "main"]);
    run("git", &main, &["add", "-A"]);
    run(
        "git",
        &main,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "init",
        ],
    );
    jj(&main, &["git", "init", "--colocate"]);
    jj(&main, &["config", "set", "--repo", "user.name", "Test"]);
    jj(
        &main,
        &["config", "set", "--repo", "user.email", "t@example.com"],
    );
    let tools = Tools::detect_from_env(None).await;
    Ok(Repo {
        jj: tools.jj()?,
        colocate: tools.colocated_workspaces(),
        _tmp: tmp,
        main,
        root,
    })
}

async fn repo() -> anyhow::Result<Repo> {
    repo_in(&std::env::temp_dir()).await
}

impl Repo {
    fn spec<'a>(&'a self, dest: &'a Path, name: &'a str) -> AddWorkspace<'a> {
        AddWorkspace {
            source: &self.main,
            dest,
            name,
            on: "@-",
            colocate: self.colocate,
            sparse: None,
            exclude: &[],
            clean: true,
        }
    }
}

/// `@`'s changed files in the workspace at `dir`, after a snapshot.
fn changes(dir: &Path) -> String {
    jj(dir, &["diff", "--summary"])
}

/// A cloner that byte-copies: a stand-in for a copy-on-write call on
/// filesystems that have none.
fn byte_copy(src: &Path, dst: &Path) -> io::Result<()> {
    std::fs::copy(src, dst).map(drop)
}

const COPY: Cloner = Cloner {
    method: PopulateMethod::Ficlone,
    file: byte_copy,
    tree: None,
    snapshot: None,
};

/// Copies until it reaches `src/`, then fails as a clone across devices
/// does: some files are already in place.
fn exdev_in_src(src: &Path, dst: &Path) -> io::Result<()> {
    if src.components().any(|c| c.as_os_str() == "src") {
        return Err(io::Error::from(io::ErrorKind::CrossesDevices));
    }
    byte_copy(src, dst)
}

/// What the platform clone does in the temp dir: the cloner and the method
/// it reports, or `None` where only checkout works (tmpfs, ext4).
fn platform_here() -> Option<Cloner> {
    let tmp = tempfile::tempdir().expect("temp dir");
    PLATFORM.filter(|c| probe(*c, tmp.path()))
}

/// Whether the platform populates by snapshot under `dir` (btrfs, with
/// the `btrfs` CLI on `PATH`).
fn snapshots_in(dir: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        super::btrfs::is_btrfs(dir)
            && std::process::Command::new("btrfs")
                .arg("--version")
                .output()
                .is_ok_and(|o| o.status.success())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = dir;
        false
    }
}

fn assert_tracked_files(dest: &Path) {
    assert_eq!(read(&dest.join("a.txt")), "one\n");
    assert_eq!(read(&dest.join("src/lib.rs")), "fn f() {}\n");
    assert_eq!(
        std::fs::metadata(dest.join("big.bin"))
            .expect("big.bin")
            .len(),
        2 << 20
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(dest.join("run.sh"))
            .expect("run.sh")
            .permissions()
            .mode();
        assert_eq!(mode & 0o111, 0o111, "executable bit kept");
        assert_eq!(
            std::fs::read_link(dest.join("link.rs")).expect("link.rs"),
            Path::new("src/lib.rs")
        );
    }
}

#[tokio::test]
async fn platform_clone_brings_ignored_files_and_leaves_no_changes() -> anyhow::Result<()> {
    let r = repo().await?;
    let dest = r.root.join("ws");
    let p = add_with(&r.jj, &r.spec(&dest, "paseo-ws"), PLATFORM).await?;
    let expected = match platform_here() {
        None => PopulateMethod::Checkout,
        Some(_) if snapshots_in(&r.root) => PopulateMethod::Snapshot,
        Some(c) => c.method,
    };
    assert_eq!(p.method, expected);
    #[cfg(target_os = "macos")]
    assert_eq!(p.method, PopulateMethod::Clonefile, "temp dir is on APFS");
    assert_tracked_files(&dest);
    let cow = p.method != PopulateMethod::Checkout;
    assert_eq!(dest.join(".env").exists(), cow, ".env comes along on CoW");
    assert_eq!(dest.join("node_modules/pkg/index.js").exists(), cow);
    assert_eq!(changes(&dest), "");
    let list = jj(&dest, &["workspace", "list"]);
    assert!(list.contains("paseo-ws (current):"), "{list}");
    Ok(())
}

#[tokio::test]
async fn adopt_keeps_the_cloned_files_in_place() -> anyhow::Result<()> {
    let r = repo().await?;
    let dest = r.root.join("ws");
    let spec = r.spec(&dest, "paseo-ws");
    // Step 1, then the clone, by hand, to see what jj does with the files.
    jj(
        &r.main,
        &[
            "workspace",
            "add",
            "--name",
            "paseo-ws",
            "-r",
            "@-",
            "--sparse-patterns",
            "empty",
            if r.colocate {
                "--colocate"
            } else {
                "--no-colocate"
            },
            dest.to_str().unwrap_or_default(),
        ],
    );
    assert!(!dest.join("a.txt").exists(), "add empty writes no files");
    let none = super::exclude_matcher(&r.main, spec.exclude)?;
    fill(&COPY, &r.main, &dest, None, &none, &[])?;
    let inode = |p: &str| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            std::fs::metadata(dest.join(p)).expect("cloned file").ino()
        }
        #[cfg(not(unix))]
        {
            std::fs::metadata(dest.join(p)).expect("cloned file").len()
        }
    };
    let before = (inode("a.txt"), inode("big.bin"), inode("src/lib.rs"));
    jj(&dest, &["sparse", "reset"]);
    assert_eq!(
        before,
        (inode("a.txt"), inode("big.bin"), inode("src/lib.rs"))
    );
    assert_eq!(changes(&dest), "");
    Ok(())
}

#[tokio::test]
async fn clean_reverts_what_the_source_had_uncommitted() -> anyhow::Result<()> {
    let r = repo().await?;
    write(&r.main.join("a.txt"), "dirty\n");
    write(&r.main.join("scratch.txt"), "untracked\n");
    let dest = r.root.join("ws");
    let p = add_with(&r.jj, &r.spec(&dest, "paseo-ws"), Some(COPY)).await?;
    assert_eq!(p.method, PopulateMethod::Ficlone);
    assert_tracked_files(&dest);
    assert!(!dest.join("scratch.txt").exists(), "untracked file removed");
    assert!(dest.join(".env").exists(), "ignored files stay");
    assert_eq!(changes(&dest), "");
    // The source keeps its work.
    assert_eq!(read(&r.main.join("a.txt")), "dirty\n");
    assert!(changes(&r.main).contains("M a.txt"));
    Ok(())
}

#[tokio::test]
async fn without_clean_the_source_work_is_carried() -> anyhow::Result<()> {
    let r = repo().await?;
    write(&r.main.join("a.txt"), "dirty\n");
    let dest = r.root.join("fork");
    let spec = AddWorkspace {
        clean: false,
        ..r.spec(&dest, "paseo-fork")
    };
    add_with(&r.jj, &spec, Some(COPY)).await?;
    assert_eq!(read(&dest.join("a.txt")), "dirty\n");
    assert!(changes(&dest).contains("M a.txt"));
    Ok(())
}

#[tokio::test]
async fn a_clone_failing_midway_falls_back_to_checkout() -> anyhow::Result<()> {
    let r = repo().await?;
    let dest = r.root.join("ws");
    let failing = Cloner {
        file: exdev_in_src,
        ..COPY
    };
    let p = add_with(&r.jj, &r.spec(&dest, "paseo-ws"), Some(failing)).await?;
    assert_eq!(p.method, PopulateMethod::Checkout);
    assert_tracked_files(&dest);
    assert!(!dest.join(".env").exists(), "partial clone was cleared");
    assert!(!dest.join("node_modules").exists());
    assert_eq!(changes(&dest), "");
    Ok(())
}

#[tokio::test]
async fn sparse_paths_are_the_only_ones_cloned() -> anyhow::Result<()> {
    let r = repo().await?;
    let dest = r.root.join("ws");
    let sparse = ["src".to_string()];
    let spec = AddWorkspace {
        sparse: Some(&sparse),
        ..r.spec(&dest, "paseo-ws")
    };
    add_with(&r.jj, &spec, Some(COPY)).await?;
    assert_eq!(read(&dest.join("src/lib.rs")), "fn f() {}\n");
    assert!(!dest.join("a.txt").exists());
    assert!(!dest.join(".env").exists());
    assert_eq!(changes(&dest), "");
    Ok(())
}

#[tokio::test]
async fn excluded_paths_are_left_out() -> anyhow::Result<()> {
    let r = repo().await?;
    let dest = r.root.join("ws");
    let exclude = ["node_modules/".to_string()];
    let spec = AddWorkspace {
        exclude: &exclude,
        ..r.spec(&dest, "paseo-ws")
    };
    let cloner = platform_here().unwrap_or(COPY);
    add_with(&r.jj, &spec, Some(cloner)).await?;
    assert!(!dest.join("node_modules").exists());
    assert!(dest.join(".env").exists());
    assert_tracked_files(&dest);
    assert_eq!(changes(&dest), "");
    Ok(())
}

#[test]
fn different_devices_never_clone() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    // `/dev` is its own filesystem (devfs, devtmpfs) on macOS and Linux.
    assert!(detect(COPY, Path::new("/dev"), &tmp.path().join("ws")).is_none());
    assert!(detect(COPY, tmp.path(), &tmp.path().join("ws")).is_some());
    Ok(())
}

#[test]
fn probe_finds_the_platform_clone_call() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    #[cfg(target_os = "macos")]
    assert!(
        probe(PLATFORM.expect("a platform clone call"), tmp.path()),
        "temp dir is on APFS"
    );
    #[cfg(target_os = "linux")]
    {
        // tmpfs has no FICLONE.
        let shm = Path::new("/dev/shm");
        if shm.is_dir() {
            assert!(!probe(PLATFORM.expect("a platform clone call"), shm));
        }
        if let Some(dir) = std::env::var_os("PASEO_TEST_REFLINK_DIR") {
            assert!(probe(
                PLATFORM.expect("a platform clone call"),
                Path::new(&dir)
            ));
        }
    }
    assert!(
        !probe(COPY, &tmp.path().join("missing")),
        "probe errors are false"
    );
    assert_eq!(std::fs::read_dir(tmp.path())?.count(), 0, "probe cleans up");
    Ok(())
}

/// The platform call end to end on a reflink mount (Linux CI: a loop-mounted
/// XFS image with `reflink=1`).
#[tokio::test]
async fn ficlone_on_a_reflink_mount() -> anyhow::Result<()> {
    let Some(dir) = std::env::var_os("PASEO_TEST_REFLINK_DIR") else {
        return Ok(());
    };
    let r = repo_in(Path::new(&dir)).await?;
    let dest = r.root.join("ws");
    let p = add_with(&r.jj, &r.spec(&dest, "paseo-ws"), PLATFORM).await?;
    assert_ne!(p.method, PopulateMethod::Checkout);
    assert_tracked_files(&dest);
    assert!(dest.join("node_modules/pkg/index.js").exists());
    assert_eq!(changes(&dest), "");
    Ok(())
}

/// Times populate on a real repo: `PASEO_POPULATE_BENCH_SRC=<jj workspace
/// root> cargo test -p paseo-workspaces populate::tests::bench -- --ignored
/// --nocapture`. Adds and forgets a workspace in that repo.
#[tokio::test]
#[ignore = "needs PASEO_POPULATE_BENCH_SRC"]
async fn bench() -> anyhow::Result<()> {
    let src = PathBuf::from(std::env::var_os("PASEO_POPULATE_BENCH_SRC").unwrap_or_default());
    let tools = Tools::detect_from_env(None).await;
    let jj_bin = tools.jj()?;
    let tmp = tempfile::tempdir_in(src.parent().unwrap_or(&src))?;
    if let Some(cloner) = PLATFORM {
        let dest = tmp.path().join("fill-only");
        std::fs::create_dir(&dest)?;
        let none = super::exclude_matcher(&src, &[])?;
        let t = Instant::now();
        fill(&cloner, &src, &dest, None, &none, &[])?;
        println!(
            "{:?} clone alone: {} ms",
            cloner.method,
            t.elapsed().as_millis()
        );
    }
    let no_modules = ["node_modules/".to_string()];
    // The first platform run builds the snapshot base where there is one;
    // the second shows the steady state.
    let runs: [(Option<Cloner>, &[String]); 4] = [
        (PLATFORM, &[]),
        (PLATFORM, &[]),
        (PLATFORM, &no_modules),
        (None, &[]),
    ];
    for (i, (cloner, exclude)) in runs.into_iter().enumerate() {
        let dest = tmp.path().join(format!("ws{i}"));
        let name = format!("paseo-bench-{}-{i}", std::process::id());
        let spec = AddWorkspace {
            source: &src,
            dest: &dest,
            name: &name,
            on: "@-",
            colocate: tools.colocated_workspaces(),
            sparse: None,
            exclude,
            clean: true,
        };
        let t = Instant::now();
        let p = add_with(&jj_bin, &spec, cloner).await?;
        let total = t.elapsed().as_millis();
        let left = changes(&dest);
        println!(
            "{:?} exclude {exclude:?}: populate {} ms, total {total} ms, changes left: {}",
            p.method,
            p.ms,
            left.lines().count()
        );
        jj(&src, &["workspace", "forget", &name]);
    }
    Ok(())
}

/// A btrfs mount for the snapshot tests: the temp dir, or
/// `PASEO_TEST_REFLINK_DIR`, whichever is btrfs.
#[cfg(target_os = "linux")]
fn btrfs_dir() -> Option<PathBuf> {
    std::env::var_os("PASEO_TEST_REFLINK_DIR")
        .map(PathBuf::from)
        .into_iter()
        .chain([std::env::temp_dir()])
        .find(|d| snapshots_in(d))
}

#[cfg(target_os = "linux")]
fn set_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).expect("chmod");
}

/// The base subvolume follows the source between populates: edits, new and
/// removed files, a retargeted symlink, a file turned folder, a mode change.
/// Each workspace is its own subvolume, and removing it is `remove_dir_all`.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn snapshot_base_follows_the_source() -> anyhow::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let Some(dir) = btrfs_dir() else {
        return Ok(());
    };
    let r = repo_in(&dir).await?;
    let modules = r.main.join("node_modules");
    std::os::unix::fs::symlink("pkg/index.js", modules.join("tool"))?;
    write(&modules.join("thing"), "a file\n");

    let one = r.root.join("one");
    let p = add_with(&r.jj, &r.spec(&one, "paseo-one"), PLATFORM).await?;
    assert_eq!(p.method, PopulateMethod::Snapshot);
    assert!(
        super::btrfs::is_subvolume(&one),
        "the workspace is a subvolume"
    );
    assert_tracked_files(&one);
    assert_eq!(read(&one.join(".env")), "SECRET=1\n");
    assert_eq!(read(&one.join("node_modules/tool")), "module.exports = 1\n");
    assert_eq!(changes(&one), "");
    let list = jj(&one, &["workspace", "list"]);
    assert!(list.contains("paseo-one (current):"), "{list}");

    // Same size, so only the mtime tells the sync it changed.
    write(&modules.join("pkg/index.js"), "module.exports = 2\n");
    write(&modules.join("new/index.js"), "new\n");
    std::fs::remove_file(r.main.join(".env"))?;
    std::fs::remove_file(modules.join("tool"))?;
    std::os::unix::fs::symlink("new/index.js", modules.join("tool"))?;
    std::fs::remove_file(modules.join("thing"))?;
    write(&modules.join("thing/inside"), "a folder now\n");
    set_mode(&modules.join("new/index.js"), 0o755);

    let two = r.root.join("two");
    let p = add_with(&r.jj, &r.spec(&two, "paseo-two"), PLATFORM).await?;
    assert_eq!(p.method, PopulateMethod::Snapshot);
    assert_tracked_files(&two);
    assert_eq!(
        read(&two.join("node_modules/pkg/index.js")),
        "module.exports = 2\n"
    );
    assert_eq!(read(&two.join("node_modules/tool")), "new\n");
    assert!(!two.join(".env").exists());
    assert_eq!(
        read(&two.join("node_modules/thing/inside")),
        "a folder now\n"
    );
    let mode = std::fs::metadata(two.join("node_modules/new/index.js"))?
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o755);
    assert_eq!(changes(&two), "");
    // The first workspace kept its own copy.
    assert_eq!(
        read(&one.join("node_modules/pkg/index.js")),
        "module.exports = 1\n"
    );

    std::fs::remove_dir_all(&one)?;
    assert!(!one.exists());

    // A fork of a snapshot workspace snapshots it directly and carries its
    // work, with its own `.jj` rather than the source's.
    write(&two.join("a.txt"), "forked\n");
    let three = r.root.join("three");
    let spec = AddWorkspace {
        source: &two,
        clean: false,
        ..r.spec(&three, "paseo-three")
    };
    let p = add_with(&r.jj, &spec, PLATFORM).await?;
    assert_eq!(p.method, PopulateMethod::Snapshot);
    assert_eq!(read(&three.join("a.txt")), "forked\n");
    let list = jj(&three, &["workspace", "list"]);
    assert!(list.contains("paseo-three (current):"), "{list}");
    assert!(changes(&three).contains("M a.txt"));
    assert!(
        changes(&two).contains("M a.txt"),
        "the source keeps its work"
    );
    Ok(())
}

/// A base whose source is gone is removed by the next populate under the
/// same parent.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn bases_of_gone_sources_are_removed() -> anyhow::Result<()> {
    let Some(dir) = btrfs_dir() else {
        return Ok(());
    };
    let r = repo_in(&dir).await?;
    let fork_source = r.root.join("plain");
    write(&fork_source.join("a.txt"), "x\n");
    let bases = || -> Vec<String> {
        std::fs::read_dir(&r.root)
            .expect("root")
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with(".paseo-base-") && !n.ends_with(".lock"))
            .collect()
    };
    let none = super::exclude_matcher(&r.main, &[])?;
    // A plain directory as the source makes a second base.
    let made = r.root.join("made");
    std::fs::create_dir(&made)?;
    super::btrfs::populate(&fork_source, &made, &none)?;
    assert_eq!(read(&made.join("a.txt")), "x\n");
    assert_eq!(bases().len(), 1);
    std::fs::remove_dir_all(&fork_source)?;
    add_with(&r.jj, &r.spec(&r.root.join("ws"), "paseo-ws"), PLATFORM).await?;
    assert_eq!(bases().len(), 1, "the gone source's base was removed");
    Ok(())
}

#[tokio::test]
async fn nested_checkouts_stay_in_the_source() -> anyhow::Result<()> {
    let r = repo().await?;
    let dest = r.root.join("ws");
    let files = [
        "node_modules/fixture/.git/HEAD",
        "node_modules/linked/.git",
        "node_modules/other/.jj/repo",
        "node_modules/.claude/worktrees/backup/draft",
    ];
    for path in files {
        write(&r.main.join(path), "source");
    }
    add_with(
        &r.jj,
        &r.spec(&dest, "nested"),
        Some(platform_here().unwrap_or(COPY)),
    )
    .await?;
    for path in files {
        assert_eq!(read(&r.main.join(path)), "source");
        assert!(!dest.join(path).exists(), "{path}");
    }
    assert!(!dest.join("node_modules/fixture").exists());
    assert!(dest.join("node_modules/pkg/index.js").exists());
    Ok(())
}
