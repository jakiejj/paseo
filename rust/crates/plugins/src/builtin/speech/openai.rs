//! The `openai` engine: speech-to-text and text-to-speech over the OpenAI audio API
//! (`openai/stt.ts`, `openai/tts.ts`). `baseUrl` points it at any compatible service.

use std::sync::Arc;

use paseo_plugin::{SpeechAudio, SpeechEngine, SpeechSite, SpeechToText, TextToSpeech, Transcript};
use serde::Deserialize;
use serde_json::json;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_STT_MODEL: &str = "whisper-1";
const DEFAULT_TTS_MODEL: &str = "tts-1";
const DEFAULT_VOICE: &str = "alloy";
const DEFAULT_CONFIDENCE_THRESHOLD: f64 = -3.0;
const STT_SAMPLE_RATE: u32 = 16_000;

pub struct OpenAiEngine {
    http: reqwest::Client,
}

impl OpenAiEngine {
    pub fn new(http: reqwest::Client) -> Self {
        Self { http }
    }
}

fn base_url(site: &SpeechSite) -> String {
    site.str("baseUrl")
        .unwrap_or(DEFAULT_BASE_URL)
        .trim_end_matches('/')
        .to_string()
}

impl SpeechEngine for OpenAiEngine {
    fn id(&self) -> &str {
        "openai"
    }

    fn speech_to_text(&self, site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn SpeechToText>>> {
        let Some(key) = site.api_key.clone().filter(|k| !k.trim().is_empty()) else {
            return Ok(None);
        };
        Ok(Some(Arc::new(OpenAiStt {
            http: self.http.clone(),
            url: format!("{}/audio/transcriptions", base_url(site)),
            key,
            model: site.str("model").unwrap_or(DEFAULT_STT_MODEL).to_string(),
            confidence_threshold: site
                .f64("confidenceThreshold")
                .unwrap_or(DEFAULT_CONFIDENCE_THRESHOLD),
        })))
    }

    fn text_to_speech(&self, site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn TextToSpeech>>> {
        let Some(key) = site.api_key.clone().filter(|k| !k.trim().is_empty()) else {
            return Ok(None);
        };
        Ok(Some(Arc::new(OpenAiTts {
            http: self.http.clone(),
            url: format!("{}/audio/speech", base_url(site)),
            key,
            model: site.str("model").unwrap_or(DEFAULT_TTS_MODEL).to_string(),
            voice: site.str("voice").unwrap_or(DEFAULT_VOICE).to_string(),
        })))
    }
}

struct OpenAiStt {
    http: reqwest::Client,
    url: String,
    key: String,
    model: String,
    confidence_threshold: f64,
}

#[derive(Deserialize)]
struct Logprob {
    logprob: f64,
}

#[derive(Deserialize)]
struct TranscriptionResponse {
    text: String,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    logprobs: Option<Vec<Logprob>>,
}

/// gpt-4o transcription models return token log-probabilities when asked.
fn supports_logprobs(model: &str) -> bool {
    matches!(model, "gpt-4o-transcribe" | "gpt-4o-mini-transcribe")
}

/// A PCM16 mono WAV file around `pcm`.
pub fn wav(pcm: &[u8], rate: u32) -> Vec<u8> {
    let len = u32::try_from(pcm.len()).unwrap_or(u32::MAX);
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&36u32.saturating_add(len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

#[async_trait::async_trait]
impl SpeechToText for OpenAiStt {
    fn id(&self) -> &str {
        "openai"
    }

    fn sample_rate(&self) -> u32 {
        STT_SAMPLE_RATE
    }

    async fn transcribe(
        &self,
        pcm16le: Vec<u8>,
        language: Option<&str>,
        prompt: Option<&str>,
    ) -> anyhow::Result<Transcript> {
        if pcm16le.is_empty() {
            return Ok(Transcript {
                low_confidence: true,
                language: language.map(str::to_string),
                ..Transcript::default()
            });
        }
        let part = reqwest::multipart::Part::bytes(wav(&pcm16le, STT_SAMPLE_RATE))
            .file_name("audio.wav")
            .mime_str("audio/wav")?;
        let mut form = reqwest::multipart::Form::new()
            .part("file", part)
            .text("model", self.model.clone())
            .text("response_format", "json");
        if let Some(l) = language {
            form = form.text("language", l.to_string());
        }
        if let Some(p) = prompt {
            form = form.text("prompt", p.to_string());
        }
        let logprobs = supports_logprobs(&self.model);
        if logprobs {
            form = form.text("include[]", "logprobs");
        }
        let resp = self
            .http
            .post(&self.url)
            .bearer_auth(&self.key)
            .multipart(form)
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("STT transcription failed: {e}"))?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            let snippet: String = body.chars().take(300).collect();
            anyhow::bail!("STT transcription failed: {status}: {snippet}");
        }
        let r: TranscriptionResponse = serde_json::from_str(&body)
            .map_err(|e| anyhow::anyhow!("STT transcription failed: bad response: {e}"))?;
        let avg_logprob = r
            .logprobs
            .filter(|l| logprobs && !l.is_empty())
            .map(|l| l.iter().map(|t| t.logprob).sum::<f64>() / l.len() as f64);
        Ok(Transcript {
            text: r.text,
            language: r.language,
            low_confidence: avg_logprob.is_some_and(|a| a < self.confidence_threshold),
            avg_logprob,
        })
    }
}

struct OpenAiTts {
    http: reqwest::Client,
    url: String,
    key: String,
    model: String,
    voice: String,
}

/// `pcm;rate=N` when the response names its rate; the app reads plain `pcm` as 24 kHz.
fn pcm_format(content_type: Option<&str>) -> String {
    let rate = content_type.and_then(|ct| {
        ct.split(';').find_map(|p| {
            let (k, v) = p.trim().split_once('=')?;
            matches!(k.trim(), "rate" | "samplerate" | "sample_rate")
                .then(|| v.trim().parse::<u32>().ok())
                .flatten()
        })
    });
    match rate {
        Some(r) => format!("pcm;rate={r}"),
        None => "pcm".into(),
    }
}

#[async_trait::async_trait]
impl TextToSpeech for OpenAiTts {
    fn id(&self) -> &str {
        "openai"
    }

    async fn synthesize(&self, text: &str) -> anyhow::Result<SpeechAudio> {
        if text.trim().is_empty() {
            anyhow::bail!("Cannot synthesize empty text");
        }
        let resp = self
            .http
            .post(&self.url)
            .bearer_auth(&self.key)
            .json(&json!({
                "model": self.model,
                "voice": self.voice,
                "input": text,
                "response_format": "pcm",
            }))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("TTS synthesis failed: {e}"))?;
        let status = resp.status();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let bytes = resp.bytes().await?;
        if !status.is_success() {
            let snippet: String = String::from_utf8_lossy(&bytes).chars().take(300).collect();
            anyhow::bail!("TTS synthesis failed: {status}: {snippet}");
        }
        Ok(SpeechAudio {
            bytes: bytes.to_vec(),
            format: pcm_format(content_type.as_deref()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn needs_a_key() -> anyhow::Result<()> {
        let e = OpenAiEngine::new(reqwest::Client::new());
        assert!(e.speech_to_text(&SpeechSite::default())?.is_none());
        assert!(e.text_to_speech(&SpeechSite::default())?.is_none());
        let site = SpeechSite {
            api_key: Some("sk".into()),
            ..SpeechSite::default()
        };
        assert!(e.speech_to_text(&site)?.is_some());
        assert!(e.text_to_speech(&site)?.is_some());
        Ok(())
    }

    #[test]
    fn pcm_rate_from_content_type() {
        assert_eq!(pcm_format(Some("audio/pcm;rate=24000")), "pcm;rate=24000");
        assert_eq!(pcm_format(Some("application/octet-stream")), "pcm");
        assert_eq!(pcm_format(None), "pcm");
    }

    #[test]
    fn wav_header() {
        let w = wav(&[1, 2, 3, 4], 16_000);
        assert_eq!(&w[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes([w[24], w[25], w[26], w[27]]), 16_000);
        assert_eq!(&w[44..], &[1, 2, 3, 4]);
    }
}
