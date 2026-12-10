//! The speech worker process (the TS `worker-runtime.ts`): runs the sherpa-onnx engines outside
//! the daemon, so a native crash or a slow model never stalls it. Reads [`Request`] lines on
//! stdin and writes [`Response`] lines on stdout.
//!
//! Voice activity runs on the reading thread, since each window takes well under a millisecond.
//! Transcription and synthesis each get a thread, so a long synthesis never holds up turn
//! detection. The worker keeps one speech-to-text and one text-to-speech model loaded and swaps
//! them when a request names another.

use std::io::{BufRead, Write};
use std::sync::{Arc, Mutex, mpsc};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;

use crate::protocol::{Op, Request, Response};

type Out = Arc<Mutex<std::io::Stdout>>;

fn send(out: &Out, id: u64, result: anyhow::Result<serde_json::Value>) {
    let resp = match result {
        Ok(v) => Response {
            id,
            result: Some(v),
            error: None,
        },
        Err(e) => Response {
            id,
            result: None,
            error: Some(format!("{e:#}")),
        },
    };
    let Ok(mut line) = serde_json::to_string(&resp) else {
        return;
    };
    line.push('\n');
    let mut out = out
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = out.write_all(line.as_bytes());
    let _ = out.flush();
}

#[cfg_attr(not(feature = "native"), allow(dead_code))]
pub(crate) fn pcm16(b64: &str) -> anyhow::Result<Vec<i16>> {
    let bytes = B64.decode(b64)?;
    Ok(bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect())
}

pub(crate) fn encode_pcm16(samples: &[i16]) -> String {
    let bytes: Vec<u8> = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
    B64.encode(bytes)
}

/// A queue served by one thread.
fn lane<F>(out: Out, mut handle: F) -> mpsc::Sender<(u64, Op)>
where
    F: FnMut(Op) -> anyhow::Result<serde_json::Value> + Send + 'static,
{
    let (tx, rx) = mpsc::channel::<(u64, Op)>();
    std::thread::spawn(move || {
        for (id, op) in rx {
            let r = handle(op);
            send(&out, id, r);
        }
    });
    tx
}

/// Run the worker until stdin closes.
pub fn run() -> anyhow::Result<()> {
    let out: Out = Arc::new(Mutex::new(std::io::stdout()));
    let mut engines = engine::Engines::default();
    let stt = {
        let mut stt = engine::SttSlot::default();
        lane(out.clone(), move |op| stt.handle(op))
    };
    let tts = {
        let mut tts = engine::TtsSlot::default();
        lane(out.clone(), move |op| tts.handle(op))
    };
    let stdin = std::io::stdin();
    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let req: Request = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                eprintln!("speech worker: bad request: {e}");
                continue;
            }
        };
        match req.op {
            Op::Load { model, model_dir } => {
                let lane = match crate::catalog::get(&model).map(|m| m.kind()) {
                    Some(crate::catalog::ModelKind::Tts) => &tts,
                    _ => &stt,
                };
                let _ = lane.send((req.id, Op::Load { model, model_dir }));
            }
            op @ Op::Transcribe { .. } => {
                let _ = stt.send((req.id, op));
            }
            op @ Op::Synthesize { .. } => {
                let _ = tts.send((req.id, op));
            }
            op => send(&out, req.id, engines.vad(op)),
        }
    }
    Ok(())
}

#[cfg(feature = "native")]
#[path = "native.rs"]
mod engine;

#[cfg(not(feature = "native"))]
mod engine {
    use crate::protocol::Op;

    const MISSING: &str = "local speech is not built into this daemon";

    // Not unit structs, so `default()` builds them the same way as the native ones.
    #[derive(Default)]
    pub struct Engines {
        _none: (),
    }
    #[derive(Default)]
    pub struct SttSlot {
        _none: (),
    }
    #[derive(Default)]
    pub struct TtsSlot {
        _none: (),
    }

    impl Engines {
        pub fn vad(&mut self, _op: Op) -> anyhow::Result<serde_json::Value> {
            anyhow::bail!(MISSING)
        }
    }
    impl SttSlot {
        pub fn handle(&mut self, _op: Op) -> anyhow::Result<serde_json::Value> {
            anyhow::bail!(MISSING)
        }
    }
    impl TtsSlot {
        pub fn handle(&mut self, _op: Op) -> anyhow::Result<serde_json::Value> {
            anyhow::bail!(MISSING)
        }
    }
}
