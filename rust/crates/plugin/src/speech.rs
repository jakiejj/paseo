//! Speech engines for dictation and voice mode: turn detection (voice activity), speech-to-text
//! and text-to-speech. Mirrors the TS `SpeechToTextProvider`, `TextToSpeechProvider` and
//! `TurnDetectionProvider` (`packages/server/src/server/speech/`).
//!
//! An engine is named by the provider id the speech settings use (`"openai"`, `"local"`, ...).
//! The voice service picks one engine per site (voice turn detection, voice STT, voice TTS) from
//! the settings and asks it for that part. An engine that cannot serve a part with the given
//! settings (no key, no model) answers `Ok(None)`, and voice mode reports that part unavailable.
//! Audio in and out is PCM16 little-endian mono; the caller resamples to the rate a part asks for.
//!
//! An engine that runs downloaded models (the built-in `local` one) also answers
//! [`SpeechEngine::models`] and [`SpeechEngine::model_for`]: voice mode then reports missing
//! models, downloads them in the background, and serves `speech.local_models.*` from it.

use std::sync::Arc;

use serde_json::Value;

/// One speech engine: any of the three parts, built from a settings site.
pub trait SpeechEngine: Send + Sync {
    /// The provider id in the speech settings (`features.voiceMode.stt.provider`).
    fn id(&self) -> &str;

    /// Voice activity detection for voice mode. `site` is `features.voiceMode.turnDetection`.
    fn turn_detector(&self, _site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn TurnDetector>>> {
        Ok(None)
    }

    /// Speech-to-text. `site` is `features.voiceMode.stt` (or `features.dictation.stt`).
    fn speech_to_text(&self, _site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn SpeechToText>>> {
        Ok(None)
    }

    /// Why text-to-speech with `site` can never work, when the engine knows (a service that ended).
    fn text_to_speech_gone(&self, _site: &SpeechSite) -> Option<&'static str> {
        None
    }

    /// Text-to-speech. `site` is `features.voiceMode.tts`.
    fn text_to_speech(&self, _site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn TextToSpeech>>> {
        Ok(None)
    }

    /// The downloadable models this engine runs, if it runs any.
    fn models(&self) -> Option<Arc<dyn SpeechModels>> {
        None
    }

    /// The model `part` would run with `site`, when it needs one from [`SpeechEngine::models`].
    fn model_for(&self, _part: SpeechPart, _site: &SpeechSite) -> Option<String> {
        None
    }
}

/// The three parts of voice mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpeechPart {
    TurnDetection,
    SpeechToText,
    TextToSpeech,
}

/// One downloadable model, as `speech.local_models.list` shows it (`LocalSpeechModel`).
#[derive(Debug, Clone, PartialEq)]
pub struct SpeechModel {
    pub id: String,
    /// [`SpeechPart::SpeechToText`] or [`SpeechPart::TextToSpeech`].
    pub part: SpeechPart,
    pub label: String,
    pub description: String,
    pub languages: Vec<String>,
    pub download_size_bytes: u64,
    /// The model a site uses when the settings name none.
    pub is_default: bool,
    pub state: ModelState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelState {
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

/// An engine's models directory: what is installed, downloads and deletes.
#[async_trait::async_trait]
pub trait SpeechModels: Send + Sync {
    /// Every model the engine can run, with its state.
    async fn list(&self) -> Vec<SpeechModel>;
    /// Whether `id` names a model for `part`.
    fn knows(&self, part: SpeechPart, id: &str) -> bool;
    /// The ids in `ids` that are not installed.
    async fn missing(&self, ids: &[String]) -> Vec<String>;
    /// Download and install `id`, or join its running download.
    async fn download(&self, id: &str) -> anyhow::Result<()>;
    /// Remove `id`. Refused while it downloads.
    async fn delete(&self, id: &str) -> anyhow::Result<()>;
}

/// One settings site as the engine sees it: the stored fields (camelCase, as in config.json)
/// with environment overrides applied, and the API key resolved from the secret store or the
/// environment. The key never appears in `fields`.
#[derive(Debug, Clone, Default)]
pub struct SpeechSite {
    pub fields: serde_json::Map<String, Value>,
    pub api_key: Option<String>,
}

impl SpeechSite {
    /// A trimmed, non-empty string field.
    pub fn str(&self, key: &str) -> Option<&str> {
        self.fields
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    pub fn f64(&self, key: &str) -> Option<f64> {
        self.fields.get(key).and_then(Value::as_f64)
    }
}

/// What a speech-to-text engine heard.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Transcript {
    pub text: String,
    pub language: Option<String>,
    /// Mean token log-probability, when the engine reports one.
    pub avg_logprob: Option<f64>,
    /// Likely non-speech; voice mode drops the text.
    pub low_confidence: bool,
}

#[async_trait::async_trait]
pub trait SpeechToText: Send + Sync {
    fn id(&self) -> &str;
    /// The PCM rate `transcribe` expects.
    fn sample_rate(&self) -> u32;
    /// Load what `transcribe` needs, so the first utterance is not slowed by it.
    async fn prepare(&self) -> anyhow::Result<()> {
        Ok(())
    }
    /// Transcribe one utterance of PCM16LE mono at [`SpeechToText::sample_rate`].
    async fn transcribe(
        &self,
        pcm16le: Vec<u8>,
        language: Option<&str>,
        prompt: Option<&str>,
    ) -> anyhow::Result<Transcript>;
    /// Transcribe a whole recording in the media format it was made in (`mime`, for example
    /// `audio/webm`). `None` when the engine takes PCM only.
    async fn transcribe_file(
        &self,
        _file: SpeechFile,
        _language: Option<&str>,
    ) -> anyhow::Result<Option<Transcript>> {
        Ok(None)
    }
}

/// A recording as a media file.
#[derive(Debug, Clone)]
pub struct SpeechFile {
    pub bytes: Vec<u8>,
    /// With the extension of its format, which services read the format from.
    pub name: String,
    pub mime: String,
}

/// A cloud engine turned a request away for its rate limit. Return it (inside `anyhow`) so voice
/// mode can tell the user and speak with its default engine instead.
#[derive(Debug, Clone)]
pub struct RateLimited {
    /// What to tell the user.
    pub message: String,
    /// How long the service asked to wait, when it said.
    pub retry_after: Option<std::time::Duration>,
}

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RateLimited {}

/// Synthesized speech for one segment of text.
#[derive(Debug, Clone, PartialEq)]
pub struct SpeechAudio {
    pub bytes: Vec<u8>,
    /// The `audio_output` format the app reads: `pcm` (24 kHz PCM16), `pcm;rate=N`, `mp3`, `wav`...
    pub format: String,
}

#[async_trait::async_trait]
pub trait TextToSpeech: Send + Sync {
    fn id(&self) -> &str;
    /// Load what `synthesize` needs, so the first reply is not slowed by it.
    async fn prepare(&self) -> anyhow::Result<()> {
        Ok(())
    }
    async fn synthesize(&self, text: &str) -> anyhow::Result<SpeechAudio>;
}

/// Turn boundaries a detector reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEvent {
    SpeechStarted,
    SpeechStopped,
}

#[async_trait::async_trait]
pub trait TurnDetector: Send + Sync {
    fn id(&self) -> &str;
    /// The PCM rate a session's `push` expects.
    fn sample_rate(&self) -> u32;
    /// A detector for one voice session.
    async fn session(&self) -> anyhow::Result<Box<dyn TurnDetection>>;
}

/// Per-session voice activity state. `push` takes PCM16 samples at the detector's rate and
/// returns the turn boundaries they crossed, in order.
#[async_trait::async_trait]
pub trait TurnDetection: Send {
    async fn push(&mut self, samples: &[i16]) -> anyhow::Result<Vec<TurnEvent>>;
    /// Forget the current turn (after speech stopped).
    async fn reset(&mut self) -> anyhow::Result<()>;
}
