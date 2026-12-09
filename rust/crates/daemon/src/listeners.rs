//! The daemon's listening sockets (`[server] listen` and the local socket).
//!
//! The process owns them, not one run of the daemon: `daemon run` opens them
//! once and every run serves on clones. An upgrade handover (see
//! [`crate::upgrade`]) sends them to the candidate daemon over the control
//! socket (`SCM_RIGHTS`) and keeps its own copies while it stands by. The
//! kernel queues connections in the backlog while no process accepts, so
//! clients see their connection close and reconnect, never a refused port.

use std::net::TcpListener;
use std::path::{Path, PathBuf};

use paseo_core::config::Config;

pub struct Listeners {
    /// By the address as `[server] listen` writes it.
    tcp: Vec<(String, TcpListener)>,
    #[cfg(unix)]
    unix: Option<std::os::unix::net::UnixListener>,
    unix_path: PathBuf,
}

/// Clones for one run of the daemon, already non-blocking.
pub struct RunListeners {
    pub tcp: Vec<tokio::net::TcpListener>,
    #[cfg(unix)]
    pub unix: Option<tokio::net::UnixListener>,
}

/// Sockets received from the daemon handing over.
#[derive(Default)]
pub struct Received {
    #[cfg(unix)]
    pub tcp: Vec<(String, std::os::fd::OwnedFd)>,
    #[cfg(unix)]
    pub unix: Option<std::os::fd::OwnedFd>,
}

impl Listeners {
    /// The `received` sockets that `config` still listens on, and freshly
    /// bound ones for the rest.
    pub fn open(config: &Config, received: Received) -> anyhow::Result<Self> {
        let unix_path = config.home.join(paseo_core::server::SOCKET_FILE);
        #[cfg(unix)]
        let mut inherited: Vec<(String, TcpListener)> = received
            .tcp
            .into_iter()
            .map(|(a, fd)| (a, TcpListener::from(fd)))
            .collect();
        #[cfg(not(unix))]
        let mut inherited: Vec<(String, TcpListener)> = {
            let _ = received;
            Vec::new()
        };
        let mut tcp = Vec::new();
        for addr in config.server.listen.addrs() {
            let l = match inherited.iter().position(|(a, _)| a == addr) {
                Some(i) => inherited.swap_remove(i).1,
                None => {
                    use anyhow::Context as _;
                    TcpListener::bind(addr.as_str()).with_context(|| format!("listen on {addr}"))?
                }
            };
            tcp.push((addr.clone(), l));
        }
        #[cfg(unix)]
        let unix = match received.unix {
            // The file is gone if something removed it meanwhile; then the
            // inherited socket is unreachable and a fresh one is bound.
            Some(fd) if unix_path.exists() => Some(std::os::unix::net::UnixListener::from(fd)),
            _ => bind_unix(&unix_path),
        };
        Ok(Self {
            tcp,
            #[cfg(unix)]
            unix,
            unix_path,
        })
    }

    /// Non-blocking clones for one run; this set keeps the originals open.
    pub fn for_run(&self) -> anyhow::Result<RunListeners> {
        let mut tcp = Vec::new();
        for (_, l) in &self.tcp {
            let c = l.try_clone()?;
            c.set_nonblocking(true)?;
            tcp.push(tokio::net::TcpListener::from_std(c)?);
        }
        #[cfg(unix)]
        let unix = match &self.unix {
            Some(l) => {
                let c = l.try_clone()?;
                c.set_nonblocking(true)?;
                Some(tokio::net::UnixListener::from_std(c)?)
            }
            None => None,
        };
        Ok(RunListeners {
            tcp,
            #[cfg(unix)]
            unix,
        })
    }

    /// The TCP addresses as `[server] listen` writes them, for the pidfile.
    #[cfg(unix)]
    pub fn listen(&self) -> String {
        let addrs: Vec<&str> = self.tcp.iter().map(|(a, _)| a.as_str()).collect();
        addrs.join(",")
    }

    /// What to send the next daemon: each TCP listener's address, whether
    /// the local socket is among them, and the descriptors in that order.
    #[cfg(unix)]
    pub fn for_handover(&self) -> (Vec<String>, bool, Vec<std::os::fd::BorrowedFd<'_>>) {
        use std::os::fd::AsFd;
        let mut fds: Vec<_> = self.tcp.iter().map(|(_, l)| l.as_fd()).collect();
        let addrs = self.tcp.iter().map(|(a, _)| a.clone()).collect();
        if let Some(l) = &self.unix {
            fds.push(l.as_fd());
        }
        (addrs, self.unix.is_some(), fds)
    }

    /// At the final exit of the process that owns the local socket.
    pub fn remove_socket_file(&self) {
        let _ = std::fs::remove_file(&self.unix_path);
    }
}

/// Bind the local socket 0600, replacing a stale file. `None` (with a
/// warning) when another daemon answers on it or binding fails: the CLI then
/// falls back to TCP and a token.
#[cfg(unix)]
fn bind_unix(path: &Path) -> Option<std::os::unix::net::UnixListener> {
    if path.exists() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            tracing::warn!(
                "local socket {} is in use by another daemon",
                path.display()
            );
            return None;
        }
        let _ = std::fs::remove_file(path);
    }
    match std::os::unix::net::UnixListener::bind(path) {
        Ok(l) => {
            if let Err(e) = paseo_core::fsutil::restrict(path, 0o600) {
                tracing::warn!("local socket {}: {e}", path.display());
                return None;
            }
            Some(l)
        }
        Err(e) => {
            tracing::warn!("local socket {}: {e}", path.display());
            None
        }
    }
}

#[cfg(not(unix))]
#[allow(dead_code)]
fn bind_unix(_: &Path) -> Option<()> {
    None
}
