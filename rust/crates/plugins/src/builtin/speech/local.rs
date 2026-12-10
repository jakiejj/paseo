//! The `local` engine (the TS `providers/local/`): Silero turn detection, and offline
//! speech-to-text and text-to-speech from the sherpa-onnx models in the models directory. The
//! models run in the speech worker process (`paseo-speech-local`); nothing here needs a key.
//!
//! Site fields, as in TS: `model` picks the catalog model (default Parakeet v2 for speech-to-text,
//! Kokoro for text-to-speech), and text-to-speech reads `speakerId` and `speed`.

use std::sync::Arc;

use paseo_plugin::{
    ModelState, SpeechAudio, SpeechEngine, SpeechModel, SpeechModels, SpeechPart, SpeechSite,
    SpeechToText, TextToSpeech, Transcript, TurnDetection, TurnDetector, TurnEvent,
};
use paseo_speech_local::catalog::{self, ModelKind};
use paseo_speech_local::protocol::VadEvent;
use paseo_speech_local::{InstallState, LocalSpeech, VadSession, turn};

pub struct LocalEngine {
    speech: Arc<LocalSpeech>,
}

impl LocalEngine {
    pub fn new(speech: Arc<LocalSpeech>) -> Self {
        Self { speech }
    }
}

fn kind(part: SpeechPart) -> Option<ModelKind> {
    match part {
        SpeechPart::SpeechToText => Some(ModelKind::Stt),
        SpeechPart::TextToSpeech => Some(ModelKind::Tts),
        SpeechPart::TurnDetection => None,
    }
}

/// The catalog model a site names, or the default for its kind.
fn site_model(site: &SpeechSite, kind: ModelKind) -> anyhow::Result<&'static str> {
    match site.str("model") {
        None => Ok(catalog::default_model(kind).id),
        Some(id) => catalog::get_kind(id, kind)
            .map(|m| m.id)
            .ok_or_else(|| anyhow::anyhow!("Unknown local speech model: {id}")),
    }
}

impl SpeechEngine for LocalEngine {
    fn id(&self) -> &str {
        "local"
    }

    fn turn_detector(&self, _site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn TurnDetector>>> {
        Ok(Some(Arc::new(SileroVad {
            speech: self.speech.clone(),
        })))
    }

    fn speech_to_text(&self, site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn SpeechToText>>> {
        Ok(Some(Arc::new(LocalStt {
            speech: self.speech.clone(),
            model: site_model(site, ModelKind::Stt)?,
        })))
    }

    fn text_to_speech(&self, site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn TextToSpeech>>> {
        Ok(Some(Arc::new(LocalTts {
            speech: self.speech.clone(),
            model: site_model(site, ModelKind::Tts)?,
            speaker_id: site.f64("speakerId").map_or(0, |v| v as i32),
            speed: site.f64("speed").map_or(1.0, |v| v as f32),
        })))
    }

    fn models(&self) -> Option<Arc<dyn SpeechModels>> {
        Some(Arc::new(LocalModels {
            speech: self.speech.clone(),
        }))
    }

    fn model_for(&self, part: SpeechPart, site: &SpeechSite) -> Option<String> {
        site_model(site, kind(part)?).ok().map(str::to_string)
    }
}

struct SileroVad {
    speech: Arc<LocalSpeech>,
}

#[async_trait::async_trait]
impl TurnDetector for SileroVad {
    fn id(&self) -> &str {
        "local"
    }

    fn sample_rate(&self) -> u32 {
        turn::SAMPLE_RATE
    }

    async fn session(&self) -> anyhow::Result<Box<dyn TurnDetection>> {
        Ok(Box::new(SileroSession(self.speech.vad_session().await?)))
    }
}

struct SileroSession(VadSession);

#[async_trait::async_trait]
impl TurnDetection for SileroSession {
    async fn push(&mut self, samples: &[i16]) -> anyhow::Result<Vec<TurnEvent>> {
        Ok(self
            .0
            .push(samples)
            .await?
            .into_iter()
            .map(|e| match e {
                VadEvent::SpeechStarted => TurnEvent::SpeechStarted,
                VadEvent::SpeechStopped => TurnEvent::SpeechStopped,
            })
            .collect())
    }

    async fn reset(&mut self) -> anyhow::Result<()> {
        self.0.reset().await
    }
}

struct LocalStt {
    speech: Arc<LocalSpeech>,
    model: &'static str,
}

#[async_trait::async_trait]
impl SpeechToText for LocalStt {
    fn id(&self) -> &str {
        "local"
    }

    fn sample_rate(&self) -> u32 {
        turn::SAMPLE_RATE
    }

    async fn prepare(&self) -> anyhow::Result<()> {
        self.speech.load(self.model).await
    }

    async fn transcribe(
        &self,
        pcm16le: Vec<u8>,
        language: Option<&str>,
        _prompt: Option<&str>,
    ) -> anyhow::Result<Transcript> {
        let samples: Vec<i16> = pcm16le
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b))
            .collect();
        let heard = self.speech.transcribe(self.model, &samples).await?;
        let text = heard.text.trim().to_string();
        Ok(Transcript {
            low_confidence: text.is_empty(),
            language: heard.language.or_else(|| language.map(str::to_string)),
            avg_logprob: None,
            text,
        })
    }
}

struct LocalTts {
    speech: Arc<LocalSpeech>,
    model: &'static str,
    speaker_id: i32,
    speed: f32,
}

#[async_trait::async_trait]
impl TextToSpeech for LocalTts {
    fn id(&self) -> &str {
        "local"
    }

    async fn prepare(&self) -> anyhow::Result<()> {
        self.speech.load(self.model).await
    }

    async fn synthesize(&self, text: &str) -> anyhow::Result<SpeechAudio> {
        if text.trim().is_empty() {
            anyhow::bail!("Cannot synthesize empty text");
        }
        let (bytes, rate) = self
            .speech
            .synthesize(self.model, text, self.speaker_id, self.speed)
            .await?;
        Ok(SpeechAudio {
            bytes,
            format: format!("pcm;rate={rate}"),
        })
    }
}

struct LocalModels {
    speech: Arc<LocalSpeech>,
}

fn state(s: InstallState) -> ModelState {
    match s {
        InstallState::Installed => ModelState::Installed,
        InstallState::NotInstalled => ModelState::NotInstalled,
        InstallState::Downloading {
            received_bytes,
            total_bytes,
        } => ModelState::Downloading {
            received_bytes,
            total_bytes,
        },
        InstallState::Extracting => ModelState::Extracting,
        InstallState::Failed { error } => ModelState::Failed { error },
    }
}

#[async_trait::async_trait]
impl SpeechModels for LocalModels {
    async fn list(&self) -> Vec<SpeechModel> {
        self.speech
            .library
            .list()
            .await
            .into_iter()
            .map(|(spec, s)| SpeechModel {
                id: spec.id.into(),
                part: match spec.kind() {
                    ModelKind::Stt => SpeechPart::SpeechToText,
                    ModelKind::Tts => SpeechPart::TextToSpeech,
                },
                label: spec.label.into(),
                description: spec.description.into(),
                languages: spec.languages.iter().map(|l| (*l).to_string()).collect(),
                download_size_bytes: spec.download_size_bytes,
                is_default: spec.is_default,
                state: state(s),
            })
            .collect()
    }

    fn knows(&self, part: SpeechPart, id: &str) -> bool {
        kind(part).is_some_and(|k| catalog::get_kind(id, k).is_some())
    }

    async fn missing(&self, ids: &[String]) -> Vec<String> {
        self.speech.library.missing(ids).await
    }

    async fn download(&self, id: &str) -> anyhow::Result<()> {
        self.speech.library.download(id).await.map(|_| ())
    }

    async fn delete(&self, id: &str) -> anyhow::Result<()> {
        self.speech.library.delete(id).await
    }
}
