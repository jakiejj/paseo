//! Copy-on-write snapshots of a warm Cargo target.

use crate::{Lease, Pool, builds, cache, cargo::Invocation, digest, pool};
use anyhow::{Context, Result, ensure};
use rustix::fs::{AtFlags, CWD, Timestamps, UTIME_OMIT, utimensat};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{self, ErrorKind},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

#[derive(Debug, PartialEq)]
pub enum Adoption {
    Hit,
    Missing,
    NoCow,
    Failed,
    /// A signal arrived while cloning. The caller exits with 130.
    Interrupted,
}

/// `workspace` is the Cargo workspace relative to the repository: two of them can hold packages with
/// equal names, which Cargo cannot tell apart in a shared target.
pub fn namespace(pool: &Pool, project: &str, rustc: &str, workspace: &Path) -> PathBuf {
    use std::env::consts::{ARCH, OS};
    pool.root.join("rust").join(digest([
        project.as_bytes(),
        OS.as_bytes(),
        ARCH.as_bytes(),
        rustc.as_bytes(),
        workspace.as_os_str().as_encoded_bytes(),
    ]))
}

/// The nearest folder above a Cargo workspace that is a jj or Git checkout.
pub fn repository(workspace: &Path) -> &Path {
    workspace
        .ancestors()
        .find(|p| p.join(".git").exists() || p.join(".jj").exists())
        .unwrap_or(workspace)
}

fn walk(dir: &Path, visit: &mut impl FnMut(&Path, fs::FileType) -> Result<bool>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let path = entry.path();
        if visit(&path, ty)? && ty.is_dir() {
            walk(&path, visit)?;
        }
    }
    Ok(())
}

fn unrecorded(name: &str) -> bool {
    matches!(name, "target" | "node_modules" | ".git" | ".jj")
}

fn sources(root: &Path, mut visit: impl FnMut(&Path, fs::FileType) -> Result<bool>) -> Result<()> {
    walk(root, &mut |path, ty| {
        if ty.is_dir()
            && path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(unrecorded)
        {
            return Ok(false);
        }
        visit(path.strip_prefix(root)?, ty)
    })
}

#[derive(serde::Serialize, serde::Deserialize, PartialEq, Clone)]
pub enum Input {
    File(String),
    Link(Vec<u8>),
}
pub type Record = BTreeMap<PathBuf, Input>;

/// Everything a build of the tree at `root` may read and an adopter will compare.
pub fn record(root: &Path) -> Result<Record> {
    let mut record = Record::new();
    sources(root, |rel, ty| {
        if !ty.is_dir() {
            record.insert(rel.to_owned(), input(&root.join(rel), ty)?);
        }
        Ok(true)
    })?;
    Ok(record)
}

fn hash(path: &Path) -> Result<String> {
    let mut h = Sha256::new();
    io::copy(&mut File::open(path)?, &mut h)?;
    Ok(hex::encode(h.finalize()))
}
fn input(path: &Path, ty: fs::FileType) -> Result<Input> {
    if ty.is_symlink() {
        return Ok(Input::Link(
            fs::read_link(path)?.as_os_str().as_encoded_bytes().to_vec(),
        ));
    }
    ensure!(ty.is_file(), "unsupported input {}", path.display());
    Ok(Input::File(hash(path)?))
}

fn roots(path: &Path) -> Result<Vec<String>> {
    let mut paths = vec![];
    for p in [path, &path.canonicalize()?] {
        let s = p
            .to_str()
            .context("invalid build path")?
            .trim_end_matches('/');
        ensure!(!s.is_empty(), "empty build path");
        paths.push(s.to_owned());
        paths.push(s.replace(' ', r"\ "));
    }
    paths.sort();
    paths.dedup();
    Ok(paths)
}
fn mentions(line: &str, roots: &[String]) -> bool {
    roots.iter().any(|root| {
        line.match_indices(root).any(|(i, _)| {
            let tail = &line[i + root.len()..];
            tail.is_empty()
                || tail
                    .starts_with(|c: char| c == '/' || c.is_whitespace() || ":,;\"')]}".contains(c))
        })
    })
}
struct Publisher<'a> {
    /// Canonical root of the source tree.
    source: PathBuf,
    target: PathBuf,
    registry: Vec<PathBuf>,
    src: Vec<String>,
    dst: Vec<String>,
    record: &'a Record,
    cargo: &'a Invocation,
}

impl Publisher<'_> {
    /// Whether an adopter can tell that this input changed: it is recorded, cannot change (registry
    /// sources), or belongs to the target itself.
    fn covered(&self, path: &Path) -> bool {
        let Ok(path) = path.canonicalize() else {
            return false;
        };
        if path.starts_with(&self.target) || self.registry.iter().any(|r| path.starts_with(r)) {
            return true;
        }
        let Ok(rel) = path.strip_prefix(&self.source) else {
            return false;
        };
        if !path.is_dir() {
            return matches!(self.record.get(rel), Some(Input::File(_)));
        }
        let mut whole = true;
        walk(&path, &mut |p, ty| {
            whole &= !(ty.is_symlink()
                || ty.is_dir()
                    && p.file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(unrecorded));
            Ok(whole)
        })
        .is_ok()
            && whole
    }

    /// Whether a unit must be rebuilt by whoever adopts it. Adds the build scripts to rerun to `drops`.
    fn tied(&self, unit: &Path, drops: &mut BTreeSet<PathBuf>) -> Result<bool> {
        let package = unit
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .and_then(|n| self.cargo.members.get(n));
        let stdout = unit.join("run/stdout");
        if stdout.try_exists()? {
            let text = fs::read_to_string(stdout)?;
            if mentions(&text, &self.src) {
                return Ok(true);
            }
            if let Some(dir) = package
                && text
                    .lines()
                    .filter_map(|l| {
                        l.strip_prefix("cargo::rerun-if-changed=")
                            .or_else(|| l.strip_prefix("cargo:rerun-if-changed="))
                    })
                    .any(|p| !self.covered(&dir.join(p)))
            {
                return Ok(true);
            }
        }
        let out = unit.join("out");
        if !out.try_exists()? {
            return Ok(false);
        }
        for entry in fs::read_dir(out)? {
            let path = entry?.path();
            if path.extension().is_none_or(|e| e != "d") {
                continue;
            }
            let mut out_dir = false;
            let mut inputs = vec![];
            for line in fs::read_to_string(path)?.lines() {
                if let Some(value) = line.strip_prefix("# env-dep:") {
                    if value.starts_with("OUT_DIR=") {
                        out_dir = true;
                    } else if mentions(line, &self.src) || mentions(line, &self.dst) {
                        return Ok(true);
                    }
                } else if let Some(input) = line.strip_suffix(':') {
                    let input = PathBuf::from(input.replace(r"\ ", " "));
                    // The target may be inside the sources.
                    if input.is_absolute() && self.dst.iter().any(|d| input.starts_with(d)) {
                        let text = fs::read(&input).unwrap_or_default();
                        let text = String::from_utf8_lossy(&text);
                        if mentions(&text, &self.src) || mentions(&text, &self.dst) {
                            // Rebuilding the reader alone would read the same file again.
                            drops
                                .extend(input.ancestors().find(|p| is_unit(p)).map(Path::to_owned));
                            return Ok(true);
                        }
                        // It expands to the generated file's own path.
                        if text.contains("file!") {
                            return Ok(true);
                        }
                    } else if mentions(line, &self.src)
                        || !self.covered(&self.cargo.workspace.join(&input))
                    {
                        return Ok(true);
                    }
                    inputs.push(self.cargo.workspace.join(input));
                }
            }
            if out_dir && !only_includes_out_dir(&inputs) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

/// `include!(concat!(env!("OUT_DIR"), …))` is done with the path once compiled. Any other use, or one
/// inside another crate's macro, may leave the path in the program.
fn only_includes_out_dir(inputs: &[PathBuf]) -> bool {
    let mut found = false;
    for input in inputs {
        let Ok(text) = fs::read_to_string(input) else {
            continue;
        };
        let text: String = text.split_whitespace().collect();
        let text = text.replace("::std::", "").replace("::core::", "");
        let text = text.replace("std::", "").replace("core::", "");
        for (at, _) in text.match_indices("\"OUT_DIR\"") {
            let before = &text[..at];
            if !["include!", "include_str!", "include_bytes!"]
                .iter()
                .any(|m| before.ends_with(&format!("{m}(concat!(env!(")))
            {
                return false;
            }
            found = true;
        }
    }
    found
}

/// `…/build/<package>/<16 hex digits>`
fn is_unit(path: &Path) -> bool {
    path.ancestors()
        .nth(2)
        .is_some_and(|p| p.ends_with("build"))
        && path.file_name().is_some_and(|n| {
            n.len() == 16 && n.as_encoded_bytes().iter().all(u8::is_ascii_hexdigit)
        })
}

fn prune(source: &Path, target: &Path, record: &Record, cargo: &Invocation) -> Result<()> {
    let publisher = Publisher {
        source: source.canonicalize()?,
        target: target.canonicalize()?,
        registry: std::env::var_os("CARGO_HOME")
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".cargo")))
            .into_iter()
            .flat_map(|h| ["registry/src", "git/checkouts"].map(|d| h.join(d).canonicalize()))
            .flatten()
            .collect(),
        src: roots(source)?,
        dst: roots(target)?,
        record,
        cargo,
    };
    let mut found = false;
    let mut drops = BTreeSet::new();
    walk(target, &mut |path, ty| {
        if !ty.is_dir() {
            return Ok(false);
        }
        if path.ends_with("incremental") {
            fs::remove_dir_all(path)?;
            return Ok(false);
        }
        if matches!(path.strip_prefix(target)?.components().count(), 4 | 5)
            && is_unit(path)
            && (path.join("fingerprint/invoked.timestamp").try_exists()?
                || path.join("run/invoked.timestamp").try_exists()?)
        {
            found = true;
            if publisher.tied(path, &mut drops)? {
                drops.insert(path.to_owned());
            }
            return Ok(false);
        }
        Ok(true)
    })?;
    ensure!(found, "unknown Cargo target layout");
    for unit in drops {
        fs::remove_dir_all(unit)?;
    }
    Ok(())
}

fn clean_pending(base: &Path) -> Result<bool> {
    let mut removed = false;
    for entry in fs::read_dir(base)? {
        let entry = entry?;
        if entry
            .file_name()
            .as_encoded_bytes()
            .starts_with(b".pending-")
            && entry.file_type()?.is_dir()
        {
            fs::remove_dir_all(entry.path())?;
            removed = true;
        }
    }
    Ok(removed)
}

// Never recursively delete a directory that a reader can discover after a crash.
fn retire(base: &Path) -> Result<Option<tempfile::TempDir>> {
    let snapshot = base.join("snapshot");
    if !snapshot.try_exists()? {
        return Ok(None);
    }
    let old = tempfile::Builder::new()
        .prefix(".pending-")
        .tempdir_in(base)?;
    fs::rename(snapshot, old.path().join("old"))?;
    Ok(Some(old))
}

/// Move `target`, built from an empty folder by one job, into the namespace `base`. `before` is the
/// record of the tree at `source` from before the build.
pub async fn publish(
    pool: &Pool,
    base: &Path,
    source: &Path,
    before: &Tree,
    cargo: &Invocation,
    about: &About,
) -> Result<()> {
    let target = &cargo.target;
    // New files are build output. An edited input was compiled in one of two versions.
    ensure!(
        before
            .files
            .iter()
            .all(|(rel, seen)| seen.untouched(&source.join(rel))),
        "the recipe changed its own sources; nothing published"
    );
    let record = before
        .files
        .iter()
        .map(|(rel, seen)| (rel.clone(), seen.input.clone()))
        .collect();
    prune(source, target, &record, cargo)?;
    let v = rustix::fs::statvfs(&pool.root)?;
    let free = v.f_bavail.saturating_mul(v.f_frsize) >> 30;
    if free < pool.limits.free_disk_gib {
        eprintln!("build pool: skipping Rust snapshot below disk floor");
        builds::event(
            pool,
            "publish-skipped",
            json!({"freeGib": free, "snapshot": about}),
        );
        return Ok(());
    }
    fs::create_dir_all(base)?;
    let _lock = pool::lock_wait(&base.join("lock")).await?;
    clean_pending(base)?;
    let stage = tempfile::Builder::new()
        .prefix(".pending-")
        .tempdir_in(base)?;
    fs::rename(target, stage.path().join("target"))?;
    fs::write(stage.path().join("record"), serde_json::to_vec(&record)?)?;
    fs::write(stage.path().join("probe"), "cow")?;
    fs::write(stage.path().join("about"), serde_json::to_vec(about)?)?;
    let old = retire(base)?;
    fs::rename(stage.path(), base.join("snapshot"))?;
    if let Some(old) = old {
        old.close()?;
    }
    Ok(())
}

/// What `paseo-build status` shows of a snapshot. Nothing reads it to decide on reuse.
#[derive(serde::Serialize, serde::Deserialize, Default)]
pub struct About {
    pub project: String,
    /// The Cargo workspace inside the repository.
    pub workspace: PathBuf,
    pub commit: String,
    pub rust: String,
}

/// The `snapshots` value of `paseo-build status`. A snapshot from before `about` existed shows its
/// age only.
pub fn list(pool: &Pool) -> serde_json::Value {
    let mut all = vec![];
    for entry in fs::read_dir(pool.root.join("rust"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let snapshot = entry.path().join("snapshot");
        // Written once, when the snapshot is made.
        let Ok(made) = snapshot
            .join("record")
            .metadata()
            .and_then(|m| m.modified())
        else {
            continue;
        };
        let about: Option<About> = fs::read(snapshot.join("about"))
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok());
        let age = made.elapsed().unwrap_or_default().as_secs_f64() / 3600.;
        let mut row = serde_json::json!(about.unwrap_or_default());
        if let Some(row) = row.as_object_mut() {
            row.retain(|_, v| v != "");
            row.insert(
                "ageHours".into(),
                serde_json::json!((age * 10.).round() / 10.),
            );
        }
        all.push((made, row));
    }
    all.sort_by_key(|(made, _)| std::cmp::Reverse(*made));
    all.into_iter().map(|(_, row)| row).collect()
}

/// Remove the snapshots nobody is reading. `free_gib` is the free disk that triggered this, and
/// goes into the event each removal records.
pub fn reclaim(pool: &Pool, free_gib: u64) -> bool {
    let Ok(entries) = fs::read_dir(pool.root.join("rust")) else {
        return false;
    };
    let mut removed = false;
    for entry in entries.flatten() {
        let base = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir())
            && let Ok(Some(_lock)) = pool::lock(&base.join("lock"))
        {
            removed |= clean_pending(&base).unwrap_or(false);
            let about = snapshot_about(&base);
            if let Ok(Some(old)) = retire(&base) {
                builds::event(
                    pool,
                    "snapshot-reclaimed",
                    json!({"freeGib": free_gib, "snapshot": about}),
                );
                removed |= old.close().is_ok();
            }
        }
    }
    removed
}

/// The `about` file of the snapshot in `base`, or null when there is none.
fn snapshot_about(base: &Path) -> serde_json::Value {
    fs::read(base.join("snapshot").join("about"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(serde_json::Value::Null)
}

/// Linux stamps files from a clock that ticks every few milliseconds. Wait until a later write is
/// certain to get a later time.
fn tick() {
    std::thread::sleep(Duration::from_millis(20));
}

fn set_time(path: &Path, time: SystemTime) -> Result<()> {
    let d = time.duration_since(SystemTime::UNIX_EPOCH)?;
    let times = Timestamps {
        last_access: rustix::fs::Timespec {
            tv_sec: 0,
            tv_nsec: UTIME_OMIT,
        },
        last_modification: rustix::fs::Timespec {
            tv_sec: d.as_secs().try_into()?,
            tv_nsec: d.subsec_nanos().into(),
        },
    };
    utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW)?;
    Ok(())
}
fn touch(path: &Path, t: SystemTime) -> Result<()> {
    for _ in 0..5 {
        if path.symlink_metadata()?.modified()? > t {
            return Ok(());
        }
        set_time(path, SystemTime::now().max(t + Duration::from_nanos(1)))?;
        if path.symlink_metadata()?.modified()? > t {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    anyhow::bail!("cannot advance {}", path.display())
}

fn reconcile(workspace: &Path, mut record: Record, t: SystemTime) -> Result<()> {
    let root = repository(workspace);
    let mut dirs = BTreeSet::from([PathBuf::new()]);
    sources(root, |rel, ty| {
        let path = root.join(rel);
        let local = path.starts_with(workspace);
        if ty.is_dir() {
            if seed_pid(&path).is_some() {
                return Ok(false);
            }
            if !local
                && !workspace.starts_with(&path)
                && !record
                    .range(rel.to_owned()..)
                    .next()
                    .is_some_and(|(k, _)| k.starts_with(rel))
            {
                return Ok(false);
            }
            dirs.insert(rel.to_owned());
            if let Some(old) = record.remove(rel) {
                ensure!(!matches!(old, Input::Link(_)), "links differ");
                touch(&path, t)?;
            }
        } else {
            let old = record.remove(rel);
            if local || old.is_some() {
                let new = input(&path, ty)?;
                if old.as_ref() != Some(&new) {
                    // Cargo reads the time of what a link points to, which may be old.
                    ensure!(
                        old.is_none()
                            || !matches!(
                                (&old, &new),
                                (Some(Input::Link(_)), _) | (_, Input::Link(_))
                            ),
                        "links differ"
                    );
                    touch(&path, t)?;
                }
            }
        }
        Ok(true)
    })?;
    for (missing, old) in &record {
        ensure!(!matches!(old, Input::Link(_)), "links differ");
        let parent = missing
            .ancestors()
            .skip(1)
            .find(|p| dirs.contains(*p))
            .context("invalid record path")?;
        touch(&root.join(parent), t)?;
        // A build script without rerun-if lines watches its package's files, not the folders.
        if let Some(manifest) = missing
            .ancestors()
            .skip(1)
            .map(|p| root.join(p).join("Cargo.toml"))
            .find(|p| p.is_file())
        {
            touch(&manifest, t)?;
        }
    }
    Ok(())
}

pub(crate) fn probe(src: &Path, dst: &Path) -> Result<()> {
    let file = File::open(src)?;
    #[cfg(target_os = "macos")]
    rustix::fs::fclonefileat(file, CWD, dst, rustix::fs::CloneFlags::empty())?;
    #[cfg(target_os = "linux")]
    rustix::fs::ioctl_ficlone(File::create_new(dst)?, file)?;
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    anyhow::bail!("no clone support");
    Ok(())
}

fn seed_pid(path: &Path) -> Option<rustix::process::Pid> {
    let (pid, suffix) = path
        .file_name()?
        .to_str()?
        .strip_prefix(".paseo-seed-")?
        .split_once('-')?;
    let n = pid.parse::<i32>().ok()?;
    if n <= 0 || suffix.is_empty() {
        return None;
    }
    // A user's folder can have a name like ours.
    if fs::read_to_string(path.join(".gitignore")).ok()? != MARKER {
        return None;
    }
    rustix::process::Pid::from_raw(n)
}

const MARKER: &str = "# paseo-build target clone, safe to delete\n*\n";

fn reap(parent: &Path) -> Result<()> {
    use rustix::process::test_kill_process;
    for entry in fs::read_dir(parent)? {
        let entry = entry?;
        if let Some(pid) = seed_pid(&entry.path())
            && test_kill_process(pid) == Err(rustix::io::Errno::SRCH)
            && entry.file_type()?.is_dir()
            && let Err(e) = fs::remove_dir_all(entry.path())
            && e.kind() != ErrorKind::NotFound
        {
            return Err(e.into());
        }
    }
    Ok(())
}

async fn install(
    base: &Path,
    cargo: &Invocation,
    leases: &[Lease],
    check: fn(&Path, &Path) -> Result<()>,
) -> Result<Adoption> {
    let snapshot = base.join("snapshot");
    if !base.try_exists()? {
        return Ok(Adoption::Missing);
    }
    let lock = cache::reader(&base.join("lock")).await?;
    if !snapshot.try_exists()? {
        return Ok(Adoption::Missing);
    }
    let parent = cargo.target.parent().context("missing target parent")?;
    fs::create_dir_all(parent)?;
    reap(parent)?;
    let temp = tempfile::Builder::new()
        .prefix(&format!(".paseo-seed-{}-", std::process::id()))
        .tempdir_in(parent)?;
    // jj would otherwise snapshot the clone.
    fs::write(temp.path().join(".gitignore"), MARKER)?;
    if check(&snapshot.join("probe"), &temp.path().join("probe")).is_err() {
        return Ok(Adoption::NoCow);
    }
    let record = serde_json::from_slice(&fs::read(snapshot.join("record"))?)?;
    let clone = temp.path().join("target");
    cache::clone_tree(&snapshot.join("target"), &clone, leases).await?;
    drop(lock);
    let t = SystemTime::now();
    tick();
    set_time(&clone, t)?;
    walk(&clone, &mut |path, _| {
        set_time(path, t)?;
        Ok(true)
    })?;
    reconcile(&cargo.workspace, record, t)?;
    // Never replace a target that appeared meanwhile, not even an empty one.
    use rustix::fs::{RenameFlags, renameat_with};
    match renameat_with(CWD, &clone, CWD, &cargo.target, RenameFlags::NOREPLACE) {
        Ok(()) => {}
        Err(rustix::io::Errno::EXIST) if cargo.target.is_dir() => {}
        Err(e) => return Err(e.into()),
    }
    Ok(Adoption::Hit)
}

pub async fn adopt(base: &Path, cargo: &Invocation, leases: &[Lease]) -> Adoption {
    match install(base, cargo, leases, probe).await {
        Ok(outcome) => outcome,
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == ErrorKind::Interrupted) =>
        {
            Adoption::Interrupted
        }
        Err(e) => {
            eprintln!("build pool: Rust seed failed: {e:#}");
            Adoption::Failed
        }
    }
}

/// One source file at one moment.
#[derive(serde::Serialize, serde::Deserialize)]
struct Seen {
    input: Input,
    /// `None` once a job changed the file.
    time: Option<SystemTime>,
    inode: u64,
    /// The status change time, which a job cannot set back.
    changed: (i64, i64),
}

impl Seen {
    fn new(path: &Path, input: Input) -> Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let meta = path.symlink_metadata()?;
        Ok(Self {
            input,
            time: Some(meta.modified()?),
            inode: meta.ino(),
            changed: (meta.ctime(), meta.ctime_nsec()),
        })
    }

    fn untouched(&self, path: &Path) -> bool {
        use std::os::unix::fs::MetadataExt;
        path.symlink_metadata()
            .is_ok_and(|m| m.ino() == self.inode && (m.ctime(), m.ctime_nsec()) == self.changed)
    }
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
pub struct Tree {
    /// What the times are valid for. Another Cargo workspace may reuse the same unit names.
    key: String,
    files: BTreeMap<PathBuf, Seen>,
}

/// The tree at `root` before a job starts.
pub fn tree(key: &str, root: &Path) -> Result<Tree> {
    let mut files = BTreeMap::new();
    for (rel, input) in record(root)? {
        let seen = Seen::new(&root.join(&rel), input)?;
        files.insert(rel, seen);
    }
    tick();
    Ok(Tree {
        key: key.to_owned(),
        files,
    })
}

/// Give files of the tree unpacked at `source` that equal the last tree in this slot their previous
/// times. `list` describes that tree and is consumed: [`remember`] writes the next one.
pub fn restore_times(list: &Path, key: &str, source: &Path) -> Result<Tree> {
    let old: Tree = match fs::read(list) {
        Ok(data) => {
            fs::remove_file(list)?;
            serde_json::from_slice(&data).unwrap_or_default()
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Tree::default(),
        Err(e) => return Err(e.into()),
    };
    let mut new = tree(key, source)?;
    let links = |t: &Tree| {
        t.files
            .iter()
            .filter(|(_, s)| matches!(s.input, Input::Link(_)))
            .map(|(p, s)| (p.clone(), s.input.clone()))
            .collect::<Vec<_>>()
    };
    // Cargo reads the time of what a link points to, so a moved link can hide a change. A build
    // script without rerun-if lines cannot see that a file is gone.
    if old.key != key
        || links(&old) != links(&new)
        || old.files.keys().any(|rel| !new.files.contains_key(rel))
    {
        return Ok(new);
    }
    for (rel, seen) in &mut new.files {
        if let Some(before) = old.files.get(rel)
            && before.input == seen.input
            && let Some(time) = before.time
        {
            let path = source.join(rel);
            set_time(&path, time)?;
            *seen = Seen::new(&path, seen.input.clone())?;
        }
    }
    tick();
    Ok(new)
}

/// Record the tree for the slot's next job, without the times of files this job changed.
pub fn remember(list: &Path, mut tree: Tree, source: &Path) -> Result<()> {
    for (rel, seen) in &mut tree.files {
        if !seen.untouched(&source.join(rel)) {
            seen.time = None;
        }
    }
    crate::publish(list, serde_json::to_string(&tree)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn pool(root: &Path) -> Pool {
        Pool {
            root: root.to_owned(),
            limits: pool::Limits {
                free_disk_gib: 0,
                ..Default::default()
            },
        }
    }
    fn checkout(root: &Path, name: &str) -> Result<Invocation> {
        let workspace = root.join(name);
        fs::create_dir_all(workspace.join("src"))?;
        fs::write(
            workspace.join("Cargo.toml"),
            r#"[package]
name="x"
version="0.1.0"
edition="2024"
[workspace]
"#,
        )?;
        fs::write(
            workspace.join("src/main.rs"),
            r#"fn main(){println!("old");}"#,
        )?;
        Ok(Invocation {
            target: workspace.join("target"),
            workspace,
            subcommand: "build".into(),
            members: Default::default(),
        })
    }
    fn run(c: &Invocation, args: &[&str]) -> Result<String> {
        let mut cmd = Command::new(env!("CARGO"));
        for (key, _) in std::env::vars_os() {
            if key.as_encoded_bytes().starts_with(b"CARGO_")
                || key.as_encoded_bytes().starts_with(b"PASEO_")
            {
                cmd.env_remove(key);
            }
        }
        let out = cmd
            .current_dir(&c.workspace)
            .env("CARGO_TARGET_DIR", &c.target)
            .args(args)
            .args(["-v", "--offline"])
            .output()?;
        let log = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stderr),
            String::from_utf8_lossy(&out.stdout)
        );
        ensure!(out.status.success(), "{log}");
        Ok(log)
    }
    fn binary(c: &Invocation) -> Result<String> {
        crate::output(&mut Command::new(c.target.join("debug/x")))
    }
    async fn share(pool: &Pool, base: &Path, a: &Invocation) -> Result<()> {
        publish(
            pool,
            base,
            &a.workspace,
            &tree("", &a.workspace)?,
            a,
            &About::default(),
        )
        .await
    }
    fn clean(c: &Invocation) -> Result<()> {
        for entry in fs::read_dir(&c.workspace)? {
            assert!(
                !entry?
                    .file_name()
                    .as_encoded_bytes()
                    .starts_with(b".paseo-seed-")
            );
        }
        Ok(())
    }
    fn bytes(dir: &Path) -> Result<BTreeMap<PathBuf, String>> {
        let mut files = BTreeMap::new();
        walk(dir, &mut |p, ty| {
            if ty.is_file() {
                files.insert(p.to_owned(), hash(p)?);
            }
            Ok(true)
        })?;
        Ok(files)
    }

    #[tokio::test]
    async fn fresh_and_changed_with_concurrent_adopters() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let pool = pool(&root);
        let base = namespace(&pool, "x", "rustc", Path::new(""));
        let a = checkout(&root, "a")?;
        let mut b = checkout(&root, "b")?;
        run(&a, &["build"])?;
        share(&pool, &base, &a).await?;
        let before = bytes(&base)?;
        let failed = install(&base, &b, &[], |_, _| anyhow::bail!("unsupported")).await?;
        assert_eq!(failed, Adoption::NoCow);
        assert!(!b.target.exists());
        clean(&b)?;
        let (first, second) = tokio::join!(adopt(&base, &b, &[]), adopt(&base, &b, &[]));
        assert_eq!((first, second), (Adoption::Hit, Adoption::Hit));
        clean(&b)?;
        let log = run(&b, &["build"])?;
        assert!(log.contains("Fresh x "), "{log}");
        let original = b.target.clone();
        let main = b.workspace.join("src/main.rs");
        fs::write(&main, r#"fn main(){println!("new");}"#)?;
        let edited = main.metadata()?.modified()?;
        b.target = root.join("second");
        assert_eq!(adopt(&base, &b, &[]).await, Adoption::Hit);
        assert!(main.metadata()?.modified()? >= edited);
        assert!(run(&b, &["build"])?.contains("Compiling x "));
        assert_eq!(binary(&b)?, "new");
        b.target = original;
        run(&b, &["build"])?;
        assert_eq!(binary(&b)?, "new");
        b.target = root.join("third");
        set_time(&main, SystemTime::UNIX_EPOCH)?;
        assert_eq!(adopt(&base, &b, &[]).await, Adoption::Hit);
        assert!(run(&b, &["build"])?.contains("Compiling x "));
        assert_eq!(binary(&b)?, "new");
        assert_eq!(bytes(&base)?, before);
        let guard = cache::reader(&base.join("lock")).await?;
        assert!(!reclaim(&pool, 7));
        drop(guard);
        assert!(reclaim(&pool, 7));
        assert!(base.join("lock").is_file());
        assert_eq!(adopt(&base, &b, &[]).await, Adoption::Missing);
        let last = builds::recent_events(&pool)
            .pop()
            .expect("an eviction event");
        assert_eq!(last["event"], "snapshot-reclaimed");
        assert_eq!(last["freeGib"], 7);
        Ok(())
    }

    #[tokio::test]
    async fn a_refused_publish_says_why() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let a = checkout(&root, "a")?;
        run(&a, &["build"])?;
        let refused = Pool {
            root: root.clone(),
            limits: pool::Limits {
                free_disk_gib: u64::MAX,
                ..Default::default()
            },
        };
        let base = root.join("namespace");
        share(&refused, &base, &a).await?;
        assert!(!base.join("snapshot").exists());
        let events = builds::recent_events(&refused);
        assert_eq!(events.len(), 1);
        assert_eq!(events[0]["event"], "publish-skipped");
        assert!(events[0]["freeGib"].is_u64());
        Ok(())
    }

    #[tokio::test]
    async fn path_dependent_units() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let mut a = checkout(&root, "a")?;
        a.target = root.join("publisher-target");
        let b = checkout(&root, "b")?;
        for c in [&a, &b] {
            fs::write(
                c.workspace.join("src/main.rs"),
                r#"fn main(){println!("{}",env!("CARGO_MANIFEST_DIR"));}"#,
            )?;
            fs::write(
                c.workspace.join("build.rs"),
                r#"fn main(){println!("cargo:rerun-if-changed=build.rs");println!("cargo:rustc-env=ROOT={}",std::env::current_dir().unwrap().display());}"#,
            )?;
            fs::create_dir(c.workspace.join("tests"))?;
            fs::write(
                c.workspace.join("tests/exe.rs"),
                r#"#[test] fn exe(){
assert!(std::path::Path::new(env!("CARGO_BIN_EXE_x")).starts_with(std::env::current_dir().unwrap()));
}"#,
            )?;
            fs::write(
                c.workspace.join("tests/paths.rs"),
                r#"#[test] fn paths(){
let root=std::env::current_dir().unwrap();
assert_eq!(std::path::Path::new(env!("ROOT")),root);

}"#,
            )?;
        }
        let base = root.join("base");
        run(&a, &["test", "--no-run"])?;
        share(&pool(&root), &base, &a).await?;
        assert_eq!(adopt(&base, &b, &[]).await, Adoption::Hit);
        run(&b, &["test"])?;
        assert_eq!(binary(&b)?, b.workspace.to_string_lossy());
        Ok(())
    }

    #[tokio::test]
    async fn watched_directory() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let a = checkout(&root, "a")?;
        let mut b = checkout(&root, "b")?;
        for c in [&a, &b] {
            fs::create_dir(c.workspace.join("watched"))?;
            fs::write(c.workspace.join("watched/one"), "1")?;
            fs::write(
                c.workspace.join("src/main.rs"),
                r#"fn main(){println!("{}",env!("COUNT"));}"#,
            )?;
            fs::write(
                c.workspace.join("build.rs"),
                r#"fn main(){println!("cargo:rerun-if-changed=watched");println!("cargo:rustc-env=COUNT={}",std::fs::read_dir("watched").unwrap().count());}"#,
            )?;
        }
        let base = root.join("base");
        run(&a, &["build"])?;
        share(&pool(&root), &base, &a).await?;
        let watched = b.workspace.join("watched");
        fs::write(watched.join("two"), "2")?;
        for count in ["2", "0"] {
            set_time(&watched, SystemTime::UNIX_EPOCH)?;
            b.target = root.join(count);
            assert_eq!(adopt(&base, &b, &[]).await, Adoption::Hit);
            run(&b, &["build"])?;
            assert_eq!(binary(&b)?, count);
            if count == "2" {
                fs::remove_file(watched.join("one"))?;
                fs::remove_file(watched.join("two"))?;
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn unknown_layout() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let a = checkout(root, "a")?;
        fs::create_dir(&a.target)?;
        let base = root.join("base");
        assert!(share(&pool(root), &base, &a).await.is_err());
        assert!(!base.exists());
        Ok(())
    }

    #[test]
    fn nested_workspace_and_links() -> Result<()> {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        fs::create_dir(root.join(".jj"))?;
        let workspace = root.join("nested/rust");
        fs::create_dir_all(&workspace)?;
        let external = root.join("outside");
        let link = workspace.join("link");
        fs::write(&external, "outside")?;
        symlink(&external, &link)?;
        let shared = root.join("shared");
        fs::write(&shared, "changed")?;
        let t = SystemTime::now();
        let old = external.metadata()?.modified()?;
        let record = Record::from([("shared".into(), Input::File("old".into()))]);
        reconcile(&workspace, record, t)?;
        assert!(link.symlink_metadata()?.modified()? > t);
        assert!(shared.metadata()?.modified()? > t);
        assert_eq!(external.metadata()?.modified()?, old);
        Ok(())
    }

    #[test]
    fn last_tree_only() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let list = root.join("list");
        let src = root.join("src");
        fs::create_dir(&src)?;
        let changed = src.join("changed");
        let same = src.join("same");
        fs::write(&list, "broken")?;
        for (i, value) in ["a", "b", "a"].iter().enumerate() {
            let t = SystemTime::UNIX_EPOCH + Duration::from_nanos(123456789 + i as u64);
            for (path, data) in [(&changed, *value), (&same, "constant")] {
                fs::write(path, data)?;
                set_time(path, t)?;
            }
            let tree = restore_times(&list, "key", &src)?;
            remember(&list, tree, &src)?;
            assert_eq!(changed.metadata()?.modified()?, t);
            assert_eq!(
                same.metadata()?.modified()?,
                SystemTime::UNIX_EPOCH + Duration::from_nanos(123456789)
            );
        }
        Ok(())
    }

    /// Publish from `a`, adopt into `b`, build it and return what it prints.
    async fn relocated(root: &Path, a: &Invocation, b: &Invocation) -> Result<(Adoption, String)> {
        let base = root.join("base");
        run(a, &["build"])?;
        share(&pool(root), &base, a).await?;
        let outcome = adopt(&base, b, &[]).await;
        run(b, &["build"])?;
        Ok((outcome, binary(b)?))
    }

    #[tokio::test]
    async fn unrecorded_inputs_are_not_shared() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let (a, b) = (checkout(&root, "a")?, checkout(&root, "b")?);
        for (c, value) in [(&a, "old"), (&b, "new")] {
            let dir = c.workspace.join("node_modules");
            fs::create_dir(&dir)?;
            fs::write(dir.join("value"), value)?;
            set_time(&dir.join("value"), SystemTime::UNIX_EPOCH)?;
            fs::write(
                c.workspace.join("src/main.rs"),
                r#"fn main(){print!("{}",include_str!("../node_modules/value"));}"#,
            )?;
        }
        assert_eq!(
            relocated(&root, &a, &b).await?,
            (Adoption::Hit, "new".into())
        );
        Ok(())
    }

    #[tokio::test]
    async fn moved_links_build_cold() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let (a, b) = (checkout(&root, "a")?, checkout(&root, "b")?);
        for (c, value) in [(&a, "old"), (&b, "new")] {
            for name in ["old", "new"] {
                fs::write(c.workspace.join(name), name)?;
                set_time(&c.workspace.join(name), SystemTime::UNIX_EPOCH)?;
            }
            std::os::unix::fs::symlink(value, c.workspace.join("link"))?;
            fs::write(
                c.workspace.join("src/main.rs"),
                r#"fn main(){print!("{}",include_str!("../link"));}"#,
            )?;
        }
        assert_eq!(
            relocated(&root, &a, &b).await?,
            (Adoption::Failed, "new".into())
        );
        clean(&b)
    }

    #[tokio::test]
    async fn out_dir_names_the_adopting_target() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let (a, b) = (checkout(&root, "a")?, checkout(&root, "b")?);
        for c in [&a, &b] {
            fs::write(
                c.workspace.join("build.rs"),
                r#"fn main(){println!("cargo:rerun-if-changed=build.rs");}"#,
            )?;
            fs::write(
                c.workspace.join("src/main.rs"),
                r#"fn main(){print!("{}",env!("OUT_DIR"));}"#,
            )?;
        }
        let (outcome, out) = relocated(&root, &a, &b).await?;
        assert_eq!(outcome, Adoption::Hit);
        assert!(Path::new(&out).starts_with(&b.target), "{out}");
        Ok(())
    }

    #[tokio::test]
    async fn a_build_that_edits_its_sources_is_not_published() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let a = checkout(&root, "a")?;
        let before = tree("", &a.workspace)?;
        run(&a, &["build"])?;
        fs::write(a.workspace.join("generated"), "")?;
        let base = root.join("base");
        publish(
            &pool(&root),
            &base,
            &a.workspace,
            &before,
            &a,
            &About::default(),
        )
        .await?;
        run(&a, &["build"])?;
        fs::write(a.workspace.join("src/main.rs"), "fn main(){}")?;
        let other = root.join("other");
        assert!(
            publish(
                &pool(&root),
                &other,
                &a.workspace,
                &before,
                &a,
                &About::default()
            )
            .await
            .is_err()
        );
        assert!(!other.exists());
        Ok(())
    }

    #[test]
    fn slot_times_do_not_outlive_an_edit_or_another_workspace() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let (list, src) = (tmp.path().join("list"), tmp.path().join("src"));
        fs::create_dir(&src)?;
        let file = src.join("file");
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1);
        fs::write(&file, "a")?;
        set_time(&file, old)?;
        // The job edits the file, builds that, and fails.
        let tree = restore_times(&list, "one", &src)?;
        fs::write(&file, "b")?;
        remember(&list, tree, &src)?;
        fs::write(&file, "a")?;
        let tree = restore_times(&list, "one", &src)?;
        assert!(file.metadata()?.modified()? > old);
        // It moves the file away, builds another one, and moves it back.
        remember(&list, tree, &src)?;
        set_time(&file, old)?;
        let tree = super::tree("one", &src)?;
        fs::rename(&file, src.join("saved"))?;
        fs::rename(src.join("saved"), &file)?;
        remember(&list, tree, &src)?;
        fs::write(&file, "a")?;
        let tree = restore_times(&list, "one", &src)?;
        assert!(file.metadata()?.modified()? > old);
        remember(&list, tree, &src)?;
        fs::write(&file, "a")?;
        let fresh = file.metadata()?.modified()?;
        restore_times(&list, "two", &src)?;
        assert_eq!(file.metadata()?.modified()?, fresh);
        Ok(())
    }

    #[test]
    fn only_our_own_leftovers_are_removed() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        // Above any real pid.
        let user = tmp.path().join(".paseo-seed-99999999-backup");
        let ours = tmp.path().join(".paseo-seed-99999999-abc");
        for dir in [&user, &ours] {
            fs::create_dir(dir)?;
        }
        fs::write(ours.join(".gitignore"), MARKER)?;
        reap(tmp.path())?;
        assert!(user.exists() && !ours.exists());
        Ok(())
    }

    #[test]
    fn workspaces_in_one_repository_do_not_share() {
        let pool = pool(Path::new("/pool"));
        let base = |dir| namespace(&pool, "x", "rustc", Path::new(dir));
        assert_ne!(base("one"), base("two"));
    }

    #[tokio::test]
    async fn generated_code_never_names_the_publisher() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        // The path is printed beside an included file, then from inside one.
        for (i, (script, main)) in [
            (
                r#"std::fs::write(format!("{out}/gen"), "1")"#,
                r#"fn main(){let _=include_str!(concat!(env!("OUT_DIR"),"/gen"));print!("{}",env!("OUT_DIR"));}"#,
            ),
            (
                r#"std::fs::write(format!("{out}/gen"), &out)"#,
                r#"fn main(){print!("{}",include_str!(concat!(env!("OUT_DIR"),"/gen")));}"#,
            ),
            (
                r#"std::fs::write(format!("{out}/gen"), "file!()")"#,
                r#"fn main(){print!("{}",include!(concat!(env!("OUT_DIR"),"/gen")));}"#,
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let root = root.join(i.to_string());
            let (a, b) = (checkout(&root, "a")?, checkout(&root, "b")?);
            for c in [&a, &b] {
                fs::write(
                    c.workspace.join("build.rs"),
                    format!(
                        r#"fn main(){{println!("cargo:rerun-if-changed=build.rs");let out=std::env::var("OUT_DIR").unwrap();{script}.unwrap();}}"#
                    ),
                )?;
                fs::write(c.workspace.join("src/main.rs"), main)?;
            }
            let (outcome, out) = relocated(&root, &a, &b).await?;
            assert_eq!(outcome, Adoption::Hit);
            assert!(Path::new(&out).starts_with(&b.target), "{out}");
        }
        Ok(())
    }

    #[test]
    fn only_included_out_dir_files_are_portable() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("lib.rs");
        for (text, portable) in [
            (r#"include!(concat!(env!("OUT_DIR"), "/a.rs"));"#, true),
            (
                r#"include!( ::core::concat!( ::core::env!("OUT_DIR"), "/a.rs"));"#,
                true,
            ),
            (r#"const D: &str = env!("OUT_DIR");"#, false),
            ("other::include_generated!();", false),
        ] {
            fs::write(&file, text)?;
            assert_eq!(
                only_includes_out_dir(std::slice::from_ref(&file)),
                portable,
                "{text}"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn a_deleted_input_reruns_an_undeclared_build_script() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path().canonicalize()?;
        let (a, b) = (checkout(&root, "a")?, checkout(&root, "b")?);
        for c in [&a, &b] {
            fs::write(
                c.workspace.join("build.rs"),
                r#"fn main(){println!("cargo:rustc-env=SEEN={}",std::path::Path::new("extra").exists());}"#,
            )?;
            fs::write(
                c.workspace.join("src/main.rs"),
                r#"fn main(){print!("{}",env!("SEEN"));}"#,
            )?;
        }
        fs::write(a.workspace.join("extra"), "")?;
        assert_eq!(
            relocated(&root, &a, &b).await?,
            (Adoption::Hit, "false".into())
        );
        // The same deletion in a slot restores nothing.
        let (list, src) = (root.join("list"), root.join("src"));
        fs::create_dir(&src)?;
        for name in ["kept", "gone"] {
            fs::write(src.join(name), "")?;
        }
        remember(&list, restore_times(&list, "k", &src)?, &src)?;
        fs::remove_file(src.join("gone"))?;
        fs::write(src.join("kept"), "")?;
        let fresh = src.join("kept").metadata()?.modified()?;
        restore_times(&list, "k", &src)?;
        assert_eq!(src.join("kept").metadata()?.modified()?, fresh);
        Ok(())
    }
}
