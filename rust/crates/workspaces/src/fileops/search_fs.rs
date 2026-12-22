//! The filesystem as directory suggestions see it, as TS
//! `packages/server/src/utils/search-filesystem.ts` does.
//!
//! Suggestions walk folders nobody chose, and a call on a dead network mount
//! never returns and cannot be cancelled. So each call runs on a worker thread
//! of its own and the search waits at most a read timeout for it: a stuck call
//! costs one worker, its path is skipped by every search until the call
//! returns, and searches asking the same question share one call. A search
//! also stops asking once its deadline passes and answers with what it found.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{Sender, channel};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

/// A folder read that takes this long is treated as unreadable.
pub(crate) const READ_TIMEOUT: Duration = Duration::from_secs(2);
/// A search answers with what it found once this long has passed.
pub(crate) const DEADLINE: Duration = Duration::from_secs(5);
/// Workers started to get past stuck calls; when all are stuck, every call is.
const MAX_WORKERS: usize = 32;
/// Calls that have not timed out share two slots across searches.
const CONCURRENT_CALLS: usize = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Dir,
    File,
    Symlink,
    Other,
}

#[derive(Debug, Clone)]
pub(crate) struct Entry {
    pub name: String,
    pub kind: Kind,
}

/// The calls a search makes. Tests swap in a filesystem whose reads stall.
pub(crate) trait SearchFs: Send + Sync + 'static {
    /// The folder's entries, `None` when it cannot be read.
    fn read_dir(&self, dir: &Path) -> Option<Vec<Entry>>;
    /// Whether the path is a directory, following symlinks.
    fn is_dir(&self, path: &Path) -> bool;
    /// Whether anything is at the path, without following symlinks.
    fn exists(&self, path: &Path) -> bool;
}

pub(crate) struct RealFs;

impl SearchFs for RealFs {
    fn read_dir(&self, dir: &Path) -> Option<Vec<Entry>> {
        let rd = std::fs::read_dir(dir).ok()?;
        Some(
            rd.flatten()
                .map(|e| Entry {
                    name: e.file_name().to_string_lossy().into_owned(),
                    kind: match e.file_type() {
                        Ok(t) if t.is_dir() => Kind::Dir,
                        Ok(t) if t.is_file() => Kind::File,
                        Ok(t) if t.is_symlink() => Kind::Symlink,
                        _ => Kind::Other,
                    },
                })
                .collect(),
        )
    }

    fn is_dir(&self, path: &Path) -> bool {
        std::fs::metadata(path).is_ok_and(|m| m.is_dir())
    }

    fn exists(&self, path: &Path) -> bool {
        std::fs::symlink_metadata(path).is_ok()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Op {
    ReadDir,
    IsDir,
    Exists,
}

#[derive(Clone)]
enum Answer {
    List(Option<Vec<Entry>>),
    Flag(bool),
}

struct Pending {
    expires: Instant,
    answer: OnceLock<Answer>,
}

type Job = Box<dyn FnOnce() + Send>;

#[derive(Default)]
struct State {
    pending: HashMap<(Op, PathBuf), Arc<Pending>>,

    idle: Vec<Sender<Job>>,
    workers: usize,
}

static CHANGED: Condvar = Condvar::new();
static STATE: LazyLock<Mutex<State>> = LazyLock::new(Mutex::default);

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Hands the job to an idle worker or a new one; `None` when every worker is stuck.
fn dispatch(state: &mut State, job: Job) -> Option<()> {
    let worker = match state.idle.pop() {
        Some(w) => w,
        None if state.workers < MAX_WORKERS => {
            let (tx, rx) = channel::<Job>();
            let back = tx.clone();
            std::thread::Builder::new()
                .name("paseo-fs-suggest".into())
                .spawn(move || {
                    while let Ok(job) = rx.recv() {
                        job();
                        let mut st = lock(&STATE);
                        // Workers started to get past stuck calls are not kept once they return.
                        if st.idle.len() >= CONCURRENT_CALLS {
                            st.workers -= 1;
                            return;
                        }
                        st.idle.push(back.clone());
                    }
                })
                .ok()?;
            state.workers += 1;
            tx
        }
        None => return None,
    };
    worker.send(job).ok()
}

/// One search's view of the filesystem: every call waits at most the read
/// timeout, and none starts after the deadline.
pub(crate) struct Guard {
    fs: Arc<dyn SearchFs>,
    read_timeout: Duration,
    deadline: Instant,
}

impl Guard {
    pub(crate) fn new(fs: Arc<dyn SearchFs>, read_timeout: Duration, deadline: Duration) -> Self {
        Self {
            fs,
            read_timeout,
            deadline: Instant::now() + deadline,
        }
    }

    pub(crate) fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    /// `None` when the folder cannot be read, is stalled, or the search is out of time.
    pub(crate) fn read_dir(&self, dir: &Path) -> Option<Vec<Entry>> {
        match self.call(Op::ReadDir, dir, |fs, p| Answer::List(fs.read_dir(p)))? {
            Answer::List(list) => list,
            Answer::Flag(_) => None,
        }
    }

    pub(crate) fn is_dir(&self, path: &Path) -> Option<bool> {
        self.flag(Op::IsDir, path, |fs, p| fs.is_dir(p))
    }

    pub(crate) fn exists(&self, path: &Path) -> Option<bool> {
        self.flag(Op::Exists, path, |fs, p| fs.exists(p))
    }

    fn flag(&self, op: Op, path: &Path, f: fn(&dyn SearchFs, &Path) -> bool) -> Option<bool> {
        match self.call(op, path, move |fs, p| Answer::Flag(f(fs, p)))? {
            Answer::Flag(b) => Some(b),
            Answer::List(_) => None,
        }
    }

    fn call(
        &self,
        op: Op,
        path: &Path,
        f: impl FnOnce(&dyn SearchFs, &Path) -> Answer + Send + 'static,
    ) -> Option<Answer> {
        let key = (op, path.to_path_buf());
        let mut state = lock(&STATE);
        let pending = loop {
            let now = Instant::now();
            if now >= self.deadline || state.stalled(path, now) {
                return None;
            }
            if let Some(call) = state.pending.get(&key) {
                break call.clone();
            }
            // Even if the originating search has already returned, the call
            // holds its slot until its own timeout, and its path until it settles.
            let active = state.pending.values().filter(|p| p.expires > now);
            if active.clone().count() >= CONCURRENT_CALLS {
                let wake = active.fold(self.deadline, |end, p| end.min(p.expires));
                state = wait_until(state, wake);
                continue;
            }
            let call = Arc::new(Pending {
                expires: now + self.read_timeout,
                answer: OnceLock::new(),
            });
            let fs = self.fs.clone();
            let done = call.clone();
            let target = key.clone();
            dispatch(
                &mut state,
                Box::new(move || {
                    let answer = f(fs.as_ref(), &target.1);
                    let mut state = lock(&STATE);
                    state.pending.remove(&target);
                    if Instant::now() < done.expires {
                        let _ = done.answer.set(answer);
                    }
                    CHANGED.notify_all();
                }),
            )?;
            state.pending.insert(key, call.clone());
            break call;
        };
        let end = pending.expires.min(self.deadline);
        while pending.answer.get().is_none() && Instant::now() < end {
            state = wait_until(state, end);
        }
        drop(state);
        pending.answer.get().cloned()
    }
}

impl State {
    fn stalled(&self, path: &Path, now: Instant) -> bool {
        self.pending
            .iter()
            .any(|((_, target), call)| target == path && call.expires <= now)
    }
}

fn wait_until(state: MutexGuard<'_, State>, end: Instant) -> MutexGuard<'_, State> {
    CHANGED
        .wait_timeout(state, end.saturating_duration_since(Instant::now()))
        .unwrap_or_else(PoisonError::into_inner)
        .0
}

#[cfg(test)]
pub(crate) fn is_stalled(path: &Path) -> bool {
    lock(&STATE).stalled(path, Instant::now())
}
