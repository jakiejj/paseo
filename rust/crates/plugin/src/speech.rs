//! Speech engines for dictation and voice mode: turn detection (voice activity), speech-to-text
//! and text-to-speech. Mirrors the TS `SpeechToTextProvider`, `TextToSpeechProvider` and
//! `TurnDetectionProvider` (`packages/server/src/server/speech/`).
//!
//! An engine is named by the provider id the speech settings use (`"openai"`, `"local"`, ...).
//! The voice service picks one engine per site (voice turn detection, voice STT, voice TTS) from
//! the settings and asks it for that part. An engine that cannot serve a part with the given
//! settings (no key, no model) answers `Ok(None)`, and voice mode reports that part unavailable.
//! Audio in and out is PCM16 little-endian mono; the caller resamples to the rate a part asks for.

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

    /// Text-to-speech. `site` is `features.voiceMode.tts`.
    fn text_to_speech(&self, _site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn TextToSpeech>>> {
        Ok(None)
    }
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
    /// Transcribe one utterance of PCM16LE mono at [`SpeechToText::sample_rate`].
    async fn transcribe(
        &self,
        pcm16le: Vec<u8>,
        language: Option<&str>,
        prompt: Option<&str>,
    ) -> anyhow::Result<Transcript>;
}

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
    async fn synthesize(&self, text: &str) -> anyhow::Result<SpeechAudio>;
}

/// Turn boundaries a detector reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEvent {
    SpeechStarted,
    SpeechStopped,
}

pub trait TurnDetector: Send + Sync {
    fn id(&self) -> &str;
    /// The PCM rate a session's `push` expects.
    fn sample_rate(&self) -> u32;
    /// A detector for one voice session.
    fn session(&self) -> Box<dyn TurnDetection>;
}

/// Per-session voice activity state. `push` takes PCM16 samples at the detector's rate and
/// returns the turn boundaries they crossed, in order.
pub trait TurnDetection: Send {
    fn push(&mut self, samples: &[i16]) -> Vec<TurnEvent>;
    /// Forget the current turn (after speech stopped).
    fn reset(&mut self);
}
