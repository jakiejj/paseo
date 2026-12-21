//! Dictation (spec 7.1): the app streams one clip on an upload channel.
//! PCM clients can request a rolling preview; on finish the whole clip goes to the speech-to-text
//! engine `features.dictation.stt` selects (the TS `resolveDictationStt`), resampled to its rate.
//! The default is Groq's transcription endpoint on the host's Groq key (config.toml
//! `[dictation]`), which takes any audio format. On Groq, a host without a key forwards the clip
//! to a cluster host that has one, and advertises `dictation` while such a host exists (or
//! `via_host` is set). Settings and keys are read per clip, so a change works at once.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use paseo_core::Permission;
use paseo_core::{
    ApiError, ApiResult, Caller, ConnHandle, Ctx, Done, MethodOpts, Registry, internal,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::task::JoinHandle;

use crate::config::DictationConfig;
use crate::keys::GroqKeys;
use crate::peers::{self, PeerCache};
use crate::voice::settings::{DICTATION_OFF, DictationRoute, Settings};

/// Groq's upload limit on the free tier.
const MAX_AUDIO: usize = 25 << 20;
/// How long finish waits for the END frame.
const UPLOAD_WAIT: Duration = Duration::from_secs(60);
/// Sessions never finished or cancelled (client vanished) are dropped after this.
const SESSION_TTL: Duration = Duration::from_secs(600);
/// How often abandoned sessions are swept.
const SWEEP_EVERY: Duration = Duration::from_secs(60);
const INTERRUPTED: &str = "upload interrupted (connection closed before END); record again";
const DEFAULT_MIME: &str = "audio/ogg";
const PREVIEW_MIME: &str = "audio/pcm;rate=16000;bits=16";
const PCM_BYTES_PER_SECOND: usize = 16_000 * 2;
const PREVIEW_MIN_NEW_BYTES: usize = PCM_BYTES_PER_SECOND * 2;
const PREVIEW_WINDOW_BYTES: usize = PCM_BYTES_PER_SECOND * 12;
const PREVIEW_INTERVAL: Duration = Duration::from_secs(4);
/// The OpenAI engine's defaults, for clips it gets as a file rather than PCM.
const OPENAI_BASE_URL: &str = "https://api.openai.com/v1";
const OPENAI_STT_MODEL: &str = "whisper-1";

struct Session {
    mime: String,
    started: Instant,
    audio: JoinHandle<Result<Vec<u8>, String>>,
    preview: Option<Arc<Preview>>,
}

struct Preview {
    owner: ConnHandle,
    audio: Arc<Mutex<Vec<u8>>>,
    collecting: tokio::sync::watch::Receiver<()>,
    last_request: tokio::sync::Mutex<Option<(Instant, usize)>>,
}

impl Preview {
    async fn transcribe(&self, st: &Dictation, ctx: &Ctx) -> ApiResult<Option<String>> {
        // Hold this lock through transcription so a slow preview cannot pile up more work.
        let Ok(mut last_request) = self.last_request.try_lock() else {
            return Ok(None);
        };
        let mut collecting = self.collecting.clone();
        if collecting.has_changed().is_err() {
            return Ok(None);
        }
        let snapshot = {
            let audio = paseo_core::lock(&self.audio);
            let end = audio.len() & !1; // Whole PCM16 samples, even if an upload split a sample.
            let (since, previous_end) = last_request
                .map(|(at, end)| (at.elapsed(), end))
                .unwrap_or((PREVIEW_INTERVAL, 0));
            if since < PREVIEW_INTERVAL || end.saturating_sub(previous_end) < PREVIEW_MIN_NEW_BYTES
            {
                return Ok(None);
            }
            *last_request = Some((Instant::now(), end));
            audio[end.saturating_sub(PREVIEW_WINDOW_BYTES)..end].to_vec()
        };
        // END, cancellation and a disconnected socket all close the collector's sender.
        tokio::select! {
            biased;
            _ = collecting.changed() => Ok(None),
            text = st.transcribe(ctx, snapshot, PREVIEW_MIME) => text.map(Some),
        }
    }
}

struct Dictation {
    cfg: DictationConfig,
    settings: Arc<Settings>,
    keys: Arc<GroqKeys>,
    http: reqwest::Client,
    sessions: Mutex<HashMap<String, Session>>,
    /// A peer with a key, for the dynamic `dictation` capability.
    peer: PeerCache,
}

#[derive(Deserialize, JsonSchema)]
struct StartParams {
    /// Audio MIME type; defaults to `audio/ogg` (Opus).
    #[serde(default)]
    mime: Option<String>,
    #[serde(default)]
    preview: bool,
}

#[derive(Serialize, JsonSchema)]
struct StartResult {
    session: String,
    /// Upload channel: send binary frames on it, the last with the END flag.
    channel: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    preview: Option<bool>,
}

#[derive(Deserialize, JsonSchema)]
struct SessionParams {
    session: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct TextResult {
    text: String,
}

#[derive(Serialize, JsonSchema)]
struct PreviewResult {
    text: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct TranscribeParams {
    audio_base64: String,
    #[serde(default)]
    mime: Option<String>,
}

impl Dictation {
    fn sessions(&self) -> std::sync::MutexGuard<'_, HashMap<String, Session>> {
        paseo_core::lock(&self.sessions)
    }

    async fn transcribe(&self, ctx: &Ctx, audio: Vec<u8>, mime: &str) -> ApiResult<String> {
        match self.settings.dictation_route() {
            DictationRoute::Off => Err(ApiError::failed_precondition(DICTATION_OFF)),
            DictationRoute::Groq {
                url,
                model,
                key: Some(key),
                language,
            } => {
                let endpoint = Endpoint {
                    url: &url,
                    key: &key,
                    model: &model,
                    language: language.as_deref(),
                };
                self.post(endpoint, audio, mime).await
            }
            DictationRoute::Groq { key: None, .. } => self.forward(ctx, audio, mime).await,
            DictationRoute::Engine {
                provider,
                site,
                stt,
                language,
            } => {
                let Some(rate) = pcm_rate(mime) else {
                    // OpenAI's endpoint takes a media file as well.
                    if let ("openai", Some(key)) = (provider.as_str(), &site.api_key) {
                        let base = site.str("baseUrl").unwrap_or(OPENAI_BASE_URL);
                        let endpoint = Endpoint {
                            url: &format!("{}/audio/transcriptions", base.trim_end_matches('/')),
                            key,
                            model: site.str("model").unwrap_or(OPENAI_STT_MODEL),
                            language: language.as_deref(),
                        };
                        return self.post(endpoint, audio, mime).await;
                    }
                    return Err(ApiError::bad_request(format!(
                        "{provider} dictation takes audio/pcm, got {mime}"
                    )));
                };
                let stt = stt.ok_or_else(|| {
                    ApiError::unavailable(
                        "Dictation is unavailable: speech-to-text service is not ready.",
                    )
                })?;
                let missing = self.settings.dictation_missing_models().await;
                if !missing.is_empty() {
                    self.settings.fetch_missing_models().await;
                    return Err(ApiError::unavailable(format!(
                        "Dictation is unavailable until its model is installed ({}).",
                        missing.join(", ")
                    )));
                }
                let samples: Vec<i16> = audio
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes(*b))
                    .collect();
                let pcm = crate::voice::to_bytes(&crate::voice::resample(
                    &samples,
                    rate,
                    stt.sample_rate(),
                ));
                let heard = stt
                    .transcribe(pcm, language.as_deref(), None)
                    .await
                    .map_err(|e| ApiError::unavailable(format!("transcription failed: {e:#}")))?;
                Ok(heard.text.trim().to_string())
            }
        }
    }

    /// Groq without a key here: `via_host`, else the first reachable cluster host with a key.
    async fn forward(&self, ctx: &Ctx, audio: Vec<u8>, mime: &str) -> ApiResult<String> {
        let host = match &self.cfg.via_host {
            Some(h) => h.clone(),
            None => peers::find(ctx, "dictation").await.ok_or_else(|| {
                ApiError::unavailable(
                    "no host in the cluster can transcribe (set GROQ_API_KEY on one)",
                )
            })?,
        };
        let v = ctx
            .call(
                &Caller::Internal,
                Some(&host),
                "dictation.transcribe",
                json!({"audio_base64": B64.encode(&audio), "mime": mime}),
            )
            .await?;
        let r: TextResult = serde_json::from_value(v).map_err(internal)?;
        Ok(r.text)
    }

    /// Drop sessions never finished or cancelled (the client vanished).
    fn prune(&self) {
        self.sessions().retain(|_, s| {
            let keep = s.started.elapsed() < SESSION_TTL;
            if !keep {
                s.audio.abort();
            }
            keep
        });
    }

    async fn post(&self, to: Endpoint<'_>, audio: Vec<u8>, mime: &str) -> ApiResult<String> {
        let (audio, mime) = as_media_file(audio, mime);
        let mime = mime.as_str();
        let part = reqwest::multipart::Part::bytes(audio)
            .file_name(format!("audio.{}", extension(mime)))
            .mime_str(mime)
            .map_err(|e| ApiError::bad_request(format!("bad mime {mime}: {e}")))?;
        let mut form = reqwest::multipart::Form::new()
            .part("file", part)
            .text("model", to.model.to_string())
            .text("response_format", "json");
        if let Some(language) = to.language {
            form = form.text("language", language.to_string());
        }
        let resp = self
            .http
            .post(to.url)
            .bearer_auth(to.key)
            .multipart(form)
            .send()
            .await
            .map_err(|e| ApiError::unavailable(format!("transcription request failed: {e}")))?;
        let status = resp.status();
        let body = resp
            .text()
            .await
            .map_err(|e| ApiError::unavailable(format!("transcription response: {e}")))?;
        if !status.is_success() {
            let snippet: String = body.chars().take(300).collect();
            return Err(ApiError::unavailable(format!(
                "transcription returned {status}: {snippet}"
            )));
        }
        let r: TextResult = serde_json::from_str(&body)
            .map_err(|e| ApiError::internal(format!("transcription response: {e}")))?;
        Ok(r.text.trim().to_string())
    }
}

/// An OpenAI-compatible `/audio/transcriptions` endpoint.
struct Endpoint<'a> {
    url: &'a str,
    key: &'a str,
    model: &'a str,
    language: Option<&'a str>,
}

/// The rate of a `audio/pcm` clip; `None` for other formats.
fn pcm_rate(mime: &str) -> Option<u32> {
    let mut parts = mime.split(';').map(str::trim);
    if parts.next() != Some("audio/pcm") {
        return None;
    }
    let rate = parts
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| *k == "rate")
        .and_then(|(_, v)| v.parse().ok())
        .unwrap_or(16_000);
    (rate > 0).then_some(rate)
}

/// Collect one upload. The receiver closes both on the END frame and when the
/// connection drops (`ConnHandle::close_all`), so a second channel the client
/// never learns of tells them apart: only a dropped connection closes it.
/// Opening another channel takes the handle's lock, which waits out a
/// `close_all` already in progress before the canary is checked.
async fn collect(
    conn: ConnHandle,
    mut rx: tokio::sync::mpsc::Receiver<bytes::Bytes>,
    mut canary: tokio::sync::mpsc::Receiver<bytes::Bytes>,
    audio: Arc<Mutex<Vec<u8>>>,
    _collecting: tokio::sync::watch::Sender<()>,
) -> Result<Vec<u8>, String> {
    while let Some(b) = rx.recv().await {
        let mut buf = paseo_core::lock(&audio);
        if buf.len() + b.len() > MAX_AUDIO {
            *buf = Vec::new();
            return Err(format!("clip exceeds {} MiB", MAX_AUDIO >> 20));
        }
        buf.extend_from_slice(&b);
    }
    let audio = std::mem::take(&mut *paseo_core::lock(&audio));
    drop(conn.open_upload());
    match canary.try_recv() {
        Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => Err(INTERRUPTED.into()),
        _ => Ok(audio),
    }
}

/// Raw PCM (`audio/pcm;rate=16000;bits=16[;channels=1]`, what the app records) is not a media
/// file the transcription API accepts: wrap it in a WAV header. Other formats pass through.
fn as_media_file(audio: Vec<u8>, mime: &str) -> (Vec<u8>, String) {
    let mut parts = mime.split(';').map(str::trim);
    if parts.next() != Some("audio/pcm") {
        return (audio, mime.to_string());
    }
    let (mut rate, mut bits, mut channels) = (16_000u32, 16u16, 1u16);
    for p in parts {
        match p.split_once('=') {
            Some(("rate", v)) => rate = v.parse().unwrap_or(rate),
            Some(("bits", v)) => bits = v.parse().unwrap_or(bits),
            Some(("channels", v)) => channels = v.parse().unwrap_or(channels),
            _ => {}
        }
    }
    let block = channels * (bits / 8);
    let len = u32::try_from(audio.len()).unwrap_or(u32::MAX);
    let mut wav = Vec::with_capacity(44 + audio.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36u32.saturating_add(len)).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&channels.to_le_bytes());
    wav.extend_from_slice(&rate.to_le_bytes());
    wav.extend_from_slice(&(rate * u32::from(block)).to_le_bytes());
    wav.extend_from_slice(&block.to_le_bytes());
    wav.extend_from_slice(&bits.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&len.to_le_bytes());
    wav.extend_from_slice(&audio);
    (wav, "audio/wav".into())
}

fn extension(mime: &str) -> &'static str {
    match mime.split(';').next().unwrap_or_default().trim() {
        "audio/webm" => "webm",
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => "m4a",
        "audio/mpeg" | "audio/mp3" => "mp3",
        "audio/wav" | "audio/x-wav" | "audio/wave" => "wav",
        "audio/flac" => "flac",
        _ => "ogg",
    }
}

pub fn register(
    ctx: &Ctx,
    reg: &mut Registry,
    http: reqwest::Client,
    cfg: DictationConfig,
    settings: Arc<Settings>,
    keys: Arc<GroqKeys>,
) -> anyhow::Result<()> {
    let d = Arc::new(Dictation {
        cfg,
        settings,
        keys,
        http,
        sessions: Mutex::new(HashMap::new()),
        peer: PeerCache::new("dictation"),
    });
    // Spec 7.1: listed while dictation is on and its engine can run here; on Groq, while this
    // host has a key or some host in the cluster can transcribe.
    let st = d.clone();
    reg.dynamic_capability(move |ctx| {
        let st = st.clone();
        async move {
            let can = match st.settings.dictation_route() {
                DictationRoute::Off => false,
                DictationRoute::Groq { key: Some(_), .. } => true,
                DictationRoute::Groq { key: None, .. } => {
                    st.cfg.via_host.is_some() || st.peer.get(&ctx).await.is_some()
                }
                DictationRoute::Engine { stt, .. } => stt.is_some(),
            };
            if can {
                vec!["dictation".to_string()]
            } else {
                Vec::new()
            }
        }
    });
    let st = d.clone();
    let cancel = ctx.cancel.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SWEEP_EVERY);
        loop {
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = tick.tick() => st.prune(),
            }
        }
    });

    let st = d.clone();
    reg.method(
        "dictation.start",
        MethodOpts::client("Start a dictation clip; stream audio on the returned channel")
            .permission(Permission::WorkspaceWrite),
        move |req, p: StartParams| {
            let st = st.clone();
            async move {
                let conn = req.conn.ok_or_else(|| {
                    ApiError::bad_request("dictation needs a WebSocket connection")
                })?;
                if !st.settings.dictation_enabled() {
                    return Err(ApiError::failed_precondition(DICTATION_OFF));
                }
                let (channel, rx) = conn.open_upload();
                let (_, canary) = conn.open_upload();
                let session = paseo_core::ids::new_id("dct");
                let mime = p
                    .mime
                    .filter(|m| !m.is_empty())
                    .unwrap_or_else(|| DEFAULT_MIME.into());
                let audio = Arc::new(Mutex::new(Vec::new()));
                let (collecting, status) = tokio::sync::watch::channel(());
                let preview = (p.preview && mime == PREVIEW_MIME).then(|| {
                    Arc::new(Preview {
                        owner: conn.clone(),
                        audio: audio.clone(),
                        collecting: status,
                        last_request: tokio::sync::Mutex::new(None),
                    })
                });
                let preview_enabled = preview.as_ref().map(|_| true);
                let audio = tokio::spawn(collect(conn, rx, canary, audio, collecting));
                st.prune();
                tracing::info!(session = %session, mime = %mime, "dictation started");
                let mut sessions = st.sessions();
                sessions.insert(
                    session.clone(),
                    Session {
                        mime,
                        started: Instant::now(),
                        audio,
                        preview,
                    },
                );
                Ok(StartResult {
                    session,
                    channel,
                    preview: preview_enabled,
                })
            }
        },
    );

    let st = d.clone();
    reg.method(
        "dictation.preview",
        MethodOpts::client("Transcribe the recent audio of an active dictation clip")
            .permission(Permission::WorkspaceWrite),
        move |req, p: SessionParams| {
            let st = st.clone();
            async move {
                let preview = st
                    .sessions()
                    .get(&p.session)
                    .and_then(|session| session.preview.clone())
                    .filter(|preview| {
                        req.conn
                            .as_ref()
                            .is_some_and(|conn| preview.owner.same_connection(conn))
                    })
                    .ok_or_else(|| ApiError::not_found("no active dictation preview"))?;
                let text = preview.transcribe(&st, &req.ctx).await?;
                Ok(PreviewResult { text })
            }
        },
    );

    let st = d.clone();
    reg.method(
        "dictation.finish",
        MethodOpts::client("Wait for the uploaded clip and transcribe it").permission(Permission::WorkspaceWrite),
        move |req, p: SessionParams| {
            let st = st.clone();
            async move {
                let res = finish(&st, &req.ctx, &p.session).await;
                match &res {
                    Ok(t) => tracing::info!(session = %p.session, chars = t.text.chars().count(), "dictation transcribed"),
                    Err(e) => tracing::warn!(session = %p.session, "dictation failed: {}", e.message),
                }
                res
            }
        },
    );

    let st = d.clone();
    reg.method(
        "dictation.cancel",
        MethodOpts::client("Drop a dictation clip").permission(Permission::WorkspaceWrite),
        move |_req, p: SessionParams| {
            let st = st.clone();
            async move {
                if let Some(s) = st.sessions().remove(&p.session) {
                    s.audio.abort();
                    tracing::info!(session = %p.session, "dictation cancelled");
                }
                Ok(Done::ok())
            }
        },
    );

    let st = d;
    reg.method(
        "dictation.transcribe",
        MethodOpts::internal("Transcribe a clip forwarded from a host without a Groq key"),
        move |_req, p: TranscribeParams| {
            let st = st.clone();
            async move {
                // The sender chose Groq and this host for its key (`groq.key.own`), so this
                // transcribes on Groq whatever this host dictates with. Never forwards again, so
                // a misconfigured `via_host` cannot loop.
                let key = st
                    .keys
                    .dictation()
                    .ok_or_else(|| ApiError::unavailable("this host has no dictation key"))?;
                let audio = B64
                    .decode(p.audio_base64.as_bytes())
                    .map_err(|e| ApiError::bad_request(e.to_string()))?;
                let mime = p.mime.unwrap_or_else(|| DEFAULT_MIME.into());
                let bytes = audio.len();
                let (url, model) = st.settings.dictation_groq();
                let endpoint = Endpoint {
                    url: &url,
                    key: key.expose(),
                    model: &model,
                    language: None,
                };
                let res = st.post(endpoint, audio, &mime).await;
                match &res {
                    Ok(_) => tracing::info!(bytes, mime = %mime, "dictation transcribed for a peer"),
                    Err(e) => tracing::warn!(bytes, mime = %mime, "dictation for a peer failed: {}", e.message),
                }
                Ok(TextResult { text: res? })
            }
        },
    );
    Ok(())
}

/// `dictation.finish`: wait for the upload, then transcribe it.
async fn finish(st: &Dictation, ctx: &Ctx, session: &str) -> ApiResult<TextResult> {
    let mut s = st
        .sessions()
        .remove(session)
        .ok_or_else(|| ApiError::not_found(format!("no dictation session {session}")))?;
    let audio = match tokio::time::timeout(UPLOAD_WAIT, &mut s.audio).await {
        Ok(Ok(Ok(a))) => a,
        Ok(Ok(Err(e))) => return Err(ApiError::bad_request(e)),
        Ok(Err(e)) => return Err(internal(e)),
        Err(_) => {
            s.audio.abort();
            return Err(ApiError::bad_request(
                "upload never ended (missing END frame)",
            ));
        }
    };
    if audio.is_empty() {
        return Ok(TextResult {
            text: String::new(),
        });
    }
    let text = st.transcribe(ctx, audio, &s.mime).await?;
    Ok(TextResult { text })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extension_from_mime() {
        assert_eq!(extension("audio/ogg; codecs=opus"), "ogg");
        assert_eq!(extension("audio/webm"), "webm");
        assert_eq!(extension("audio/mp4"), "m4a");
        assert_eq!(extension("weird"), "ogg");
    }

    #[test]
    fn pcm_is_wrapped_in_a_wav_header() {
        let (wav, mime) = as_media_file(vec![1, 2, 3, 4], "audio/pcm;rate=16000;bits=16");
        assert_eq!(mime, "audio/wav");
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 1); // channels
        assert_eq!(
            u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]),
            16_000
        );
        assert_eq!(
            u32::from_le_bytes([wav[28], wav[29], wav[30], wav[31]]),
            32_000
        );
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes([wav[40], wav[41], wav[42], wav[43]]), 4);
        assert_eq!(&wav[44..], &[1, 2, 3, 4]);
        let (same, mime) = as_media_file(vec![9], "audio/webm");
        assert_eq!((same, mime.as_str()), (vec![9], "audio/webm"));
    }
}
