use std::io;
use std::sync::{mpsc as blocking, Mutex};
use std::thread;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;

use crate::{dial, Bridge, ByteStream, DialOptions};

const UPGRADE_TIMEOUT: Duration = Duration::from_secs(8);

type PendingWrite = (Message, oneshot::Sender<io::Result<()>>);

pub struct NativeSocket {
    close: watch::Sender<bool>,
    state: Mutex<State>,
    inbound: Mutex<mpsc::Receiver<io::Result<Message>>>,
}

struct State {
    outbound: mpsc::Sender<PendingWrite>,
    worker: Option<Worker>,
}

struct Worker {
    outbound: mpsc::Receiver<PendingWrite>,
    inbound: mpsc::Sender<io::Result<Message>>,
}

impl NativeSocket {
    pub fn new() -> Self {
        let (close, _) = watch::channel(false);
        let (outbound, pending_writes) = mpsc::channel(1);
        let (messages, inbound) = mpsc::channel(1);
        Self {
            close,
            state: Mutex::new(State {
                outbound,
                worker: Some(Worker {
                    outbound: pending_writes,
                    inbound: messages,
                }),
            }),
            inbound: Mutex::new(inbound),
        }
    }

    pub fn connect(&self, stream: impl ByteStream, options: DialOptions) -> io::Result<()> {
        let mut closing = self.close.subscribe();
        let mut state = self.state.lock().unwrap();
        let Some(worker) = state.worker.take() else {
            stream.close();
            return Err(closed());
        };
        if *closing.borrow() {
            stream.close();
            return Err(closed());
        }
        drop(state);

        let (ready, status) = blocking::sync_channel(1);
        thread::Builder::new()
            .name("paseo-et-websocket".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(error) => {
                        let _ = ready.send(Err(error));
                        return;
                    }
                };
                runtime.block_on(async move {
                    tokio::select! {
                        biased;
                        _ = closing.wait_for(|closed| *closed) => {}
                        _ = worker.run(stream, options, ready) => {}
                    }
                });
            })?;
        status.recv().unwrap_or_else(|_| Err(closed()))
    }

    pub fn send(&self, message: Message) -> io::Result<()> {
        let sender = {
            let state = self.state.lock().unwrap();
            if state.worker.is_some() || *self.close.borrow() {
                return Err(closed());
            }
            state.outbound.clone()
        };
        let (completion, result) = oneshot::channel();
        sender
            .blocking_send((message, completion))
            .map_err(|_| closed())?;
        result.blocking_recv().unwrap_or_else(|_| Err(closed()))
    }

    pub fn read(&self) -> io::Result<Option<Message>> {
        if self.state.lock().unwrap().worker.is_some() {
            return Err(closed());
        }
        self.inbound.lock().unwrap().blocking_recv().transpose()
    }

    pub fn close(&self) {
        self.close.send_replace(true);
        self.state.lock().unwrap().worker.take();
    }
}

impl Default for NativeSocket {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for NativeSocket {
    fn drop(&mut self) {
        self.close();
    }
}

impl Worker {
    async fn run(
        mut self,
        stream: impl ByteStream,
        options: DialOptions,
        ready: blocking::SyncSender<io::Result<()>>,
    ) {
        let opened = async {
            let bridge = Bridge::attach(stream)?;
            tokio::time::timeout(UPGRADE_TIMEOUT, dial(bridge, &options))
                .await
                .map_err(|_| {
                    io::Error::new(io::ErrorKind::TimedOut, "Paseo WebSocket upgrade timed out")
                })?
        }
        .await;
        let socket = match opened {
            Ok(socket) => socket,
            Err(error) => {
                let _ = ready.send(Err(error));
                return;
            }
        };
        if ready.send(Ok(())).is_err() {
            return;
        }

        let (mut sink, mut source) = socket.split();
        let write = async {
            while let Some((message, completion)) = self.outbound.recv().await {
                let result = sink.send(message).await.map_err(io::Error::other);
                let failed = result.is_err();
                let _ = completion.send(result);
                if failed {
                    return;
                }
            }
        };
        let read = async {
            while let Some(frame) = source.next().await {
                match frame {
                    Ok(message @ (Message::Text(_) | Message::Binary(_))) => {
                        if self.inbound.send(Ok(message)).await.is_err() {
                            return;
                        }
                    }
                    Ok(Message::Close(_)) => break,
                    Ok(_) => {}
                    Err(error) => {
                        let _ = self.inbound.send(Err(io::Error::other(error))).await;
                        break;
                    }
                }
            }
        };
        tokio::select! { _ = write => {} _ = read => {} }
    }
}

fn closed() -> io::Error {
    io::Error::new(
        io::ErrorKind::ConnectionAborted,
        "The Eternal Terminal connection is closed",
    )
}
