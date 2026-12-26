use std::io::{self, Read};
use std::os::fd::{AsRawFd, RawFd};

use filedescriptor::{FileDescriptor, POLLERR, POLLHUP, POLLIN, pollfd};

struct Raw(RawFd);

impl AsRawFd for Raw {
    fn as_raw_fd(&self) -> RawFd {
        self.0
    }
}

pub fn dup(fd: RawFd) -> io::Result<FileDescriptor> {
    FileDescriptor::dup(&Raw(fd)).map_err(io::Error::other)
}

pub fn pump(mut src: FileDescriptor, stop: FileDescriptor, mut f: impl FnMut(&[u8])) {
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let mut fds = [
            pollfd {
                fd: src.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            },
            pollfd {
                fd: stop.as_raw_fd(),
                events: POLLIN,
                revents: 0,
            },
        ];
        match filedescriptor::poll(&mut fds, None) {
            Ok(_) => {}
            Err(filedescriptor::Error::Poll(e)) if e.kind() == io::ErrorKind::Interrupted => {
                continue;
            }
            Err(e) => {
                tracing::warn!("poll pty: {e}");
                break;
            }
        }
        if fds[1].revents != 0 {
            break;
        }
        if fds[0].revents & (POLLIN | POLLHUP | POLLERR) == 0 {
            continue;
        }
        match src.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => f(&buf[..n]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use filedescriptor::Pipe;
    use std::io::Write;
    use std::time::Duration;

    #[test]
    fn stops_while_the_source_stays_open() -> anyhow::Result<()> {
        let mut src = Pipe::new()?;
        let stop = Pipe::new()?;
        let (tx, rx) = std::sync::mpsc::channel::<Vec<u8>>();
        let (done_tx, done) = std::sync::mpsc::channel::<()>();
        let read_end = src.read;
        std::thread::spawn(move || {
            pump(read_end, stop.read, |b| drop(tx.send(b.to_vec())));
            let _ = done_tx.send(());
        });
        src.write.write_all(b"hi")?;
        assert_eq!(rx.recv_timeout(Duration::from_secs(5))?, b"hi");
        drop(stop.write);
        assert!(
            done.recv_timeout(Duration::from_secs(5)).is_ok(),
            "reader did not stop"
        );
        drop(src.write);
        Ok(())
    }
}
