//! The `openai` engine: speech-to-text and text-to-speech over the OpenAI audio API
//! (`openai/stt.ts`, `openai/tts.ts`). `baseUrl` points it at any compatible service.

use std::sync::Arc;

use paseo_plugin::{
    SpeechAudio, SpeechEngine, SpeechFile, SpeechSite, SpeechToText, TextToSpeech, Transcript,
    openai_endpoint,
};
use serde::Deserialize;
use serde_json::json;

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_STT_MODEL: &str = "gpt-transcribe";
/// For services that speak OpenAI's protocol.
const DEFAULT_CUSTOM_STT_MODEL: &str = "whisper-1";
/// OpenAI ends its own text-to-speech; services that speak its protocol keep working.
const TTS_DISCONTINUED: &str = "OpenAI discontinued Text-to-Speech on Jan 6, 2027. Switch to Local or set an OpenAI-compatible server URL.";
const DEFAULT_TTS_MODEL: &str = "tts-1";
const DEFAULT_VOICE: &str = "alloy";
const DEFAULT_CONFIDENCE_THRESHOLD: f64 = -3.0;
const STT_SAMPLE_RATE: u32 = 16_000;
const REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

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

fn official(site: &SpeechSite) -> bool {
    openai_endpoint::is_official(site.str("baseUrl"))
}

fn api_key(site: &SpeechSite) -> Option<String> {
    site.api_key.clone().filter(|k| !k.trim().is_empty())
}

/// OpenAI retires these; a site that names one gets the model that replaces them
/// (`isRetiringOpenAiSttModel`).
fn is_retiring(model: &str) -> bool {
    model == "whisper-1"
        || ["gpt-4o-transcribe", "gpt-4o-mini-transcribe"]
            .iter()
            .any(|m| is_model_or_variant(model, m))
}

fn is_model_or_variant(model: &str, base: &str) -> bool {
    model
        .strip_prefix(base)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

fn is_gpt_transcribe(model: &str) -> bool {
    is_model_or_variant(model, "gpt-transcribe")
}

fn stt_model(site: &SpeechSite) -> &str {
    match (site.str("model"), official(site)) {
        (Some(model), true) if is_retiring(model) => DEFAULT_STT_MODEL,
        (Some(model), _) => model,
        (None, true) => DEFAULT_STT_MODEL,
        (None, false) => DEFAULT_CUSTOM_STT_MODEL,
    }
}

/// `de-AT` as `de`; nothing for `auto`.
fn iso639(language: &str) -> Option<String> {
    let language = language.trim();
    let primary = language.split(['-', '_']).next().unwrap_or_default();
    (!primary.is_empty() && !language.eq_ignore_ascii_case("auto"))
        .then(|| primary.to_ascii_lowercase())
}

/// Below this peak a clip is silence and stays as it is.
const SILENCE_PEAK: u16 = 300;
/// Quiet speech is raised toward this peak, by at most `MAX_GAIN` (`normalizePcm16lePeakGain`).
const TARGET_PEAK: f64 = 0.6;
const MAX_GAIN: f64 = 50.0;

fn raise_quiet_speech(mut pcm16le: Vec<u8>) -> Vec<u8> {
    let (samples, _) = pcm16le.as_chunks_mut::<2>();
    let peak = samples
        .iter()
        .map(|s| i16::from_le_bytes(*s).unsigned_abs())
        .max()
        .unwrap_or(0);
    let level = f64::from(peak) / 32768.0;
    if peak < SILENCE_PEAK || level >= TARGET_PEAK {
        return pcm16le;
    }
    let gain = (TARGET_PEAK / level).min(MAX_GAIN);
    for s in samples {
        *s = ((f64::from(i16::from_le_bytes(*s)) * gain).round() as i16).to_le_bytes();
    }
    pcm16le
}

/// OpenAI refuses a clip under about 0.1 s, which holds no words.
fn is_too_short(error: &str) -> bool {
    let error = error.to_ascii_lowercase();
    error.contains("audio file is too short") || error.contains("minimum audio length")
}

impl SpeechEngine for OpenAiEngine {
    fn id(&self) -> &str {
        "openai"
    }

    fn speech_to_text(&self, site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn SpeechToText>>> {
        let key = api_key(site);
        if key.is_none() && official(site) {
            return Ok(None);
        }
        Ok(Some(Arc::new(OpenAiStt {
            http: self.http.clone(),
            url: format!("{}/audio/transcriptions", base_url(site)),
            key,
            model: stt_model(site).to_string(),
            confidence_threshold: site
                .f64("confidenceThreshold")
                .unwrap_or(DEFAULT_CONFIDENCE_THRESHOLD),
        })))
    }

    fn text_to_speech_gone(&self, site: &SpeechSite) -> Option<&'static str> {
        official(site).then_some(TTS_DISCONTINUED)
    }

    fn text_to_speech(&self, site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn TextToSpeech>>> {
        if self.text_to_speech_gone(site).is_some() {
            return Ok(None);
        }
        Ok(Some(Arc::new(OpenAiTts {
            http: self.http.clone(),
            url: format!("{}/audio/speech", base_url(site)),
            key: api_key(site),
            model: site.str("model").unwrap_or(DEFAULT_TTS_MODEL).to_string(),
            voice: site.str("voice").unwrap_or(DEFAULT_VOICE).to_string(),
        })))
    }
}

struct OpenAiStt {
    http: reqwest::Client,
    url: String,
    /// A compatible service may need none.
    key: Option<String>,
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
    /// What `gpt-transcribe` heard, in place of `language`.
    #[serde(default)]
    languages: Vec<HeardLanguage>,
    #[serde(default)]
    logprobs: Option<Vec<Logprob>>,
}

#[derive(Deserialize)]
struct HeardLanguage {
    #[serde(default)]
    code: String,
}

/// OpenAI's transcription models return token log-probabilities when asked.
fn supports_logprobs(model: &str) -> bool {
    is_gpt_transcribe(model) || matches!(model, "gpt-4o-transcribe" | "gpt-4o-mini-transcribe")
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
        let file = SpeechFile {
            bytes: wav(&raise_quiet_speech(pcm16le), STT_SAMPLE_RATE),
            name: "audio.wav".into(),
            mime: "audio/wav".into(),
        };
        self.post(file, language, prompt).await
    }

    async fn transcribe_file(
        &self,
        file: SpeechFile,
        language: Option<&str>,
    ) -> anyhow::Result<Option<Transcript>> {
        self.post(file, language, None).await.map(Some)
    }
}

impl OpenAiStt {
    async fn post(
        &self,
        file: SpeechFile,
        language: Option<&str>,
        prompt: Option<&str>,
    ) -> anyhow::Result<Transcript> {
        // A long recording takes longer to send and to transcribe than the client's own limit.
        let timeout = REQUEST_TIMEOUT
            + std::time::Duration::from_secs(
                file.bytes.len() as u64 / (2 * 2 * u64::from(STT_SAMPLE_RATE)),
            );
        let part = reqwest::multipart::Part::bytes(file.bytes)
            .file_name(file.name)
            .mime_str(&file.mime)?;
        let mut form = reqwest::multipart::Form::new()
            .part("file", part)
            .text("model", self.model.clone())
            .text("response_format", "json");
        if let Some(l) = language.and_then(iso639) {
            let field = match is_gpt_transcribe(&self.model) {
                true => "languages[]",
                false => "language",
            };
            form = form.text(field, l);
        }
        if let Some(p) = prompt {
            form = form.text("prompt", p.to_string());
        }
        let logprobs = supports_logprobs(&self.model);
        if logprobs {
            form = form.text("include[]", "logprobs");
        }
        let mut request = self.http.post(&self.url).timeout(timeout).multipart(form);
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        let resp = request
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("STT transcription failed: {e}"))?;
        let status = resp.status();
        let body = resp.text().await?;
        if !status.is_success() {
            if is_too_short(&body) {
                return Ok(Transcript {
                    low_confidence: true,
                    language: language.map(str::to_string),
                    ..Transcript::default()
                });
            }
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
            language: r
                .languages
                .into_iter()
                .next()
                .map(|l| l.code)
                .filter(|code| !code.trim().is_empty())
                .or(r.language),
            low_confidence: avg_logprob.is_some_and(|a| a < self.confidence_threshold),
            avg_logprob,
        })
    }
}

struct OpenAiTts {
    http: reqwest::Client,
    url: String,
    /// A compatible service may need none.
    key: Option<String>,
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
        let mut request = self.http.post(&self.url);
        if let Some(key) = &self.key {
            request = request.bearer_auth(key);
        }
        let resp = request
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
        // OpenAI ended its own text-to-speech, key or not.
        assert!(e.text_to_speech(&site)?.is_none());
        assert!(e.text_to_speech_gone(&site).is_some());
        // A compatible service may need no key.
        let custom = site_with(json!({"baseUrl": "http://localhost:8000/v1"}));
        assert!(e.speech_to_text(&custom)?.is_some());
        assert!(e.text_to_speech(&custom)?.is_some());
        assert_eq!(e.text_to_speech_gone(&custom), None);
        Ok(())
    }

    fn site_with(fields: serde_json::Value) -> SpeechSite {
        SpeechSite {
            fields: fields.as_object().cloned().unwrap_or_default(),
            api_key: None,
        }
    }

    #[test]
    fn retiring_models_are_replaced_on_openai_only() {
        for (fields, model) in [
            (json!({}), "gpt-transcribe"),
            (json!({"model": "whisper-1"}), "gpt-transcribe"),
            (
                json!({"model": "gpt-4o-mini-transcribe-2025"}),
                "gpt-transcribe",
            ),
            (json!({"model": "gpt-4o-transcriber"}), "gpt-4o-transcriber"),
            (json!({"model": "gpt-next"}), "gpt-next"),
            (json!({"baseUrl": "http://a.test"}), "whisper-1"),
            (
                json!({"baseUrl": "http://a.test", "model": "gpt-4o-transcribe"}),
                "gpt-4o-transcribe",
            ),
        ] {
            assert_eq!(stt_model(&site_with(fields.clone())), model, "{fields}");
        }
    }

    #[test]
    fn languages_are_sent_as_iso_639() {
        for (given, sent) in [
            ("de-AT", Some("de")),
            ("pt_BR", Some("pt")),
            (" EN ", Some("en")),
            ("auto", None),
            (" ", None),
        ] {
            assert_eq!(iso639(given).as_deref(), sent, "{given}");
        }
    }

    #[test]
    fn quiet_speech_is_raised_and_silence_is_not() {
        let peak = |samples: &[i16]| {
            let bytes = samples.iter().flat_map(|s| s.to_le_bytes()).collect();
            raise_quiet_speech(bytes)
                .as_chunks::<2>()
                .0
                .iter()
                .map(|s| i16::from_le_bytes(*s).unsigned_abs())
                .max()
        };
        assert_eq!(peak(&[1000, -2000]), Some(19_661));
        assert_eq!(peak(&[299, -10]), Some(299));
        assert_eq!(peak(&[300]), Some(15_000), "at most 50 times");
        assert_eq!(peak(&[-30_000, 5]), Some(30_000));
        assert_eq!(peak(&[]), None);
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
