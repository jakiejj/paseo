use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use paseo_core::fsutil;
use serde::{Deserialize, Serialize};

use super::fields::stored_secret;
use super::{InstanceError, InstanceResult};

pub const FILE: &str = "provider-secrets.json";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SecretsFile {
    version: u32,
    instances: BTreeMap<String, BTreeMap<String, String>>,
    #[serde(default)]
    owners: BTreeMap<String, String>,
    managed_directories: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_deletion: Vec<String>,
}

impl SecretsFile {
    fn drop_instance(&mut self, id: &str, deletion_pending: bool) {
        self.instances.remove(id);
        self.owners.remove(id);
        self.pending_deletion.retain(|pending| pending != id);
        if deletion_pending {
            self.pending_deletion.push(id.to_owned());
        } else {
            self.managed_directories.retain(|owned| owned != id);
        }
    }
}

pub struct InstanceSecrets {
    path: PathBuf,
    lock: Mutex<()>,
}

impl InstanceSecrets {
    pub fn new(home: &Path) -> Self {
        Self {
            path: home.join(FILE),
            lock: Mutex::new(()),
        }
    }

    fn read(&self) -> InstanceResult<SecretsFile> {
        let raw = match std::fs::read(&self.path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(SecretsFile {
                    version: 1,
                    instances: BTreeMap::new(),
                    owners: BTreeMap::new(),
                    managed_directories: vec![],
                    pending_deletion: vec![],
                });
            }
            Err(error) => return Err(error.into()),
        };
        serde_json::from_slice::<SecretsFile>(&raw)
            .ok()
            .filter(|file| file.version == 1)
            .ok_or_else(|| {
                InstanceError::Failed(format!(
                    "Cannot read {} (provider-secrets): the file is not valid.",
                    self.path.display()
                ))
            })
    }

    fn write(&self, file: &SecretsFile) -> InstanceResult<()> {
        let mut data = serde_json::to_vec_pretty(file)
            .map_err(|_| InstanceError::Failed("Cannot write provider secrets.".into()))?;
        data.push(b'\n');
        let target = match self.path.canonicalize() {
            Ok(target) => target,
            Err(error) if error.kind() == io::ErrorKind::NotFound => self.path.clone(),
            Err(error) => return Err(error.into()),
        };
        Ok(fsutil::write_private(&target, &data)?)
    }

    fn load<T>(&self, read: impl FnOnce(SecretsFile) -> T) -> InstanceResult<T> {
        let _guard = paseo_core::lock(&self.lock);
        self.read().map(read)
    }

    fn update(&self, edit: impl FnOnce(&mut SecretsFile) -> bool) -> InstanceResult<()> {
        let _guard = paseo_core::lock(&self.lock);
        let mut file = self.read()?;
        if edit(&mut file) {
            self.write(&file)?;
        }
        Ok(())
    }

    pub fn get(&self, id: &str) -> InstanceResult<BTreeMap<String, String>> {
        self.load(|mut file| file.instances.remove(id).unwrap_or_default())
    }

    pub fn set(&self, id: &str, updates: &BTreeMap<String, Option<String>>) -> InstanceResult<()> {
        self.update(|file| {
            let mut next = file.instances.remove(id).unwrap_or_default();
            for (key, value) in updates {
                match value {
                    Some(value) => next.insert(key.clone(), value.clone()),
                    None => next.remove(key),
                };
            }
            if !next.is_empty() {
                file.instances.insert(id.to_owned(), next);
            }
            true
        })
    }

    pub fn delete_instance(&self, id: &str) -> InstanceResult<()> {
        self.update(|file| {
            let known = file.instances.contains_key(id)
                || file.owners.contains_key(id)
                || file.pending_deletion.iter().any(|pending| pending == id);
            if known {
                file.drop_instance(id, false);
            }
            known
        })
    }

    pub fn abandon(&self, id: &str) -> InstanceResult<()> {
        self.update(|file| {
            file.drop_instance(id, true);
            true
        })
    }

    pub fn has_pending_deletion(&self, id: &str) -> InstanceResult<bool> {
        self.load(|file| file.pending_deletion.iter().any(|pending| pending == id))
    }

    pub fn owns_directory(&self, id: &str) -> InstanceResult<bool> {
        self.load(|file| file.managed_directories.iter().any(|owned| owned == id))
    }

    pub fn record_directory(&self, id: &str) -> InstanceResult<()> {
        self.update(|file| {
            let new = !file.managed_directories.iter().any(|owned| owned == id);
            if new {
                file.managed_directories.push(id.to_owned());
            }
            new
        })
    }

    pub fn owner(&self, id: &str) -> InstanceResult<Option<String>> {
        self.load(|mut file| file.owners.remove(id))
    }

    pub fn set_owner(&self, id: &str, base: &str) -> InstanceResult<()> {
        self.update(|file| {
            file.owners.insert(id.to_owned(), base.to_owned());
            true
        })
    }

    pub fn status(&self, id: &str, keys: &[String]) -> InstanceResult<BTreeMap<String, bool>> {
        let stored = self.get(id)?;
        Ok(keys
            .iter()
            .map(|key| (key.clone(), stored_secret(&stored, key).is_some()))
            .collect())
    }
}
