//! Populate by btrfs subvolume snapshot (docs/jj.md, "Methods, best first").
//!
//! `FICLONE` per file costs an inode create plus an extent-ref update per
//! file, and btrfs serialises them: a checkout with `node_modules` (~175k
//! files) takes 15-20 s on an idle 4-core host and up to two minutes under
//! build load, with or without threads. A snapshot copies a whole subvolume
//! in one call.
//!
//! The Main checkout is a plain directory, so it is mirrored into a **base**
//! subvolume beside the workspaces, `<parent>/.paseo-base-<hash>`. Each
//! populate brings the base up to date with a sync (one stat walk of each
//! side, a couple of seconds; only entries whose type, size, mtime or mode
//! differ are re-cloned) and snapshots it into the new workspace. A source
//! that already is a subvolume (a workspace made this way) is snapshotted
//! directly. The first populate of a source builds its base, which costs
//! what the per-file walk costs.
//!
//! Subvolumes are made with the `btrfs` CLI (btrfs-progs): the ioctls need
//! `unsafe`, which the workspace denies. Unprivileged users may create and
//! snapshot subvolumes they own, and since Linux 4.18 `rmdir` an empty one,
//! so `remove_dir_all` still deletes a workspace.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::io::{self, Write as _};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};

use ignore::gitignore::Gitignore;
use sha2::{Digest, Sha256};

const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;
/// `BTRFS_FIRST_FREE_OBJECTID`: the inode number of every subvolume's root.
const SUBVOLUME_ROOT_INO: u64 = 256;
const BASE_PREFIX: &str = ".paseo-base-";
const BASE_LOCK_SUFFIX: &str = ".lock";

/// Fill `dest`, a directory `jj workspace add` just made (holding only its
/// `.jj` and `.git`), from `source` by snapshot. `Unsupported` when this
/// pair can't (not btrfs, another filesystem, no `btrfs` CLI); `dest` is
/// then as it was.
pub(crate) fn populate(source: &Path, dest: &Path, exclude: &Gitignore) -> io::Result<()> {
    let parent = dest
        .parent()
        .ok_or_else(|| unsupported("dest has no parent"))?;
    if !is_btrfs(source) || !is_btrfs(parent) {
        return Err(unsupported("not btrfs"));
    }
    if is_subvolume(source) && exclude.is_empty() {
        // Its `.jj` and `.git` are the source workspace's own.
        return swap_in(source, dest, true);
    }
    if device(source) != device(parent) {
        return Err(unsupported("source and dest on different filesystems"));
    }
    let (base, _lock) = base_for(source, parent)?;
    let t = std::time::Instant::now();
    let stats = sync(source, &base, exclude)?;
    tracing::info!(
        base = %base.display(), cloned = stats.cloned, removed = stats.removed,
        ms = t.elapsed().as_millis(), "populate base synced"
    );
    swap_in(&base, dest, false)
}

fn unsupported(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, why.to_string())
}

// `f_type`'s width varies by target; it is `i64` on x86_64.
#[allow(clippy::useless_conversion)]
pub(crate) fn is_btrfs(p: &Path) -> bool {
    rustix::fs::statfs(p).is_ok_and(|s| i64::from(s.f_type) == BTRFS_SUPER_MAGIC)
}

pub(crate) fn is_subvolume(p: &Path) -> bool {
    is_btrfs(p)
        && fs::symlink_metadata(p).is_ok_and(|m| m.is_dir() && m.ino() == SUBVOLUME_ROOT_INO)
}

fn device(p: &Path) -> Option<u64> {
    fs::metadata(p).ok().map(|m| m.dev())
}

fn btrfs(args: &[&std::ffi::OsStr]) -> io::Result<()> {
    let out = Command::new("btrfs").args(args).output().map_err(|e| {
        if e.kind() == io::ErrorKind::NotFound {
            unsupported("no btrfs CLI on PATH")
        } else {
            e
        }
    })?;
    if out.status.success() {
        return Ok(());
    }
    Err(io::Error::other(format!(
        "btrfs {}: {}",
        args.iter()
            .map(|a| a.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" "),
        String::from_utf8_lossy(&out.stderr).trim()
    )))
}

/// Replace `dest` with a snapshot of `origin`, keeping the `.jj` and `.git`
/// that `jj workspace add` put in `dest`. A subvolume can't take a rename
/// from outside it, so `dest` moves aside, the snapshot takes its place, and
/// those few small files are copied back in. On error `dest` is put back.
fn swap_in(origin: &Path, dest: &Path, strip: bool) -> io::Result<()> {
    let name = dest
        .file_name()
        .ok_or_else(|| unsupported("dest has no name"))?;
    let mut aside_name = OsString::from(".paseo-add-");
    aside_name.push(name);
    let aside = dest.with_file_name(aside_name);
    fs::rename(dest, &aside)?;
    let filled = btrfs(&[
        "subvolume".as_ref(),
        "snapshot".as_ref(),
        origin.as_os_str(),
        dest.as_os_str(),
    ])
    .and_then(|()| {
        let adopted = (|| {
            if strip {
                remove_if_present(&dest.join(".jj"))?;
                remove_if_present(&dest.join(".git"))?;
            }
            copy_small_tree(&aside, dest)
        })();
        if adopted.is_err() {
            let _ = fs::remove_dir_all(dest);
        }
        adopted
    });
    match filled {
        Ok(()) => {
            if let Err(e) = fs::remove_dir_all(&aside) {
                tracing::warn!(path = %aside.display(), "populate: left the add dir behind: {e}");
            }
            Ok(())
        }
        Err(e) => {
            fs::rename(&aside, dest)?;
            Err(e)
        }
    }
}

fn remove_if_present(p: &Path) -> io::Result<()> {
    match fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(p),
        Ok(_) => fs::remove_file(p),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Byte-copy `from`'s entries into `to` (a handful of jj and git files).
fn copy_small_tree(from: &Path, to: &Path) -> io::Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let (src, dst) = (entry.path(), to.join(entry.file_name()));
        let kind = entry.file_type()?;
        if kind.is_dir() {
            fs::create_dir(&dst)?;
            copy_small_tree(&src, &dst)?;
            fs::set_permissions(&dst, entry.metadata()?.permissions())?;
        } else if kind.is_symlink() {
            std::os::unix::fs::symlink(fs::read_link(&src)?, &dst)?;
        } else {
            fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------- the base

/// The base subvolume for `source` under `parent`, created if missing, and
/// the lock that keeps other populates (this daemon's or another's) off it
/// until dropped. Bases whose source is gone are removed on the way.
fn base_for(source: &Path, parent: &Path) -> io::Result<(PathBuf, File)> {
    let source = fs::canonicalize(source)?;
    let hash = Sha256::digest(source.as_os_str().as_encoded_bytes());
    let key: String = hash.iter().take(6).map(|b| format!("{b:02x}")).collect();
    let base = parent.join(format!("{BASE_PREFIX}{key}"));
    let lock_path = parent.join(format!("{BASE_PREFIX}{key}{BASE_LOCK_SUFFIX}"));
    collect_orphans(parent, &lock_path);
    let mut lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)?;
    rustix::fs::flock(&lock, rustix::fs::FlockOperation::LockExclusive)?;
    lock.set_len(0)?;
    lock.write_all(source.as_os_str().as_encoded_bytes())?;
    if !is_subvolume(&base) {
        remove_if_present(&base)?;
        btrfs(&["subvolume".as_ref(), "create".as_ref(), base.as_os_str()])?;
    }
    Ok((base, lock))
}

/// Remove bases (and their lock files) whose recorded source no longer
/// exists. Best effort; a base in use holds its lock and is skipped.
fn collect_orphans(parent: &Path, keep: &Path) {
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let Some(key) = name
            .strip_prefix(BASE_PREFIX)
            .and_then(|n| n.strip_suffix(BASE_LOCK_SUFFIX))
        else {
            continue;
        };
        let lock_path = entry.path();
        if lock_path == keep {
            continue;
        }
        let Ok(recorded) = fs::read(&lock_path) else {
            continue;
        };
        let source = PathBuf::from(String::from_utf8_lossy(&recorded).into_owned());
        if recorded.is_empty() || source.exists() {
            continue;
        }
        let Ok(lock) = File::open(&lock_path) else {
            continue;
        };
        if rustix::fs::flock(&lock, rustix::fs::FlockOperation::NonBlockingLockExclusive).is_err() {
            continue;
        }
        let base = parent.join(format!("{BASE_PREFIX}{key}"));
        match remove_if_present(&base) {
            Ok(()) => {
                let _ = fs::remove_file(&lock_path);
                tracing::info!(base = %base.display(), source = %source.display(), "removed populate base of a gone source");
            }
            Err(e) => tracing::warn!(base = %base.display(), "removing populate base: {e}"),
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct SyncStats {
    pub cloned: u64,
    pub removed: u64,
}

/// Make `base` match `source` (minus `.jj`, `.git` and `exclude`): files
/// whose type, size, mtime or mode differ are re-cloned with their mtime,
/// entries the source lacks are removed. Entries that vanish from the
/// source mid-walk (an agent editing the Main checkout) are skipped.
///
/// With nothing to change this is two stat walks of ~200k entries, so
/// directories are compared by a few threads at once.
pub(crate) fn sync(source: &Path, base: &Path, exclude: &Gitignore) -> io::Result<SyncStats> {
    let walk = SyncWalk {
        exclude,
        state: Mutex::new(SyncState {
            queue: vec![SyncJob {
                src: source.to_path_buf(),
                dst: base.to_path_buf(),
                rel: PathBuf::new(),
            }],
            ..SyncState::default()
        }),
        wake: Condvar::new(),
        failed: AtomicBool::new(false),
        cloned: AtomicU64::new(0),
        removed: AtomicU64::new(0),
    };
    let threads = std::thread::available_parallelism()
        .map_or(2, std::num::NonZeroUsize::get)
        .clamp(1, 8);
    std::thread::scope(|s| {
        for _ in 0..threads {
            s.spawn(|| walk.work());
        }
    });
    let state = walk
        .state
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(e) = state.error {
        return Err(e);
    }
    // Deepest first: a parent's mode can take away the write bit.
    let mut modes = state.modes;
    modes.sort_by(|a, b| b.0.cmp(&a.0));
    for (dir, mode) in modes {
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode))?;
    }
    Ok(SyncStats {
        cloned: walk.cloned.into_inner(),
        removed: walk.removed.into_inner(),
    })
}

struct SyncWalk<'a> {
    exclude: &'a Gitignore,
    state: Mutex<SyncState>,
    wake: Condvar,
    /// Set with `SyncState::error`; read without the lock between entries.
    failed: AtomicBool,
    cloned: AtomicU64,
    removed: AtomicU64,
}

#[derive(Default)]
struct SyncState {
    /// Directories to compare, each already present in the base.
    queue: Vec<SyncJob>,
    /// Threads comparing one now: the walk is over at 0 with an empty queue.
    busy: usize,
    error: Option<io::Error>,
    /// Base directories whose mode is set once their entries are in.
    modes: Vec<(PathBuf, u32)>,
}

struct SyncJob {
    src: PathBuf,
    dst: PathBuf,
    rel: PathBuf,
}

impl SyncWalk<'_> {
    fn lock(&self) -> std::sync::MutexGuard<'_, SyncState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn work(&self) {
        let mut state = self.lock();
        loop {
            if state.error.is_some() {
                return;
            }
            if let Some(job) = state.queue.pop() {
                state.busy += 1;
                drop(state);
                let result = self.dir(&job);
                state = self.lock();
                state.busy -= 1;
                if let Err(e) = result {
                    state.error.get_or_insert(e);
                    self.failed.store(true, Ordering::Relaxed);
                }
                if state.error.is_some() || (state.busy == 0 && state.queue.is_empty()) {
                    self.wake.notify_all();
                }
            } else if state.busy == 0 {
                return;
            } else {
                state = self
                    .wake
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }
    }

    /// Compare one directory; its subdirectories are queued.
    fn dir(&self, job: &SyncJob) -> io::Result<()> {
        let (src, dst, rel) = (&job.src, &job.dst, &job.rel);
        let Some(mut want) = gone(entries(src))? else {
            return Ok(());
        };
        want.retain(|name, m| {
            let top_vcs = rel.as_os_str().is_empty() && (name == ".jj" || name == ".git");
            !top_vcs
                && (self.exclude.is_empty()
                    || !self.exclude.matched(rel.join(name), m.is_dir()).is_ignore())
        });
        let mut have = entries(dst)?;
        have.retain(|name, m| {
            let keep = want.get(name).is_some_and(|w| kind(w) == kind(m));
            if !keep {
                self.removed.fetch_add(1, Ordering::Relaxed);
                if let Err(e) = remove_if_present(&dst.join(name)) {
                    tracing::warn!(path = %dst.join(name).display(), "populate base: {e}");
                }
            }
            keep
        });
        let mut subdirs = vec![];
        for (name, w) in &want {
            if self.failed.load(Ordering::Relaxed) {
                return Ok(());
            }
            let (s, d) = (src.join(name), dst.join(name));
            let h = have.get(name);
            match kind(w) {
                Kind::Dir => {
                    if h.is_none() {
                        fs::create_dir(&d)?;
                    }
                    // Writable while its entries change; the source's mode after.
                    let writable = mode(w) | 0o700;
                    if h.is_none_or(|h| mode(h) != writable) {
                        fs::set_permissions(&d, fs::Permissions::from_mode(writable))?;
                    }
                    if mode(w) != writable {
                        self.lock().modes.push((d.clone(), mode(w)));
                    }
                    subdirs.push(SyncJob {
                        src: s,
                        dst: d,
                        rel: rel.join(name),
                    });
                }
                Kind::File => {
                    if h.is_some_and(|h| same_file(h, w)) {
                        continue;
                    }
                    if h.is_some() {
                        fs::remove_file(&d)?;
                    }
                    if gone(crate::populate::reflink(&s, &d))?.is_none() {
                        continue;
                    }
                    // `reflink` gave it the source's mode; the mtime is how the
                    // next sync knows it is current.
                    let mtime = rustix::fs::Timespec {
                        tv_sec: w.mtime(),
                        tv_nsec: w.mtime_nsec(),
                    };
                    rustix::fs::utimensat(
                        rustix::fs::CWD,
                        &d,
                        &rustix::fs::Timestamps {
                            last_access: rustix::fs::Timespec {
                                tv_sec: 0,
                                tv_nsec: rustix::fs::UTIME_OMIT,
                            },
                            last_modification: mtime,
                        },
                        rustix::fs::AtFlags::empty(),
                    )?;
                    self.cloned.fetch_add(1, Ordering::Relaxed);
                }
                Kind::Symlink => {
                    let Some(target) = gone(fs::read_link(&s))? else {
                        continue;
                    };
                    if h.is_some() {
                        if fs::read_link(&d).is_ok_and(|t| t == target) {
                            continue;
                        }
                        fs::remove_file(&d)?;
                    }
                    std::os::unix::fs::symlink(&target, &d)?;
                    self.cloned.fetch_add(1, Ordering::Relaxed);
                }
                Kind::Other => {} // sockets, fifos and devices aren't workspace content
            }
        }
        if !subdirs.is_empty() {
            self.lock().queue.extend(subdirs);
            self.wake.notify_all();
        }
        Ok(())
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Kind {
    Dir,
    File,
    Symlink,
    Other,
}

fn kind(m: &Metadata) -> Kind {
    let t = m.file_type();
    if t.is_dir() {
        Kind::Dir
    } else if t.is_file() {
        Kind::File
    } else if t.is_symlink() {
        Kind::Symlink
    } else {
        Kind::Other
    }
}

fn entries(dir: &Path) -> io::Result<HashMap<OsString, Metadata>> {
    let mut out = HashMap::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        match entry.metadata() {
            Ok(m) => {
                out.insert(entry.file_name(), m);
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

fn gone<T>(r: io::Result<T>) -> io::Result<Option<T>> {
    match r {
        Ok(v) => Ok(Some(v)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

fn mode(m: &Metadata) -> u32 {
    m.permissions().mode() & 0o7777
}

fn same_file(a: &Metadata, b: &Metadata) -> bool {
    a.len() == b.len()
        && a.mtime() == b.mtime()
        && a.mtime_nsec() == b.mtime_nsec()
        && mode(a) == mode(b)
}
