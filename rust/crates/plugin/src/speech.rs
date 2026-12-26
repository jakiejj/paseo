use std::sync::Arc;

use serde_json::Value;

pub trait SpeechEngine: Send + Sync {
    fn id(&self) -> &str;

    fn turn_detector(&self, _site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn TurnDetector>>> {
        Ok(None)
    }

    fn speech_to_text(&self, _site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn SpeechToText>>> {
        Ok(None)
    }

    fn text_to_speech_gone(&self, _site: &SpeechSite) -> Option<&'static str> {
        None
    }

    fn text_to_speech(&self, _site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn TextToSpeech>>> {
        Ok(None)
    }

    fn models(&self) -> Option<Arc<dyn SpeechModels>> {
        None
    }

    fn model_for(&self, _part: SpeechPart, _site: &SpeechSite) -> Option<String> {
        None
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpeechPart {
    TurnDetection,
    SpeechToText,
    TextToSpeech,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpeechModel {
    pub id: String,
    pub part: SpeechPart,
    pub label: String,
    pub description: String,
    pub languages: Vec<String>,
    pub download_size_bytes: u64,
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

#[async_trait::async_trait]
pub trait SpeechModels: Send + Sync {
    async fn list(&self) -> Vec<SpeechModel>;
    fn knows(&self, part: SpeechPart, id: &str) -> bool;
    async fn missing(&self, ids: &[String]) -> Vec<String>;
    async fn download(&self, id: &str) -> anyhow::Result<()>;
    async fn delete(&self, id: &str) -> anyhow::Result<()>;
}

#[derive(Debug, Clone, Default)]
pub struct SpeechSite {
    pub fields: serde_json::Map<String, Value>,
    pub api_key: Option<String>,
}

impl SpeechSite {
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

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Transcript {
    pub text: String,
    pub language: Option<String>,
    pub avg_logprob: Option<f64>,
    pub low_confidence: bool,
}

#[async_trait::async_trait]
pub trait SpeechToText: Send + Sync {
    fn id(&self) -> &str;
    fn sample_rate(&self) -> u32;
    async fn prepare(&self) -> anyhow::Result<()> {
        Ok(())
    }
    async fn transcribe(
        &self,
        pcm16le: Vec<u8>,
        language: Option<&str>,
        prompt: Option<&str>,
    ) -> anyhow::Result<Transcript>;
    async fn transcribe_file(
        &self,
        _file: SpeechFile,
        _language: Option<&str>,
    ) -> anyhow::Result<Option<Transcript>> {
        Ok(None)
    }
}

#[derive(Debug, Clone)]
pub struct SpeechFile {
    pub bytes: Vec<u8>,
    pub name: String,
    pub mime: String,
}

#[derive(Debug, Clone)]
pub struct RateLimited {
    pub message: String,
    pub retry_after: Option<std::time::Duration>,
}

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RateLimited {}

#[derive(Debug, Clone, PartialEq)]
pub struct SpeechAudio {
    pub bytes: Vec<u8>,
    pub format: String,
}

#[async_trait::async_trait]
pub trait TextToSpeech: Send + Sync {
    fn id(&self) -> &str;
    async fn prepare(&self) -> anyhow::Result<()> {
        Ok(())
    }
    async fn synthesize(&self, text: &str) -> anyhow::Result<SpeechAudio>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnEvent {
    SpeechStarted,
    SpeechStopped,
}

#[async_trait::async_trait]
pub trait TurnDetector: Send + Sync {
    fn id(&self) -> &str;
    fn sample_rate(&self) -> u32;
    async fn session(&self) -> anyhow::Result<Box<dyn TurnDetection>>;
}

#[async_trait::async_trait]
pub trait TurnDetection: Send {
    async fn push(&mut self, samples: &[i16]) -> anyhow::Result<Vec<TurnEvent>>;
    async fn reset(&mut self) -> anyhow::Result<()>;
}
