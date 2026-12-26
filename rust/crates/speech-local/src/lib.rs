use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;

pub mod catalog;
pub mod client;
pub mod clip;
pub mod library;
pub mod protocol;
pub mod turn;
pub mod worker;

pub use client::{WorkerClient, WorkerCommand};
pub use library::{InstallState, ModelLibrary};
use protocol::{Op, SynthesizeResult, TranscribeResult, VadEvent, VadPushResult};

const SILERO_VAD: &[u8] = include_bytes!("../assets/silero_vad.onnx");

pub struct LocalSpeech {
    pub library: Arc<ModelLibrary>,
    worker: Arc<WorkerClient>,
    transcribing: tokio::sync::Mutex<()>,
    next_session: AtomicU64,
}

fn transcription_limit(samples: usize) -> Duration {
    Duration::from_secs(90 + 2 * samples as u64 / u64::from(turn::SAMPLE_RATE))
}

impl LocalSpeech {
    pub fn new(library: Arc<ModelLibrary>, worker: WorkerCommand) -> Arc<Self> {
        Arc::new(Self {
            library,
            worker: WorkerClient::new(worker),
            transcribing: tokio::sync::Mutex::new(()),
            next_session: AtomicU64::new(1),
        })
    }

    fn vad_model(&self) -> anyhow::Result<PathBuf> {
        let path = self.library.dir().join(".assets").join("silero_vad.onnx");
        let current = std::fs::metadata(&path).map(|m| m.len()).ok();
        if current != Some(SILERO_VAD.len() as u64) {
            write_atomic(&path, SILERO_VAD)?;
        }
        Ok(path)
    }

    fn model_dir(&self, id: &str) -> anyhow::Result<(String, String)> {
        let spec =
            catalog::get(id).ok_or_else(|| anyhow::anyhow!("Unknown local speech model: {id}"))?;
        Ok((
            spec.id.to_string(),
            self.library.model_dir(spec).to_string_lossy().into_owned(),
        ))
    }

    pub async fn load(&self, model: &str) -> anyhow::Result<()> {
        let (model, model_dir) = self.model_dir(model)?;
        self.worker.call(Op::Load { model, model_dir }).await?;
        Ok(())
    }

    pub async fn transcribe(&self, model: &str, pcm: &[i16]) -> anyhow::Result<TranscribeResult> {
        let (model, model_dir) = self.model_dir(model)?;
        let mut texts = Vec::new();
        let mut language = None;
        for piece in clip::pieces(pcm) {
            let op = Op::Transcribe {
                model: model.clone(),
                model_dir: model_dir.clone(),
                pcm: worker::encode_pcm16(piece),
            };
            let _turn = self.transcribing.lock().await;
            let limit = transcription_limit(piece.len());
            let v = self.worker.call_within(op, limit).await?;
            let heard: TranscribeResult = serde_json::from_value(v)?;
            if !heard.text.trim().is_empty() {
                texts.push(heard.text.trim().to_string());
            }
            language = language.or(heard.language);
        }
        Ok(TranscribeResult {
            text: texts.join(" "),
            language,
        })
    }

    pub async fn synthesize(
        &self,
        model: &str,
        text: &str,
        speaker_id: i32,
        speed: f32,
    ) -> anyhow::Result<(Vec<u8>, u32)> {
        let (model, model_dir) = self.model_dir(model)?;
        let v = self
            .worker
            .call(Op::Synthesize {
                model,
                model_dir,
                text: text.to_string(),
                speaker_id,
                speed,
            })
            .await?;
        let r: SynthesizeResult = serde_json::from_value(v)?;
        Ok((B64.decode(r.pcm)?, r.sample_rate))
    }

    pub async fn vad_session(self: &Arc<Self>) -> anyhow::Result<VadSession> {
        let vad_model = self.vad_model()?.to_string_lossy().into_owned();
        let id = format!("vad-{}", self.next_session.fetch_add(1, Ordering::Relaxed));
        self.worker
            .call(Op::VadCreate {
                session: id.clone(),
                vad_model,
            })
            .await?;
        Ok(VadSession {
            id,
            worker: self.worker.clone(),
        })
    }
}

pub struct VadSession {
    id: String,
    worker: Arc<WorkerClient>,
}

impl VadSession {
    pub async fn push(&self, pcm: &[i16]) -> anyhow::Result<Vec<VadEvent>> {
        let v = self
            .worker
            .call(Op::VadPush {
                session: self.id.clone(),
                pcm: worker::encode_pcm16(pcm),
            })
            .await?;
        let r: VadPushResult = serde_json::from_value(v)?;
        Ok(r.events)
    }

    pub async fn reset(&self) -> anyhow::Result<()> {
        self.worker
            .call(Op::VadReset {
                session: self.id.clone(),
            })
            .await?;
        Ok(())
    }
}

impl Drop for VadSession {
    fn drop(&mut self) {
        let (worker, session) = (self.worker.clone(), self.id.clone());
        if let Ok(rt) = tokio::runtime::Handle::try_current() {
            rt.spawn(async move {
                let _ = worker.call(Op::VadClose { session }).await;
            });
        }
    }
}

fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("tmp-{}", std::process::id()));
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}
