//! The `groq` engine, with the host's Groq key: speech-to-text over Groq's OpenAI-style
//! `/audio/transcriptions` (Whisper, one request per finished turn, as dictation sends), and
//! text-to-speech over `/audio/speech` with the Orpheus models.
//!
//! Groq's API as of 2026-12 (console.groq.com/docs/text-to-speech): models
//! `canopylabs/orpheus-v1-english` and `canopylabs/orpheus-arabic-saudi` (PlayAI was shut down
//! 2025-12-31), WAV output only, at most 200 characters per request. A 429 carries
//! `retry-after`; a short wait is retried once, a longer one answers [`RateLimited`] so voice mode
//! can fall back to its default engine.

use std::sync::Arc;
use std::time::Duration;

use paseo_plugin::{
    RateLimited, SpeechAudio, SpeechEngine, SpeechSite, SpeechToText, TextToSpeech, Transcript,
};
use serde_json::json;

const DEFAULT_BASE_URL: &str = "https://api.groq.com/openai/v1";
pub const DEFAULT_MODEL: &str = "canopylabs/orpheus-v1-english";
pub const DEFAULT_STT_MODEL: &str = "whisper-large-v3-turbo";
const STT_SAMPLE_RATE: u32 = 16_000;
const ARABIC_MODEL: &str = "canopylabs/orpheus-arabic-saudi";
const DEFAULT_ENGLISH_VOICE: &str = "troy";
const DEFAULT_ARABIC_VOICE: &str = "abdullah";
/// Orpheus takes at most this many characters per request.
const MAX_CHARS: usize = 200;
/// A 429 asking for at most this long is waited out once.
const MAX_RETRY_WAIT: Duration = Duration::from_secs(3);

pub struct GroqEngine {
    http: reqwest::Client,
}

impl GroqEngine {
    pub fn new(http: reqwest::Client) -> Self {
        Self { http }
    }
}

fn base_url(site: &SpeechSite) -> &str {
    site.str("baseUrl")
        .unwrap_or(DEFAULT_BASE_URL)
        .trim_end_matches('/')
}

impl SpeechEngine for GroqEngine {
    fn id(&self) -> &str {
        "groq"
    }

    fn speech_to_text(&self, site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn SpeechToText>>> {
        let Some(key) = site.api_key.clone().filter(|k| !k.trim().is_empty()) else {
            return Ok(None);
        };
        Ok(Some(Arc::new(GroqStt {
            http: self.http.clone(),
            url: format!("{}/audio/transcriptions", base_url(site)),
            key,
            model: site.str("model").unwrap_or(DEFAULT_STT_MODEL).to_string(),
        })))
    }

    fn text_to_speech(&self, site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn TextToSpeech>>> {
        let Some(key) = site.api_key.clone().filter(|k| !k.trim().is_empty()) else {
            return Ok(None);
        };
        let model = site.str("model").unwrap_or(DEFAULT_MODEL).to_string();
        let default_voice = if model == ARABIC_MODEL {
            DEFAULT_ARABIC_VOICE
        } else {
            DEFAULT_ENGLISH_VOICE
        };
        Ok(Some(Arc::new(GroqTts {
            http: self.http.clone(),
            url: format!("{}/audio/speech", base_url(site)),
            key,
            voice: site.str("voice").unwrap_or(default_voice).to_string(),
            model,
        })))
    }
}

struct GroqTts {
    http: reqwest::Client,
    url: String,
    key: String,
    model: String,
    voice: String,
}

/// Split text into pieces of at most `max` characters, at sentence ends, then commas, then
/// spaces, and mid-word only when a word alone is longer.
pub fn chunks(text: &str, max: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = text.trim();
    while !rest.is_empty() {
        if rest.chars().count() <= max {
            out.push(rest.to_string());
            break;
        }
        let cut = rest.char_indices().nth(max).map_or(rest.len(), |(i, _)| i);
        let head = &rest[..cut];
        let at = [". ", "! ", "? ", "; ", ", ", " "]
            .iter()
            .find_map(|sep| head.rfind(sep).map(|i| i + sep.len()))
            .filter(|i| *i > 0)
            .unwrap_or(cut);
        out.push(rest[..at].trim().to_string());
        rest = rest[at..].trim_start();
    }
    out.retain(|c| !c.is_empty());
    out
}

/// The PCM16 mono samples and rate of a WAV file. Streamed WAVs may give an unknown data
/// length (0 or 0xFFFFFFFF): the data then runs to the end.
pub fn parse_wav(bytes: &[u8]) -> anyhow::Result<(Vec<u8>, u32)> {
    let bad = || anyhow::anyhow!("Groq returned audio that is not a WAV file");
    if bytes.len() < 12 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(bad());
    }
    let mut pos = 12;
    let mut format: Option<(u16, u16, u32, u16)> = None;
    while pos + 8 <= bytes.len() {
        let id = &bytes[pos..pos + 4];
        let size = u32::from_le_bytes([
            bytes[pos + 4],
            bytes[pos + 5],
            bytes[pos + 6],
            bytes[pos + 7],
        ]) as usize;
        let body = pos + 8;
        if id == b"fmt " {
            let f = bytes.get(body..body + 16).ok_or_else(bad)?;
            format = Some((
                u16::from_le_bytes([f[0], f[1]]),
                u16::from_le_bytes([f[2], f[3]]),
                u32::from_le_bytes([f[4], f[5], f[6], f[7]]),
                u16::from_le_bytes([f[14], f[15]]),
            ));
        } else if id == b"data" {
            let (tag, channels, rate, bits) = format.ok_or_else(bad)?;
            if tag != 1 || bits != 16 {
                anyhow::bail!("Groq returned WAV audio that is not 16-bit PCM");
            }
            let end = if size == 0 || body.saturating_add(size) > bytes.len() {
                bytes.len()
            } else {
                body + size
            };
            let data = &bytes[body..end];
            let pcm = if channels <= 1 {
                data[..data.len() & !1].to_vec()
            } else {
                // Keep the first channel.
                let frame = 2 * usize::from(channels);
                data.chunks_exact(frame)
                    .flat_map(|f| [f[0], f[1]])
                    .collect()
            };
            return Ok((pcm, rate));
        }
        pos = body.saturating_add(size + (size & 1));
    }
    Err(bad())
}

/// Groq's `{"error": {"message"}}`, or the start of the body.
fn error_message(body: &str) -> String {
    serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|v| v["error"]["message"].as_str().map(str::to_string))
        .unwrap_or_else(|| body.chars().take(300).collect())
}

fn retry_after(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    headers
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse::<f64>().ok())
        .filter(|s| s.is_finite() && *s >= 0.0)
        .map(Duration::from_secs_f64)
}

/// Send the request `build` makes; a 429 asking for a short wait is retried once, a longer one
/// is [`RateLimited`]. `what` names the service in errors ("text-to-speech").
async fn send(
    what: &str,
    build: impl Fn() -> anyhow::Result<reqwest::RequestBuilder>,
) -> anyhow::Result<Vec<u8>> {
    let mut waited = false;
    loop {
        let resp = build()?
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("Groq {what} failed: {e}"))?;
        let status = resp.status();
        let wait = retry_after(resp.headers());
        let bytes = resp.bytes().await?;
        if status.as_u16() == 429 {
            if !waited && let Some(w) = wait.filter(|w| *w <= MAX_RETRY_WAIT) {
                waited = true;
                tracing::info!(
                    wait_ms = w.as_millis() as u64,
                    "Groq {what} rate limited; retrying"
                );
                tokio::time::sleep(w).await;
                continue;
            }
            let detail = error_message(&String::from_utf8_lossy(&bytes));
            let message = match wait {
                Some(w) => format!(
                    "Groq {what} is rate limited; try again in {}s ({detail})",
                    w.as_secs().max(1)
                ),
                None => format!("Groq {what} is rate limited ({detail})"),
            };
            return Err(RateLimited {
                message,
                retry_after: wait,
            }
            .into());
        }
        if !status.is_success() {
            let detail = error_message(&String::from_utf8_lossy(&bytes));
            anyhow::bail!("Groq {what} failed: {status}: {detail}");
        }
        return Ok(bytes.to_vec());
    }
}

impl GroqTts {
    async fn request(&self, text: &str) -> anyhow::Result<(Vec<u8>, u32)> {
        let bytes = send("text-to-speech", || {
            Ok(self
                .http
                .post(&self.url)
                .bearer_auth(&self.key)
                .json(&json!({
                    "model": self.model,
                    "voice": self.voice,
                    "input": text,
                    "response_format": "wav",
                })))
        })
        .await?;
        parse_wav(&bytes)
    }
}

struct GroqStt {
    http: reqwest::Client,
    url: String,
    key: String,
    model: String,
}

#[async_trait::async_trait]
impl SpeechToText for GroqStt {
    fn id(&self) -> &str {
        "groq"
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
        let audio = super::openai::wav(&pcm16le, STT_SAMPLE_RATE);
        let bytes = send("speech-to-text", || {
            let part = reqwest::multipart::Part::bytes(audio.clone())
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
            Ok(self
                .http
                .post(&self.url)
                .bearer_auth(&self.key)
                .multipart(form))
        })
        .await?;
        let r: serde_json::Value = serde_json::from_slice(&bytes)
            .map_err(|e| anyhow::anyhow!("Groq speech-to-text failed: bad response: {e}"))?;
        let text = r["text"].as_str().ok_or_else(|| {
            anyhow::anyhow!("Groq speech-to-text failed: no text in the response")
        })?;
        Ok(Transcript {
            text: text.to_string(),
            language: r["language"]
                .as_str()
                .map(str::to_string)
                .or_else(|| language.map(str::to_string)),
            ..Transcript::default()
        })
    }
}

#[async_trait::async_trait]
impl TextToSpeech for GroqTts {
    fn id(&self) -> &str {
        "groq"
    }

    async fn synthesize(&self, text: &str) -> anyhow::Result<SpeechAudio> {
        if text.trim().is_empty() {
            anyhow::bail!("Cannot synthesize empty text");
        }
        let mut pcm = Vec::new();
        let mut rate = None;
        for piece in chunks(text, MAX_CHARS) {
            let (bytes, r) = self.request(&piece).await?;
            if rate.is_some_and(|have| have != r) {
                anyhow::bail!("Groq returned audio at different rates");
            }
            rate = Some(r);
            pcm.extend_from_slice(&bytes);
        }
        Ok(SpeechAudio {
            bytes: pcm,
            format: format!("pcm;rate={}", rate.unwrap_or(24_000)),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn long_text_splits_at_sentences_then_words() {
        let s = "First sentence here. ".repeat(15);
        let parts = chunks(&s, MAX_CHARS);
        assert!(parts.len() > 1);
        assert!(parts.iter().all(|p| p.chars().count() <= MAX_CHARS));
        assert!(parts[0].ends_with('.'));
        assert_eq!(parts.join(" "), s.trim());
        let word = "a".repeat(450);
        assert_eq!(chunks(&word, MAX_CHARS).len(), 3);
        assert_eq!(chunks("  short  ", MAX_CHARS), vec!["short"]);
    }

    #[test]
    fn wav_to_pcm() -> anyhow::Result<()> {
        let wav = super::super::openai::wav(&[1, 0, 2, 0], 24_000);
        assert_eq!(parse_wav(&wav)?, (vec![1, 0, 2, 0], 24_000));
        // A streamed WAV with an unknown data length.
        let mut streamed = wav.clone();
        streamed[40..44].copy_from_slice(&u32::MAX.to_le_bytes());
        streamed.extend_from_slice(&[3, 0]);
        assert_eq!(parse_wav(&streamed)?, (vec![1, 0, 2, 0, 3, 0], 24_000));
        assert!(parse_wav(b"not audio").is_err());
        Ok(())
    }

    /// A fake Groq answering 429s from `limits` (each a `retry-after`), then WAV, or a
    /// transcription for `/audio/transcriptions`.
    async fn fake_groq(
        limits: Vec<&'static str>,
    ) -> anyhow::Result<(String, Arc<std::sync::Mutex<usize>>)> {
        let calls = Arc::new(std::sync::Mutex::new(0usize));
        let c = calls.clone();
        let app = axum::Router::new().fallback(move |uri: axum::http::Uri| {
            let (c, limits) = (c.clone(), limits.clone());
            async move {
                let n = {
                    let mut n = c.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    *n += 1;
                    *n
                };
                let mut b = axum::response::Response::builder();
                let body = match limits.get(n - 1) {
                    Some(wait) => {
                        b = b.status(429).header("retry-after", *wait);
                        axum::body::Body::from(r#"{"error":{"message":"Rate limit reached"}}"#)
                    }
                    None if uri.path().ends_with("/audio/transcriptions") => {
                        axum::body::Body::from(r#"{"text":" hi there "}"#)
                    }
                    None => axum::body::Body::from(super::super::openai::wav(&[9, 0], 24_000)),
                };
                b.body(body).unwrap_or_default()
            }
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        tokio::spawn(async move { axum::serve(listener, app).await });
        Ok((format!("http://{addr}/v1"), calls))
    }

    fn tts(base: &str) -> anyhow::Result<Arc<dyn TextToSpeech>> {
        let mut site = SpeechSite {
            api_key: Some("gsk".into()),
            ..SpeechSite::default()
        };
        site.fields.insert("baseUrl".into(), base.into());
        GroqEngine::new(reqwest::Client::new())
            .text_to_speech(&site)?
            .ok_or_else(|| anyhow::anyhow!("no tts"))
    }

    #[tokio::test]
    async fn a_short_rate_limit_is_waited_out_once() -> anyhow::Result<()> {
        let (base, calls) = fake_groq(vec!["0"]).await?;
        let audio = tts(&base)?.synthesize("hi").await?;
        assert_eq!(audio.bytes, vec![9, 0]);
        assert_eq!(audio.format, "pcm;rate=24000");
        assert_eq!(
            *calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_long_rate_limit_says_when_to_try_again() -> anyhow::Result<()> {
        let (base, calls) = fake_groq(vec!["0", "45"]).await?;
        let e = tts(&base)?
            .synthesize("hi")
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("spoke"))?;
        let limited = e
            .downcast_ref::<RateLimited>()
            .ok_or_else(|| anyhow::anyhow!("not RateLimited: {e:#}"))?;
        assert_eq!(limited.retry_after, Some(Duration::from_secs(45)));
        assert_eq!(
            limited.message,
            "Groq text-to-speech is rate limited; try again in 45s (Rate limit reached)"
        );
        assert_eq!(
            *calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            2
        );
        Ok(())
    }

    fn stt(base: &str) -> anyhow::Result<Arc<dyn SpeechToText>> {
        let mut site = SpeechSite {
            api_key: Some("gsk".into()),
            ..SpeechSite::default()
        };
        site.fields.insert("baseUrl".into(), base.into());
        GroqEngine::new(reqwest::Client::new())
            .speech_to_text(&site)?
            .ok_or_else(|| anyhow::anyhow!("no stt"))
    }

    #[tokio::test]
    async fn transcribes_a_turn_in_one_request() -> anyhow::Result<()> {
        let (base, calls) = fake_groq(vec!["0"]).await?;
        let stt = stt(&base)?;
        assert_eq!(stt.sample_rate(), 16_000);
        let t = stt.transcribe(vec![1, 0, 2, 0], Some("en"), None).await?;
        assert_eq!(t.text, " hi there ");
        assert_eq!(t.language.as_deref(), Some("en"));
        assert!(!t.low_confidence);
        // One 429 waited out, then the turn.
        assert_eq!(
            *calls
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            2
        );
        Ok(())
    }

    #[tokio::test]
    async fn a_long_stt_rate_limit_says_when_to_try_again() -> anyhow::Result<()> {
        let (base, _) = fake_groq(vec!["60"]).await?;
        let e = stt(&base)?
            .transcribe(vec![1, 0], None, None)
            .await
            .err()
            .ok_or_else(|| anyhow::anyhow!("transcribed"))?;
        let limited = e
            .downcast_ref::<RateLimited>()
            .ok_or_else(|| anyhow::anyhow!("not RateLimited: {e:#}"))?;
        assert_eq!(
            limited.message,
            "Groq speech-to-text is rate limited; try again in 60s (Rate limit reached)"
        );
        Ok(())
    }

    #[test]
    fn needs_a_key() -> anyhow::Result<()> {
        let e = GroqEngine::new(reqwest::Client::new());
        assert!(e.text_to_speech(&SpeechSite::default())?.is_none());
        assert!(e.speech_to_text(&SpeechSite::default())?.is_none());
        Ok(())
    }
}
