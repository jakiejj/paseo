//! The lease lives in the invoking process. An upgrade cannot drop its locks.
use anyhow::{Context, Result, ensure};
use rustix::process::{Pid, test_kill_process, test_kill_process_group};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs::{self, File},
    io::ErrorKind,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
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
pub enum Slot {
    None,
    Any,
    PreferTarget,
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
        for dir in ["queue", "jobs", "cache", "results", "turns"] {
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
    fn try_lease(
        &self,
        kind: &str,
        candidates: impl IntoIterator<Item = usize>,
        project: &str,
        checkout: &str,
    ) -> Result<Option<Lease>> {
        for i in candidates {
            let path = self.root.join(format!("{kind}-{i}"));
            fs::create_dir_all(&path)?;
            if let Some(file) = lock(&path.join("lock"))? {
                // A previously killed supervisor can leave a live process group.
                if active(&path)? {
                    continue;
                }
                let nonce = format!("{}-{}", std::process::id(), stamp());
                fs::write(path.join("owner"), &nonce)?;
                // Names its owner, so a lease an older binary takes next is not counted here.
                fs::write(path.join("project"), format!("{nonce} {project}"))?;
                fs::write(path.join("checkout"), format!("{nonce} {checkout}"))?;
                return Ok(Some(Lease {
                    path,
                    nonce,
                    _lock: file,
                }));
            }
        }
        Ok(None)
    }
    /// The nonce a permit's last owner left, and its pid while that process lives. Reads files
    /// and never probes the locks: even taking a free permit for a moment changes admission.
    fn owner(&self, permit: &Path) -> Option<(String, Option<i32>)> {
        let nonce = fs::read_to_string(permit.join("owner")).ok()?;
        let pid = nonce
            .split_once('-')
            .and_then(|(pid, _)| pid.parse::<i32>().ok())
            .filter(|&pid| pid > 1)
            .filter(|&pid| Pid::from_raw(pid).is_some_and(|p| test_kill_process(p).is_ok()));
        Some((nonce, pid))
    }
    /// Whether another live process was the last to take each permit. It may have released one
    /// since, so this can be wrong for as long as that process lives.
    fn all_taken(&self, kind: &str, n: usize) -> bool {
        (0..n).all(|i| {
            let owner = self.owner(&self.root.join(format!("{kind}-{i}")));
            owner
                .and_then(|(_, pid)| pid)
                .is_some_and(|pid| pid.unsigned_abs() != std::process::id())
        })
    }
    /// Running jobs per `project` or `checkout`, the record's file name.
    fn running(&self, kind: &str, n: usize, by: &str) -> HashMap<String, usize> {
        let mut out = HashMap::new();
        for i in 0..n {
            let path = self.root.join(format!("{kind}-{i}"));
            let Some((owner, pid)) = self.owner(&path) else {
                continue;
            };
            let Ok(record) = fs::read_to_string(path.join(by)) else {
                continue;
            };
            // Both files survive the release, so the owner must also be alive.
            if let Some((nonce, name)) = record.split_once(' ')
                && nonce == owner
                && pid.is_some()
            {
                *out.entry(name.to_owned()).or_default() += 1;
            }
        }
        out
    }
    /// The permits a job of this kind waits for first.
    fn permits(&self, kind: &str) -> (&'static str, usize) {
        if kind == "heavy" {
            ("heavy", self.limits.heavy)
        } else {
            ("slot", self.limits.slots)
        }
    }
    /// Whether another waiter of this kind goes before `own`.
    fn yields(&self, own: &Path, kind: &str) -> Result<bool> {
        let tickets: Vec<_> = self
            .waiters()?
            .into_iter()
            .filter_map(|p| {
                let name = p.file_name()?.to_str()?.to_owned();
                if !name.split('-').any(|s| s == kind) {
                    return None;
                }
                let project = fs::read_to_string(&p).unwrap_or_default();
                Some((name, project))
            })
            .collect();
        let (lease, n) = self.permits(kind);
        let served = tickets
            .iter()
            .filter_map(|(name, _)| checkout(name))
            .map(|c| (c.to_owned(), self.last_turn(kind, c)))
            .collect();
        let usage = Usage {
            projects: self.running(lease, n, "project"),
            checkouts: self.running(lease, n, "checkout"),
            served,
        };
        let own = own.file_name().and_then(|n| n.to_str());
        Ok(next(&tickets, &usage).is_some_and(|name| Some(name) != own))
    }
    /// When a job of this checkout was last admitted, or 0.
    fn last_turn(&self, kind: &str, checkout: &str) -> u128 {
        fs::read_to_string(self.root.join("turns").join(format!("{kind}-{checkout}")))
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or_default()
    }
    /// Only orders waiters, so a failure never stops the job.
    fn record_turn(&self, kind: &str, checkout: &str) {
        let dir = self.root.join("turns");
        let path = dir.join(format!("{kind}-{checkout}"));
        if let Err(e) = crate::publish(&path, stamp().to_string()) {
            eprintln!("build pool: recording turn: {e:#}");
        }
        for old in fs::read_dir(dir).into_iter().flatten().flatten() {
            let expired = old
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| t.elapsed().is_ok_and(|age| age > TURN_MEMORY));
            if expired {
                let _ = fs::remove_file(old.path());
            }
        }
    }
    /// `project` is any stable name; an empty one stands for no project. `checkout` is the
    /// root of the caller's working copy, if it has one.
    pub async fn acquire(
        &self,
        slot: Slot,
        heavy: bool,
        project: &str,
        checkout: Option<&Path>,
    ) -> Result<Vec<Lease>> {
        let project = if project.is_empty() { "none" } else { project };
        let kind = if heavy { "heavy" } else { "light" };
        let lane = priority_lane()?;
        let checkout = checkout.unwrap_or(Path::new("")).as_os_str();
        let checkout = &crate::digest([checkout.as_encoded_bytes()])[..16];
        let ticket = tempfile::NamedTempFile::new_in(&self.root)?;
        ticket.as_file().lock()?;
        // Before the ticket is visible, so nobody takes it for an older binary's.
        fs::write(ticket.path(), project)?;
        let path = self.root.join("queue").join(format!(
            "{lane}{:030}-{kind}-{}-{checkout}",
            stamp(),
            std::process::id()
        ));
        let _ticket = ticket.persist_noclobber(&path)?;
        let _remove = Ticket(path.clone());
        // TEMP(build-metrics): remove after 2027-01-06
        crate::metrics::queued(self);
        let mut reason = String::new();
        let (permit, permits) = self.permits(kind);
        let mut looked: Option<Instant> = None;
        loop {
            // Looking opens every ticket, so waiters that all look at every poll cost the square
            // of the queue: 40 of them used half a CPU on a Mac.
            if looked.is_some_and(|at| at.elapsed() < LOOK_ANYWAY)
                && self.all_taken(permit, permits)
            {
                tokio::time::sleep(POLL).await;
                continue;
            }
            looked = Some(Instant::now());
            // The turn first: measuring memory starts a process on macOS.
            let capacity = if self.yields(&path, kind)? {
                None
            } else {
                let (mut disk, memory) = self.capacity()?;
                // Snapshots only save time, so they go before a build has to wait.
                if disk < self.limits.free_disk_gib && crate::seed::reclaim(self, disk) {
                    disk = self.capacity()?.0;
                }
                Some((disk, memory))
            };
            let why = match capacity {
                None => "queued",
                Some((disk, _)) if disk < self.limits.free_disk_gib => "disk floor",
                Some((_, Some(memory))) if heavy && memory < self.limits.free_memory_mib => {
                    "memory floor"
                }
                Some(_) => {
                    let mut leases = Vec::new();
                    if heavy
                        && let Some(l) =
                            self.try_lease("heavy", 0..self.limits.heavy, project, checkout)?
                    {
                        leases.push(l)
                    }
                    if !heavy || !leases.is_empty() {
                        if matches!(slot, Slot::None) {
                            self.record_turn(kind, checkout);
                            // TEMP(build-metrics): remove after 2027-01-06
                            crate::metrics::admitted(self);
                            return Ok(leases);
                        }
                        // Only reorder candidates. A locked or still active target
                        // must never make a job wait when another slot is free.
                        let mut slots: Vec<_> = (0..self.limits.slots).collect();
                        if matches!(slot, Slot::PreferTarget) {
                            slots.sort_by_cached_key(|i| {
                                !self
                                    .root
                                    .join(format!("slot-{i}/targets"))
                                    .join(project)
                                    .is_dir()
                            });
                        }
                        if let Some(l) = self.try_lease("slot", slots, project, checkout)? {
                            leases.push(l);
                            self.record_turn(kind, checkout);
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
                }
            };
            // TEMP(build-metrics): remove after 2027-01-06
            if why != "busy" {
                crate::metrics::blocked(why);
            }
            if reason != why {
                match capacity {
                    Some((disk, memory)) => eprintln!(
                        "build pool: waiting ({why}, {disk} GiB free, {memory:?} MiB available)"
                    ),
                    None => eprintln!("build pool: waiting ({why})"),
                }
                reason = why.to_owned();
            }
            tokio::time::sleep(POLL).await;
        }
    }
}
/// What `next` compares besides arrival.
#[derive(Default)]
struct Usage {
    projects: HashMap<String, usize>,
    checkouts: HashMap<String, usize>,
    /// When each checkout last got a permit.
    served: HashMap<String, u128>,
}

/// The ticket that goes next, from `(file name, project)` pairs of one kind.
/// Deploys go first, in arrival order. Then the project with the fewest running
/// jobs, and the earliest arrival when projects tie. Inside that project the
/// checkout with the fewest running jobs goes, then the one served longest ago:
/// with more checkouts than permits, the first few would otherwise win every tie.
///
/// Waiters under two rules could each yield to another forever, so everyone
/// uses the oldest rule in the queue. A ticket without a project comes from a
/// binary that keeps arrival order, one without a checkout from a binary that
/// shares permits between projects only.
fn next<'a>(tickets: &'a [(String, String)], usage: &Usage) -> Option<&'a str> {
    let arrival = tickets.iter().any(|(_, project)| project.is_empty());
    let deploy = |name: &str| name.starts_with(DEPLOY_LANE);
    let (name, project) = tickets.iter().min_by_key(|(name, project)| {
        let share = if arrival || deploy(name) {
            0
        } else {
            usage.projects.get(project).copied().unwrap_or_default()
        };
        (!deploy(name), share, name)
    })?;
    if arrival || deploy(name) || tickets.iter().any(|(name, _)| checkout(name).is_none()) {
        return Some(name);
    }
    tickets
        .iter()
        .filter(|(_, p)| p == project)
        .min_by_key(|(name, _)| {
            let own = checkout(name).unwrap_or_default();
            let running = usage.checkouts.get(own).copied().unwrap_or_default();
            let served = usage.served.get(own).copied().unwrap_or_default();
            (running, served, name)
        })
        .map(|(name, _)| name.as_str())
}

/// The checkout in a ticket's name. It is not in the file, which older binaries
/// read whole as the project.
fn checkout(ticket: &str) -> Option<&str> {
    let ticket = ticket.strip_prefix(DEPLOY_LANE).unwrap_or(ticket);
    ticket.split('-').nth(3)
}

/// How often a waiter checks for a free permit.
const POLL: Duration = Duration::from_millis(400);

/// How long a waiter trusts `all_taken`, which misses a permit whose owner lives on.
const LOOK_ANYWAY: Duration = Duration::from_secs(2);

/// How long a checkout's last turn counts. Longer than any wait.
const TURN_MEMORY: Duration = Duration::from_secs(24 * 60 * 60);

const DEPLOY_LANE: &str = "0-";

/// Queue tickets are `{lane}{stamp:030}-{kind}-{pid}-{checkout}` and hold the project's
/// key; [`next`] picks among them. Normal tickets have an empty lane, the
/// format older binaries write. Deploy tickets start with `0-`, which sorts
/// before every all-digit stamp, so waiters of an older binary yield to them
/// too. Nothing preempts a held permit.
fn priority_lane() -> Result<&'static str> {
    match std::env::var("PASEO_BUILD_PRIORITY").as_deref() {
        Err(std::env::VarError::NotPresent) | Ok("" | "normal") => Ok(""),
        Ok("deploy") => Ok(DEPLOY_LANE),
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
    fn projects_take_turns_after_deploys() {
        let t = |name: &str, project: &str| (name.to_owned(), project.to_owned());
        let running = Usage {
            projects: HashMap::from([("a".to_owned(), 2), ("b".to_owned(), 1)]),
            ..Usage::default()
        };
        let mut tickets = vec![t("01-heavy-1", "a"), t("02-heavy-2", "a")];
        // One project alone may use everything, in arrival order.
        assert_eq!(next(&tickets, &running), Some("01-heavy-1"));
        tickets.push(t("03-heavy-3", "b"));
        assert_eq!(next(&tickets, &running), Some("03-heavy-3"));
        // A project that runs nothing passes both. Ties go to the earliest.
        tickets.push(t("04-heavy-4", "c"));
        tickets.push(t("05-heavy-5", "d"));
        assert_eq!(next(&tickets, &running), Some("04-heavy-4"));
        tickets.push(t("0-07-heavy-7", "a"));
        tickets.push(t("0-06-heavy-6", "a"));
        assert_eq!(next(&tickets, &running), Some("0-06-heavy-6"));
        assert_eq!(next(&[], &running), None);
    }

    #[test]
    fn checkouts_take_turns_inside_the_project_that_goes_next() {
        let t = |name: &str, project: &str| (name.to_owned(), project.to_owned());
        let usage = Usage {
            projects: HashMap::from([("p".to_owned(), 1), ("q".to_owned(), 1)]),
            checkouts: HashMap::from([("a".to_owned(), 1)]),
            served: HashMap::from([
                ("a".to_owned(), 5),
                ("b".to_owned(), 9),
                ("c".to_owned(), 7),
            ]),
        };
        let mut tickets = vec![
            t("01-heavy-1-a", "p"),
            t("02-heavy-2-b", "p"),
            t("03-heavy-3-c", "p"),
            t("04-heavy-4-d", "q"),
        ];
        // Not a, which runs a job, nor b, which had a turn after c. Project q tied and came later.
        assert_eq!(next(&tickets, &usage), Some("03-heavy-3-c"));
        // A checkout that never had a turn goes before both.
        tickets.push(t("05-heavy-5-e", "p"));
        assert_eq!(next(&tickets, &usage), Some("05-heavy-5-e"));
        // Deploys keep arrival order.
        tickets.push(t("0-06-heavy-6-a", "p"));
        tickets.push(t("0-07-heavy-7-e", "p"));
        assert_eq!(next(&tickets, &usage), Some("0-06-heavy-6-a"));
        // A binary that knows only projects expects the earliest ticket of p.
        tickets.truncate(5);
        tickets.push(t("08-heavy-8", "q"));
        assert_eq!(next(&tickets, &usage), Some("01-heavy-1-a"));
    }

    #[test]
    fn a_ticket_from_an_older_binary_restores_arrival_order() {
        let t = |name: &str, project: &str| (name.to_owned(), project.to_owned());
        let running = Usage {
            projects: HashMap::from([("a".to_owned(), 2)]),
            ..Usage::default()
        };
        let tickets = [
            t("01-heavy-1", "a"),
            t("02-heavy-2", ""),
            t("03-heavy-3", "b"),
        ];
        assert_eq!(next(&tickets, &running), Some("01-heavy-1"));
        assert_eq!(next(&tickets[1..], &running), Some("02-heavy-2"));
    }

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
