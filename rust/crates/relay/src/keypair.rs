//! The daemon's static relay key: a port of `packages/server/src/server/daemon-keypair.ts`.

use std::fmt;
use std::fs::OpenOptions;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use rand::TryRngCore;
use rand::rngs::OsRng;
use serde::{Deserialize, Serialize};

use crate::noise::{self, KEY_BYTES};

const KEYPAIR_FILENAME: &str = "relay-keypair.json";
const KEYPAIR_VERSION: u32 = 2;

/// This daemon's static X25519 identity. A client learns the public key from
/// its pairing offer and refuses any other daemon.
pub struct DaemonKeypair {
    public: [u8; KEY_BYTES],
    secret: [u8; KEY_BYTES],
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StoredKeypair {
    v: u32,
    #[serde(rename = "publicKeyB64")]
    public_key_b64: String,
    #[serde(rename = "secretKeyB64")]
    secret_key_b64: String,
}

impl DaemonKeypair {
    /// Load `<home>/relay-keypair.json`, or create it. As in TypeScript, a file
    /// that holds no valid key is replaced. A file that can't be read is an
    /// error, because replacing it would unpair every client.
    pub fn load_or_create(home: &Path) -> Result<Self> {
        let path = home.join(KEYPAIR_FILENAME);
        match std::fs::read(&path) {
            Ok(raw) => {
                restrict(&path);
                match Self::from_stored(&raw) {
                    Ok(keypair) => return Ok(keypair),
                    Err(error) => tracing::warn!(
                        %error, path = %path.display(),
                        "Failed to load relay keypair, regenerating"
                    ),
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("reading {}", path.display()));
            }
        }
        let keypair = Self::generate()?;
        keypair
            .save(&path)
            .with_context(|| format!("writing {}", path.display()))?;
        Ok(keypair)
    }

    /// A fresh key that is not stored anywhere.
    pub fn generate() -> Result<Self> {
        let mut secret = [0u8; KEY_BYTES];
        OsRng
            .try_fill_bytes(&mut secret)
            .context("no secure random source")?;
        let public = noise::public_key(&secret)?;
        Ok(Self { public, secret })
    }

    /// Standard padded base64, as pairing offers carry it.
    pub fn public_key_b64(&self) -> String {
        STANDARD.encode(self.public)
    }

    pub(crate) fn secret(&self) -> &[u8; KEY_BYTES] {
        &self.secret
    }

    // Parse errors here never quote the file, which holds the secret.
    fn from_stored(raw: &[u8]) -> Result<Self> {
        let Ok(stored) = serde_json::from_slice::<StoredKeypair>(raw) else {
            bail!("not a keypair file");
        };
        if stored.v != KEYPAIR_VERSION {
            bail!("unsupported keypair version {}", stored.v);
        }
        let public = import_public_key(&stored.public_key_b64)?;
        let secret: [u8; KEY_BYTES] = STANDARD
            .decode(&stored.secret_key_b64)
            .ok()
            .and_then(|bytes| bytes.try_into().ok())
            .context("Invalid secret key")?;
        if noise::public_key(&secret)? != public {
            bail!("public key does not match the secret key");
        }
        Ok(Self { public, secret })
    }

    fn save(&self, path: &Path) -> Result<()> {
        let stored = StoredKeypair {
            v: KEYPAIR_VERSION,
            public_key_b64: self.public_key_b64(),
            secret_key_b64: STANDARD.encode(self.secret),
        };
        let mut json = serde_json::to_vec_pretty(&stored)?;
        json.push(b'\n');
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // Renaming onto a symlink replaces the link, so write to the file it points at.
        let destination = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
        let temporary = temporary_path(&destination);
        let written = write_new_private(&temporary, &json)
            .and_then(|()| std::fs::rename(&temporary, &destination));
        if written.is_err() {
            let _ = std::fs::remove_file(&temporary);
        }
        Ok(written?)
    }
}

impl fmt::Debug for DaemonKeypair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DaemonKeypair")
            .field("public", &self.public_key_b64())
            .finish_non_exhaustive()
    }
}

/// Strict: standard alphabet, padded, canonical, 32 bytes.
pub(crate) fn import_public_key(base64: &str) -> Result<[u8; KEY_BYTES]> {
    let Ok(bytes) = STANDARD.decode(base64) else {
        bail!("Invalid public key encoding");
    };
    bytes
        .try_into()
        .ok()
        .with_context(|| format!("Invalid public key length (expected {KEY_BYTES})"))
}

fn temporary_path(destination: &Path) -> PathBuf {
    destination.with_file_name(format!(
        ".{KEYPAIR_FILENAME}.{}.{:016x}",
        std::process::id(),
        rand::random::<u64>()
    ))
}

fn write_new_private(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(path)?;
    file.write_all(contents)?;
    file.sync_all()
}

/// Best effort: some filesystems have no permissions.
fn restrict(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    let _ = path;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn creates_once_then_loads_the_same_private_file() -> Result<()> {
        let home = tempfile::tempdir()?;
        let created = DaemonKeypair::load_or_create(home.path())?;
        let path = home.path().join(KEYPAIR_FILENAME);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path)?.permissions().mode() & 0o777,
                0o600
            );
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        }
        let loaded = DaemonKeypair::load_or_create(home.path())?;
        assert_eq!(created.public_key_b64(), loaded.public_key_b64());
        assert_eq!(created.secret, loaded.secret);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path)?.permissions().mode() & 0o777,
                0o600
            );
        }
        assert_eq!(std::fs::read_dir(home.path())?.count(), 1);
        assert!(!format!("{created:?}").contains(&STANDARD.encode(created.secret)));
        Ok(())
    }

    #[test]
    fn replaces_a_file_that_holds_no_valid_key() -> Result<()> {
        let home = tempfile::tempdir()?;
        let path = home.path().join(KEYPAIR_FILENAME);
        let valid = DaemonKeypair::generate()?;
        let other = DaemonKeypair::generate()?;
        let mismatched = serde_json::json!({
            "v": 2,
            "publicKeyB64": other.public_key_b64(),
            "secretKeyB64": STANDARD.encode(valid.secret),
        });
        for bad in ["", "{}", "not json", &mismatched.to_string()] {
            std::fs::write(&path, bad)?;
            let created = DaemonKeypair::load_or_create(home.path())?;
            let loaded = DaemonKeypair::load_or_create(home.path())?;
            assert_eq!(created.public_key_b64(), loaded.public_key_b64());
        }
        Ok(())
    }

    #[test]
    fn keeps_an_unreadable_file() -> Result<()> {
        let home = tempfile::tempdir()?;
        std::fs::create_dir(home.path().join(KEYPAIR_FILENAME))?;
        assert!(DaemonKeypair::load_or_create(home.path()).is_err());
        Ok(())
    }
}
