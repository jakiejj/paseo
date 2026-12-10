//! The models directory, a port of the TS `model-library.ts` and `sherpa/model-downloader.ts`:
//! which catalog models are installed, which are downloading, and the last failure of each.
//! Concurrent downloads of one model share a single transfer.
//!
//! An install downloads the release archive into `.downloads/`, checks its exact size and sha256,
//! extracts it beside the archive, checks the files the engine names, then removes the archive and
//! moves the model into place. A model whose archive is still in `.downloads/` did not finish
//! installing, so it does not count as installed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::StreamExt;
use futures::future::{BoxFuture, FutureExt, Shared};
use sha2::Digest;
use tokio::io::AsyncWriteExt;

use crate::catalog::{self, ModelSpec};

/// Where a model stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallState {
    Installed,
    NotInstalled,
    Downloading {
        received_bytes: u64,
        total_bytes: u64,
    },
    Extracting,
    Failed {
        error: String,
    },
}

impl InstallState {
    pub fn status(&self) -> &'static str {
        match self {
            InstallState::Installed => "installed",
            InstallState::NotInstalled => "not_installed",
            InstallState::Downloading { .. } => "downloading",
            InstallState::Extracting => "extracting",
            InstallState::Failed { .. } => "failed",
        }
    }
}

type Transfer = Shared<BoxFuture<'static, Result<PathBuf, String>>>;

struct InFlight {
    transfer: Transfer,
    state: Arc<Mutex<InstallState>>,
}

pub struct ModelLibrary {
    dir: PathBuf,
    http: reqwest::Client,
    /// Archive downloads come from here instead of the GitHub release (tests).
    base_url: Option<String>,
    in_flight: Mutex<HashMap<&'static str, InFlight>>,
    failures: Mutex<HashMap<&'static str, String>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn unknown(id: &str) -> anyhow::Error {
    anyhow::anyhow!("Unknown local speech model: {id}")
}

impl ModelLibrary {
    pub fn new(dir: PathBuf, http: reqwest::Client) -> Arc<Self> {
        Arc::new(Self {
            dir,
            http,
            base_url: None,
            in_flight: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
        })
    }

    /// A library that downloads `<base_url>/<archive name>` (tests).
    pub fn with_base_url(dir: PathBuf, http: reqwest::Client, base_url: String) -> Arc<Self> {
        Arc::new(Self {
            dir,
            http,
            base_url: Some(base_url),
            in_flight: Mutex::new(HashMap::new()),
            failures: Mutex::new(HashMap::new()),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn model_dir(&self, spec: &ModelSpec) -> PathBuf {
        self.dir.join(spec.extracted_dir)
    }

    fn archive_path(&self, spec: &ModelSpec) -> PathBuf {
        self.dir.join(".downloads").join(spec.archive_name())
    }

    fn extraction_dir(&self, spec: &ModelSpec) -> PathBuf {
        self.dir
            .join(".downloads")
            .join(format!("{}.extracting", spec.extracted_dir))
    }

    pub async fn is_installed(&self, spec: &ModelSpec) -> bool {
        !non_empty_file(&self.archive_path(spec)).await
            && has_required_files(&self.model_dir(spec), &spec.required_files()).await
    }

    pub async fn state(&self, spec: &'static ModelSpec) -> InstallState {
        if let Some(f) = lock(&self.in_flight).get(spec.id) {
            return lock(&f.state).clone();
        }
        if self.is_installed(spec).await {
            return InstallState::Installed;
        }
        match lock(&self.failures).get(spec.id) {
            Some(e) => InstallState::Failed { error: e.clone() },
            None => InstallState::NotInstalled,
        }
    }

    /// Every catalog model and its state.
    pub async fn list(&self) -> Vec<(&'static ModelSpec, InstallState)> {
        let mut out = Vec::with_capacity(catalog::CATALOG.len());
        for spec in catalog::CATALOG {
            out.push((spec, self.state(spec).await));
        }
        out
    }

    /// The ids in `ids` that are not installed.
    pub async fn missing(&self, ids: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for id in ids {
            match catalog::get(id) {
                Some(spec) if self.is_installed(spec).await => {}
                _ => out.push(id.clone()),
            }
        }
        out
    }

    /// Whether a download of `id` is running.
    pub fn downloading(&self, id: &str) -> bool {
        catalog::get(id).is_some_and(|s| lock(&self.in_flight).contains_key(s.id))
    }

    /// Download and install a model, or join its running download. Answers the model directory.
    pub async fn download(self: &Arc<Self>, id: &str) -> anyhow::Result<PathBuf> {
        let spec = catalog::get(id).ok_or_else(|| unknown(id))?;
        let transfer = {
            let mut in_flight = lock(&self.in_flight);
            match in_flight.get(spec.id) {
                Some(f) => f.transfer.clone(),
                None => {
                    lock(&self.failures).remove(spec.id);
                    let state = Arc::new(Mutex::new(InstallState::Downloading {
                        received_bytes: 0,
                        total_bytes: 0,
                    }));
                    let me = self.clone();
                    let st = state.clone();
                    let task = tokio::spawn(async move {
                        let r = me.ensure(spec, &st).await.map_err(|e| format!("{e:#}"));
                        if let Err(e) = &r {
                            tracing::warn!(
                                model = spec.id,
                                "local speech model download failed: {e}"
                            );
                            lock(&me.failures).insert(spec.id, e.clone());
                        }
                        lock(&me.in_flight).remove(spec.id);
                        r
                    });
                    let transfer = async move {
                        task.await
                            .unwrap_or_else(|e| Err(format!("download task failed: {e}")))
                    }
                    .boxed()
                    .shared();
                    in_flight.insert(
                        spec.id,
                        InFlight {
                            transfer: transfer.clone(),
                            state,
                        },
                    );
                    transfer
                }
            }
        };
        transfer.await.map_err(|e| anyhow::anyhow!(e))
    }

    /// Remove a model and any partial download. Refused while it downloads.
    pub async fn delete(&self, id: &str) -> anyhow::Result<()> {
        let spec = catalog::get(id).ok_or_else(|| unknown(id))?;
        if lock(&self.in_flight).contains_key(spec.id) {
            anyhow::bail!(
                "{} is downloading. Wait for the download to finish before deleting it.",
                spec.id
            );
        }
        lock(&self.failures).remove(spec.id);
        remove_dir(&self.model_dir(spec)).await?;
        remove_file(&self.archive_path(spec)).await?;
        remove_dir(&self.extraction_dir(spec)).await?;
        tracing::info!(model = spec.id, "deleted local speech model");
        Ok(())
    }

    fn archive_url(&self, spec: &ModelSpec) -> String {
        match &self.base_url {
            Some(base) => format!("{}/{}", base.trim_end_matches('/'), spec.archive_name()),
            None => spec.archive_url(),
        }
    }

    async fn ensure(
        &self,
        spec: &'static ModelSpec,
        state: &Mutex<InstallState>,
    ) -> anyhow::Result<PathBuf> {
        let model_dir = self.model_dir(spec);
        if self.is_installed(spec).await {
            return Ok(model_dir);
        }
        let archive = self.archive_path(spec);
        tracing::info!(model = spec.id, dir = %self.dir.display(), "starting local speech model download");
        if !non_empty_file(&archive).await {
            self.fetch(spec, &archive, state).await?;
        }
        let size = tokio::fs::metadata(&archive).await?.len();
        if size != spec.download_size_bytes {
            remove_dir(&model_dir).await?;
            remove_file(&archive).await?;
            anyhow::bail!(
                "Model archive size mismatch: expected {}, got {size}",
                spec.download_size_bytes
            );
        }
        let digest = {
            let archive = archive.clone();
            tokio::task::spawn_blocking(move || sha256_file(&archive)).await??
        };
        if digest != spec.sha256 {
            remove_dir(&model_dir).await?;
            remove_file(&archive).await?;
            anyhow::bail!("Model archive sha256 mismatch for {}", spec.archive_name());
        }
        *lock(state) = InstallState::Extracting;
        // Extract beside the archive and move into place once complete, so an interrupted
        // extraction never leaves partial files at the model directory.
        let extraction = self.extraction_dir(spec);
        remove_dir(&extraction).await?;
        let result = async {
            {
                let (archive, extraction) = (archive.clone(), extraction.clone());
                tokio::task::spawn_blocking(move || extract(&archive, &extraction)).await??;
            }
            let extracted = extraction.join(spec.extracted_dir);
            if !has_required_files(&extracted, &spec.required_files()).await {
                anyhow::bail!(
                    "Downloaded and extracted {}, but required files are missing.",
                    spec.archive_name()
                );
            }
            // A retained archive marks the model as not installed, so remove it before the
            // model moves into place.
            remove_dir(&model_dir).await?;
            remove_file(&archive).await?;
            tokio::fs::rename(&extracted, &model_dir).await?;
            Ok(())
        }
        .await;
        let _ = remove_dir(&extraction).await;
        result?;
        tracing::info!(model = spec.id, dir = %model_dir.display(), "local speech model installed");
        Ok(model_dir)
    }

    async fn fetch(
        &self,
        spec: &ModelSpec,
        archive: &Path,
        state: &Mutex<InstallState>,
    ) -> anyhow::Result<()> {
        let url = self.archive_url(spec);
        let resp = self.http.get(&url).send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("Failed to download {url}: {}", resp.status());
        }
        let total = resp
            .content_length()
            .filter(|n| *n > 0)
            .unwrap_or(spec.download_size_bytes);
        if let Some(parent) = archive.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        let tmp = archive.with_extension(format!(
            "tmp-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis())
                .unwrap_or_default()
        ));
        let result = async {
            let mut file = tokio::fs::File::create(&tmp).await?;
            let mut stream = resp.bytes_stream();
            let mut received = 0u64;
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                received += chunk.len() as u64;
                // Past the catalog size it cannot be the right archive.
                if received > spec.download_size_bytes.max(total) {
                    anyhow::bail!(
                        "Model archive size mismatch: expected {}, got more",
                        spec.download_size_bytes
                    );
                }
                file.write_all(&chunk).await?;
                *lock(state) = InstallState::Downloading {
                    received_bytes: received,
                    total_bytes: total,
                };
            }
            file.flush().await?;
            file.sync_all().await?;
            drop(file);
            tokio::fs::rename(&tmp, archive).await?;
            anyhow::Ok(())
        }
        .await;
        if result.is_err() {
            let _ = tokio::fs::remove_file(&tmp).await;
        }
        result
    }
}

async fn non_empty_file(path: &Path) -> bool {
    tokio::fs::metadata(path)
        .await
        .is_ok_and(|m| m.is_file() && m.len() > 0)
}

async fn has_required_files(dir: &Path, files: &[&str]) -> bool {
    for f in files {
        match tokio::fs::metadata(dir.join(f)).await {
            Ok(m) if m.is_dir() || (m.is_file() && m.len() > 0) => {}
            _ => return false,
        }
    }
    true
}

async fn remove_dir(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_dir_all(path).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

async fn remove_file(path: &Path) -> std::io::Result<()> {
    match tokio::fs::remove_file(path).await {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

fn sha256_file(path: &Path) -> anyhow::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = sha2::Sha256::new();
    std::io::copy(&mut file, &mut hasher)?;
    Ok(hex::encode(hasher.finalize()))
}

/// Unpack a `.tar.bz2` into `dest`. Entries that would land outside `dest` are refused.
fn extract(archive: &Path, dest: &Path) -> anyhow::Result<()> {
    std::fs::create_dir_all(dest)?;
    let file = std::fs::File::open(archive)?;
    let mut tar = tar::Archive::new(bzip2::read::BzDecoder::new(std::io::BufReader::new(file)));
    tar.set_preserve_permissions(false);
    for entry in tar.entries()? {
        let mut entry = entry?;
        // `unpack_in` skips entries with `..` or absolute paths.
        entry.unpack_in(dest)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_retained_archive_means_not_installed() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let lib = ModelLibrary::new(dir.path().to_path_buf(), reqwest::Client::new());
        let spec = catalog::get("piper-de-thorsten").ok_or_else(|| anyhow::anyhow!("spec"))?;
        let model = lib.model_dir(spec);
        std::fs::create_dir_all(model.join("espeak-ng-data"))?;
        std::fs::write(model.join("de_DE-thorsten-medium.onnx"), b"x")?;
        assert_eq!(lib.state(spec).await, InstallState::NotInstalled);
        std::fs::write(model.join("tokens.txt"), b"x")?;
        assert_eq!(lib.state(spec).await, InstallState::Installed);
        std::fs::create_dir_all(dir.path().join(".downloads"))?;
        std::fs::write(lib.archive_path(spec), b"partial")?;
        assert_eq!(lib.state(spec).await, InstallState::NotInstalled);
        lib.delete(spec.id).await?;
        assert!(!model.exists());
        assert!(!lib.archive_path(spec).exists());
        assert_eq!(lib.missing(&[spec.id.to_string()]).await, vec![spec.id]);
        Ok(())
    }
}
