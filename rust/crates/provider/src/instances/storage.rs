//! The daemon-home files instances own: `providers/<id>/` and `provider-secrets.json`. A port of
//! `internal/storage.ts` and `internal/directories.ts`.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures::FutureExt;
use futures::future::BoxFuture;
use paseo_core::{fsutil, lock};
use tokio::sync::OwnedMutexGuard;
use tokio_util::sync::CancellationToken;

use super::secrets::InstanceSecrets;
use super::{InstanceError, InstanceResult};

/// `PROVIDER_ID_PATTERN`, `/^[a-z][a-z0-9-]*$/`. It has no separators or dots, so a valid id
/// cannot leave `providers/`.
pub fn valid_id(id: &str) -> bool {
    id.starts_with(|c: char| c.is_ascii_lowercase())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Work one state registered, until its guard drops.
struct Running {
    generation: u64,
    done: CancellationToken,
}

/// The one state of an id that may be used.
struct Current {
    generation: u64,
    /// Cancelled when the state is retired or replaced.
    gone: CancellationToken,
}

pub struct InstanceStorage {
    root: PathBuf,
    secrets: InstanceSecrets,
    /// Everything that deletes an id's state holds its lane, so a claim and a retirement of the
    /// same id never interleave. Fair: they run in the order they were asked for.
    lanes: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    current: Mutex<HashMap<String, Current>>,
    generations: AtomicU64,
    running: Mutex<HashMap<String, Vec<Running>>>,
    /// Ids whose removal failed in this process: the next claim of one removes it first.
    failed: Mutex<HashSet<String>>,
}

impl InstanceStorage {
    pub fn new(home: &Path) -> Arc<Self> {
        Arc::new(Self {
            root: home.join("providers"),
            secrets: InstanceSecrets::new(home),
            lanes: Mutex::default(),
            current: Mutex::default(),
            generations: AtomicU64::new(0),
            running: Mutex::default(),
            failed: Mutex::default(),
        })
    }

    /// The directory of instance `id`, without creating it or claiming its state.
    pub fn directory_path(&self, id: &str) -> InstanceResult<PathBuf> {
        if !valid_id(id) {
            return Err(InstanceError::Failed(format!(
                "Provider ID \"{id}\" must match /^[a-z][a-z0-9-]*$/."
            )));
        }
        Ok(self.root.join(id))
    }

    /// The state of instance `id` when it runs as `base`. Asking for the same id again replaces
    /// the earlier state: only the newest one can be used or retired.
    pub fn for_instance(self: &Arc<Self>, id: &str, base: &str) -> InstanceResult<InstanceState> {
        // An invalid id never reaches the secrets file or the filesystem.
        let directory = self.directory_path(id)?;
        let mut current = lock(&self.current);
        let generation = self.generations.fetch_add(1, Ordering::SeqCst) + 1;
        let gone = CancellationToken::new();
        let state = Current {
            generation,
            gone: gone.clone(),
        };
        if let Some(previous) = current.insert(id.to_owned(), state) {
            previous.gone.cancel();
        }
        Ok(InstanceState {
            storage: self.clone(),
            id: id.to_owned(),
            base: base.to_owned(),
            directory,
            generation,
            gone,
            claimed: Mutex::new(false),
            ensuring: tokio::sync::Mutex::new(()),
        })
    }

    fn lane(&self, id: &str) -> Arc<tokio::sync::Mutex<()>> {
        lock(&self.lanes).entry(id.to_owned()).or_default().clone()
    }

    /// Wait for the work of every state of `id` up to `generation`; newer states wait on us.
    async fn settle_work(&self, id: &str, generation: u64) {
        let waits: Vec<_> = lock(&self.running)
            .get(id)
            .into_iter()
            .flatten()
            .filter(|work| work.generation <= generation)
            .map(|work| work.done.clone())
            .collect();
        for work in waits {
            work.cancelled().await;
        }
    }

    async fn remove_owned_directory(&self, id: &str) -> InstanceResult<()> {
        if !self.secrets.owns_directory(id)? {
            return Ok(());
        }
        let directory = self.directory_path(id)?;
        // Links inside are unlinked, never followed.
        tokio::task::spawn_blocking(move || std::fs::remove_dir_all(directory))
            .await
            .map_err(|error| InstanceError::Failed(error.to_string()))?
            .or_else(|error| match error.kind() {
                io::ErrorKind::NotFound => Ok(()),
                _ => Err(error.into()),
            })
    }

    /// Delete the directory and the keys, both even when the first fails, so one stuck file never
    /// keeps the keys.
    async fn remove_state(&self, id: &str) -> InstanceResult<()> {
        let directory = self.remove_owned_directory(id).await;
        let secrets = match directory {
            Ok(()) => self.secrets.delete_instance(id),
            Err(_) => self.secrets.abandon(id),
        };
        match (directory, secrets) {
            (Err(directory), Err(secrets)) => Err(InstanceError::Failed(format!(
                "Removing provider instance \"{id}\" failed: {directory}; {secrets}"
            ))),
            (directory, secrets) => directory.and(secrets),
        }
    }

    /// Take the id over for `base`. Nothing is handed over while anything of a previous state may
    /// remain.
    async fn claim(&self, id: &str, base: &str) -> InstanceResult<()> {
        let owner = self.secrets.owner(id)?;
        let pending = lock(&self.failed).contains(id) || self.secrets.has_pending_deletion(id)?;
        if owner.as_deref() == Some(base) && !pending {
            return Ok(());
        }
        if owner.is_some() || pending {
            let removed = match self.remove_owned_directory(id).await {
                Ok(()) => self.secrets.delete_instance(id),
                Err(error) => Err(error),
            };
            if let Err(error) = removed {
                tracing::warn!(
                    provider = id,
                    "removing the previous provider instance: {error}"
                );
                return Err(InstanceError::configuration(format!(
                    "Provider \"{id}\" cannot start: removing the previous instance with this ID failed, so its files or keys may remain."
                )));
            }
            lock(&self.failed).remove(id);
        }
        self.secrets.set_owner(id, base)
    }

    /// Create the directory (mode 0700) if needed. A folder Paseo did not create is never adopted.
    fn ensure_directory(&self, id: &str, directory: &Path) -> InstanceResult<()> {
        fsutil::private_dir(&self.root)?;
        if self.secrets.owns_directory(id)? {
            let link = std::fs::symlink_metadata(directory).is_ok_and(|found| found.is_symlink());
            if link {
                return Err(InstanceError::Failed(
                    "Cannot manage a symlinked provider directory.".into(),
                ));
            }
            return Ok(fsutil::private_dir(directory)?);
        }
        let mut create = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut create, 0o700);
        create.create(directory).map_err(|error| match error.kind() {
            io::ErrorKind::AlreadyExists => InstanceError::Failed(format!(
                "Cannot create the managed folder {}: it already exists and Paseo did not create it.",
                directory.display()
            )),
            _ => error.into(),
        })?;
        self.secrets.record_directory(id).inspect_err(|_| {
            // Only undo our exclusive creation, and only while the directory is empty.
            let _ = std::fs::remove_dir(directory);
        })
    }
}

/// Keeps a retirement, and a newer state taking the id over, waiting while it lives.
pub struct WorkGuard {
    storage: Arc<InstanceStorage>,
    id: String,
    done: CancellationToken,
}

impl Drop for WorkGuard {
    fn drop(&mut self) {
        self.done.cancel();
        let mut running = lock(&self.storage.running);
        if let Some(work) = running.get_mut(&self.id) {
            work.retain(|work| !work.done.is_cancelled());
            if work.is_empty() {
                running.remove(&self.id);
            }
        }
    }
}

/// The saved state of one instance as one provider sees it. Every operation first waits for any
/// removal of the id, refuses after a failed one, and takes the id over from another provider, so
/// a caller cannot read or write state that belongs to someone else.
pub struct InstanceState {
    storage: Arc<InstanceStorage>,
    id: String,
    base: String,
    directory: PathBuf,
    generation: u64,
    gone: CancellationToken,
    /// Set under the id's lane.
    claimed: Mutex<bool>,
    ensuring: tokio::sync::Mutex<()>,
}

impl InstanceState {
    /// Register work that uses this state, such as a launch running provider hooks.
    pub fn track(&self) -> WorkGuard {
        let done = CancellationToken::new();
        lock(&self.storage.running)
            .entry(self.id.clone())
            .or_default()
            .push(Running {
                generation: self.generation,
                done: done.clone(),
            });
        WorkGuard {
            storage: self.storage.clone(),
            id: self.id.clone(),
            done,
        }
    }

    /// Whether this state was retired or replaced by a newer one. Neither accepts further use.
    pub fn is_retired(&self) -> bool {
        self.gone.is_cancelled()
    }

    fn removed(&self) -> InstanceError {
        InstanceError::configuration(format!("Provider \"{}\" was removed.", self.id))
    }

    pub fn assert_not_retired(&self) -> InstanceResult<()> {
        if self.is_retired() {
            return Err(self.removed());
        }
        Ok(())
    }

    async fn open(&self) -> InstanceResult<()> {
        self.assert_not_retired()?;
        let lane = self.storage.lane(&self.id);
        // A retirement holds the lane while it waits for this state's work, which may be us.
        let _guard = tokio::select! {
            biased;
            _ = self.gone.cancelled() => return Err(self.removed()),
            guard = lane.lock() => guard,
        };
        if !*lock(&self.claimed) {
            // A hook of the state this one replaced may still be using the directory.
            tokio::select! {
                biased;
                _ = self.gone.cancelled() => return Err(self.removed()),
                _ = self.storage.settle_work(&self.id, self.generation - 1) => {}
            }
            self.storage.claim(&self.id, &self.base).await?;
            *lock(&self.claimed) = true;
        }
        self.assert_not_retired()
    }

    /// Create the directory if needed and return its path.
    pub async fn ensure_directory(&self) -> InstanceResult<PathBuf> {
        self.open().await?;
        // Between creating the directory and recording it, it looks like a folder the user owns.
        let _ensuring = self.ensuring.lock().await;
        self.assert_not_retired()?;
        self.storage.ensure_directory(&self.id, &self.directory)?;
        Ok(self.directory.clone())
    }

    /// Everything stored for the instance.
    pub async fn read_secrets(&self) -> InstanceResult<BTreeMap<String, String>> {
        self.open().await?;
        self.storage.secrets.get(&self.id)
    }

    /// A string stores a secret, `None` clears it, and keys left out stay as they are.
    pub async fn set_secrets(
        &self,
        updates: &BTreeMap<String, Option<String>>,
    ) -> InstanceResult<()> {
        self.open().await?;
        self.storage.secrets.set(&self.id, updates)
    }

    /// Whether each of `keys` has a stored value.
    pub async fn secret_status(&self, keys: &[String]) -> InstanceResult<BTreeMap<String, bool>> {
        self.open().await?;
        self.storage.secrets.status(&self.id, keys)
    }

    /// Retire the id: from here on this state refuses use, and a replacement waits for
    /// [`Retirement::run`]. The place in the id's lane is taken now, not when `run` is polled.
    pub fn retire(&self) -> InstanceResult<Retirement> {
        {
            let current = lock(&self.storage.current);
            // A state that was replaced must not delete what its replacement saved.
            if current
                .get(&self.id)
                .is_none_or(|current| current.generation != self.generation)
            {
                return Err(InstanceError::configuration(format!(
                    "Provider \"{}\" was replaced.",
                    self.id
                )));
            }
            self.gone.cancel();
        }
        // Unconstrained: a spent task budget must not keep the first poll from queueing us.
        let mut lane = tokio::task::unconstrained(self.storage.lane(&self.id).lock_owned()).boxed();
        let turn = match (&mut lane).now_or_never() {
            Some(guard) => futures::future::ready(guard).boxed(),
            None => lane,
        };
        Ok(Retirement {
            turn,
            generation: self.generation,
            owned: OwnedState {
                storage: self.storage.clone(),
                id: self.id.clone(),
                base: self.base.clone(),
            },
        })
    }
}

/// What the removal of an instance may read while it runs.
#[derive(Clone)]
pub struct OwnedState {
    storage: Arc<InstanceStorage>,
    id: String,
    base: String,
}

impl OwnedState {
    pub fn owns_directory(&self) -> InstanceResult<bool> {
        self.storage.secrets.owns_directory(&self.id)
    }

    /// The instance's stored secrets, or `None` when the state on disk does not belong to this
    /// instance's provider: another provider used the id last, or nothing was ever saved under it.
    pub fn read_secrets(&self) -> InstanceResult<Option<BTreeMap<String, String>>> {
        if self.storage.secrets.owner(&self.id)?.as_deref() != Some(self.base.as_str()) {
            return Ok(None);
        }
        self.storage.secrets.get(&self.id).map(Some)
    }
}

/// A retired id's removal, holding its place among the id's other work.
pub struct Retirement {
    turn: BoxFuture<'static, OwnedMutexGuard<()>>,
    generation: u64,
    owned: OwnedState,
}

impl Retirement {
    /// Wait for the id's running work, run `before_removal`, then delete the directory and the
    /// secrets. A failing `before_removal` is reported once they are gone.
    pub async fn run<F: Future<Output = InstanceResult<()>>>(
        self,
        before_removal: impl FnOnce(OwnedState) -> F,
    ) -> InstanceResult<()> {
        let (storage, id) = (self.owned.storage.clone(), self.owned.id.clone());
        let _turn = self.turn.await;
        storage.settle_work(&id, self.generation).await;
        let work = before_removal(self.owned).await;
        if let Err(error) = storage.remove_state(&id).await {
            lock(&storage.failed).insert(id);
            return Err(error);
        }
        lock(&storage.failed).remove(&id);
        work
    }
}

#[cfg(all(test, unix))]
#[path = "storage_tests.rs"]
mod tests;
