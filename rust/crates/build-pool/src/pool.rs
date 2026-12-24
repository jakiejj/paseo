//! The lease lives in the invoking process. An upgrade cannot drop its locks.
use anyhow::{Context, Result, ensure};
use rustix::process::{Pid, test_kill_process_group};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    pub slots: usize,
    pub heavy: usize,
    pub free_disk_gib: u64,
    pub free_memory_mib: u64,
    pub generations: usize,
}
impl Default for Limits {
    fn default() -> Self {
        LimitsFile::default().resolve(host_capacity())
    }
}

/// `limits.json` as written. Omitted fields fall back to the host's capacity.
#[derive(Deserialize, Default)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct LimitsFile {
    slots: Option<usize>,
    heavy: Option<usize>,
    free_disk_gib: Option<u64>,
    free_memory_mib: Option<u64>,
    generations: Option<usize>,
}
impl LimitsFile {
    // Fill an omitted count from the one that is set so a partial file stays valid.
    fn resolve(self, (heavy, slots): (usize, usize)) -> Limits {
        let (heavy, slots) = match (self.heavy, self.slots) {
            (Some(h), Some(s)) => (h, s),
            (Some(h), None) => (h, slots.max(h)),
            (None, Some(s)) => (heavy.min(s), s),
            (None, None) => (heavy, slots),
        };
        Limits {
            slots,
            heavy,
            free_disk_gib: self.free_disk_gib.unwrap_or(20),
            free_memory_mib: self.free_memory_mib.unwrap_or(4096),
            generations: self.generations.unwrap_or(2),
        }
    }
}

/// Heavy permits and slots for a host. A heavy job runs about two compiler
/// threads (`CARGO_BUILD_JOBS=2`) and can need several GiB, so allow one per
/// three CPUs and per 12 GiB of memory. Each heavy job gets a spare slot for
/// light work.
fn sized(cpus: usize, total_mib: Option<u64>) -> (usize, usize) {
    let by_memory = total_mib.map_or(usize::MAX, |m| (m / (12 * 1024)) as usize);
    let heavy = (cpus / 3).min(by_memory).clamp(1, 16);
    (heavy, (heavy * 2).clamp(2, 32))
}

fn host_capacity() -> (usize, usize) {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    sized(cpus, total_memory_mib())
}

fn total_memory_mib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string("/proc/meminfo")
            .ok()?
            .lines()
            .find(|l| l.starts_with("MemTotal:"))?
            .split_whitespace()
            .nth(1)?
            .parse::<u64>()
            .ok()
            .map(|kib| kib / 1024)
    }
    #[cfg(target_os = "macos")]
    {
        let out = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "hw.memsize"])
            .output()
            .ok()?;
        std::str::from_utf8(&out.stdout)
            .ok()?
            .trim()
            .parse::<u64>()
            .ok()
            .map(|bytes| bytes / 1048576)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

pub struct Pool {
    pub root: PathBuf,
    pub limits: Limits,
}
pub struct Lease {
    pub path: PathBuf,
    pub nonce: String,
    _lock: File,
}
pub fn lock(path: &Path) -> Result<Option<File>> {
    let f = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)?;
    match f.try_lock() {
        Ok(()) => Ok(Some(f)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(e)) => Err(e.into()),
    }
}
pub fn stamp() -> u128 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

fn memory_mib() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        fs::read_to_string("/proc/meminfo")
            .ok()?
            .lines()
            .find(|l| l.starts_with("MemAvailable:"))?
            .split_whitespace()
            .nth(1)?
            .parse::<u64>()
            .ok()
            .map(|x| x / 1024)
    }
    #[cfg(target_os = "macos")]
    {
        let info = std::process::Command::new("/usr/bin/vm_stat")
            .output()
            .ok()?;
        let s = std::str::from_utf8(&info.stdout).ok()?;
        let pagesize = s
            .lines()
            .next()?
            .split_whitespace()
            .find_map(|w| w.parse::<u64>().ok())?;
        let pages: u64 = s
            .lines()
            .filter(|l| {
                l.starts_with("Pages free:")
                    || l.starts_with("Pages inactive:")
                    || l.starts_with("Pages speculative:")
            })
            .filter_map(|l| {
                l.split_whitespace()
                    .last()?
                    .trim_end_matches('.')
                    .parse::<u64>()
                    .ok()
            })
            .sum();
        Some(pages * pagesize / 1048576)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

pub fn active(path: &Path) -> Result<bool> {
    let text = match fs::read_to_string(path.join("pgid")) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        other => other?,
    };
    let id = text.trim().parse::<i32>()?;
    ensure!(id > 1, "invalid build group");
    let pid = Pid::from_raw(id).context("invalid pid")?;
    Ok(!matches!(
        test_kill_process_group(pid),
        Err(rustix::io::Errno::SRCH)
    ))
}

impl Pool {
    pub fn open() -> Result<Self> {
        let home = dirs::home_dir().context("no home directory")?;
        let root = std::env::var_os("PASEO_BUILD_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".paseo-rs/build-pool"));
        ensure!(root.is_absolute(), "use an absolute PASEO_BUILD_HOME");
        for dir in ["queue", "jobs", "cache", "results"] {
            fs::create_dir_all(root.join(dir))?;
        }
        let file: LimitsFile = match fs::read(root.join("limits.json")) {
            Ok(s) => serde_json::from_slice(&s)?,
            Err(e) if e.kind() == ErrorKind::NotFound => LimitsFile::default(),
            Err(e) => return Err(e.into()),
        };
        let limits = file.resolve(host_capacity());
        ensure!(
            (1..=32).contains(&limits.slots)
                && (1..=limits.slots).contains(&limits.heavy)
                && limits.generations > 0,
            "invalid pool limits"
        );
        Ok(Self {
            root: root.canonicalize()?,
            limits,
        })
    }
    fn capacity(&self) -> Result<(u64, Option<u64>)> {
        let v = rustix::fs::statvfs(&self.root)?;
        Ok((v.f_bavail.saturating_mul(v.f_frsize) >> 30, memory_mib()))
    }
    pub fn status(&self) -> Result<()> {
        let mut busy = Vec::new();
        for (kind, n) in [("slot", self.limits.slots), ("heavy", self.limits.heavy)] {
            for i in 0..n {
                let name = format!("{kind}-{i}");
                let p = self.root.join(&name);
                if p.exists() && (lock(&p.join("lock"))?.is_none() || active(&p)?) {
                    busy.push(name);
                }
            }
        }
        let (disk, memory) = self.capacity()?;
        println!(
            "{}",
            serde_json::json!({"root":self.root,"limits":self.limits,"busy":busy,"availableMiB":memory,"availableGiB":disk,"waiting":self.waiters()?.len(),"cargo24h":crate::builds::summary(self),"snapshots":crate::seed::list(self),"snapshotEvents":crate::builds::recent_events(self)})
        );
        Ok(())
    }
    fn waiters(&self) -> Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for e in fs::read_dir(self.root.join("queue"))? {
            let p = e?.path();
            if !p.is_file() {
                continue;
            }
            if let Ok(f) = File::open(&p) {
                if f.try_lock().is_ok() {
                    let _ = fs::remove_file(&p);
                } else {
                    out.push(p)
                }
            }
        }
        out.sort();
        Ok(out)
    }
    fn try_lease(&self, kind: &str, n: usize) -> Result<Option<Lease>> {
        for i in 0..n {
            let path = self.root.join(format!("{kind}-{i}"));
            fs::create_dir_all(&path)?;
            if let Some(file) = lock(&path.join("lock"))? {
                // A previously killed supervisor can leave a live process group.
                if active(&path)? {
                    continue;
                }
                let nonce = format!("{}-{}", std::process::id(), stamp());
                fs::write(path.join("owner"), &nonce)?;
                return Ok(Some(Lease {
                    path,
                    nonce,
                    _lock: file,
                }));
            }
        }
        Ok(None)
    }
    pub async fn acquire(&self, slot: bool, heavy: bool) -> Result<Vec<Lease>> {
        let kind = if heavy { "heavy" } else { "light" };
        let lane = priority_lane()?;
        let ticket = tempfile::NamedTempFile::new_in(&self.root)?;
        ticket.as_file().lock()?;
        let path = self.root.join("queue").join(format!(
            "{lane}{:030}-{kind}-{}",
            stamp(),
            std::process::id()
        ));
        let _ticket = ticket.persist_noclobber(&path)?;
        let _remove = Ticket(path.clone());
        // TEMP(build-metrics): remove after 2027-01-06
        crate::metrics::queued(self);
        let mut reason = String::new();
        loop {
            let (mut disk, memory) = self.capacity()?;
            // Snapshots only save time, so they go before a build has to wait.
            if disk < self.limits.free_disk_gib && crate::seed::reclaim(self, disk) {
                disk = self.capacity()?.0;
            }
            let why = if disk < self.limits.free_disk_gib {
                "disk floor"
            } else if heavy && memory.is_some_and(|m| m < self.limits.free_memory_mib) {
                "memory floor"
            } else if self.waiters()?.iter().any(|p| {
                p < &path
                    && p.file_name()
                        .is_some_and(|f| f.to_string_lossy().split('-').any(|s| s == kind))
            }) {
                "queued"
            } else {
                let mut leases = Vec::new();
                if heavy && let Some(l) = self.try_lease("heavy", self.limits.heavy)? {
                    leases.push(l)
                }
                if !heavy || !leases.is_empty() {
                    if !slot {
                        // TEMP(build-metrics): remove after 2027-01-06
                        crate::metrics::admitted(self);
                        return Ok(leases);
                    }
                    if let Some(l) = self.try_lease("slot", self.limits.slots)? {
                        leases.push(l);
                        // TEMP(build-metrics): remove after 2027-01-06
                        crate::metrics::admitted(self);
                        return Ok(leases);
                    }
                    // TEMP(build-metrics): remove after 2027-01-06
                    crate::metrics::blocked("slot");
                } else {
                    // TEMP(build-metrics): remove after 2027-01-06
                    crate::metrics::blocked("heavy");
                }
                "busy"
            };
            // TEMP(build-metrics): remove after 2027-01-06
            if why != "busy" {
                crate::metrics::blocked(why);
            }
            if reason != why {
                eprintln!("build pool: waiting ({why}, {disk} GiB free, {memory:?} MiB available)");
                reason = why.to_owned();
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    }
}
/// Queue tickets are `{lane}{stamp:030}-{kind}-{pid}` and waiters yield to
/// any ticket of their kind that sorts first. Normal tickets have an empty
/// lane, the format older binaries write. Deploy tickets start with `0-`,
/// which sorts before every all-digit stamp, so normal waiters of either
/// binary yield to them while deploys keep arrival order among themselves.
/// Nothing preempts a held permit.
fn priority_lane() -> Result<&'static str> {
    match std::env::var("PASEO_BUILD_PRIORITY").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("" | "normal") => Ok(""),
        Ok("deploy") => Ok("0-"),
        _ => anyhow::bail!("PASEO_BUILD_PRIORITY must be deploy or normal"),
    }
}
struct Ticket(PathBuf);
impl Drop for Ticket {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}
pub async fn lock_wait(path: &Path) -> Result<File> {
    let mut waiting = false;
    loop {
        if let Some(file) = lock(path)? {
            return Ok(file);
        }
        if !waiting {
            eprintln!("build pool: waiting for {}", path.display());
            waiting = true;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_capacity_scales_with_the_host() {
        assert_eq!(sized(12, Some(64 * 1024)), (4, 8));
        assert_eq!(sized(8, Some(16 * 1024)), (1, 2));
        assert_eq!(sized(2, None), (1, 2));
        assert_eq!(sized(128, Some(1 << 30)), (16, 32));
    }

    #[test]
    fn partial_limits_file_stays_consistent_with_host_defaults() -> Result<()> {
        let host = (4, 8);
        let only_slots: LimitsFile = serde_json::from_str(r#"{"slots":2}"#)?;
        let l = only_slots.resolve(host);
        assert_eq!((l.slots, l.heavy), (2, 2));
        let only_heavy: LimitsFile = serde_json::from_str(r#"{"heavy":12}"#)?;
        let l = only_heavy.resolve(host);
        assert_eq!((l.slots, l.heavy), (12, 12));
        let explicit: LimitsFile = serde_json::from_str(r#"{"slots":2,"heavy":1}"#)?;
        let l = explicit.resolve(host);
        assert_eq!((l.slots, l.heavy, l.generations), (2, 1, 2));
        assert!(serde_json::from_str::<LimitsFile>(r#"{"heavvy":1}"#).is_err());
        Ok(())
    }
}
