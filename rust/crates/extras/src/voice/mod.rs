//! Voice mode (spec 7.2), a port of the TS `session/voice/voice-session.ts`,
//! `voice-turn-controller.ts` and `agent/tts-manager.ts`.
//!
//! `voice.start` is the whole conversation: a call that lives until `voice.stop`, the END frame on
//! its upload channel, a cancel, or the connection closing, so voice mode belongs to the socket
//! that asked for it, as in TS. The app streams microphone PCM on the upload channel. A turn
//! detector finds where the user starts and stops speaking; each finished utterance goes to
//! speech-to-text and then to the agent as a `<spoken-input>` prompt (`agent.prompt`, the same
//! path for every provider). The agent answers with the `speak` tool (`voice.speak`), which
//! synthesizes each segment, sends it as an `audio_output` event on the `voice.start` call and
//! waits for the app's `voice.played`. Speech while the agent talks (barge-in) stops playback and
//! cancels the agent's turn.
//!
//! Events on the `voice.start` call carry the TS session message payloads unchanged:
//! `started` (`{session, channel, agentId}`, first), `voice_input_state`, `transcription_result`,
//! `audio_output` and `activity_log`.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use futures::StreamExt;
use futures::stream::FuturesOrdered;
use paseo_core::Permission;
use paseo_core::{ApiError, ApiResult, Caller, ConnHandle, Done, Empty, MethodOpts, Registry, Req};
use paseo_plugin::{
    ModelState, RateLimited, SpeechPart, SpeechToText, TextToSpeech, Transcript, TurnDetection,
    TurnEvent,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

mod segments;
pub mod settings;

use settings::Settings;

/// The app records 16 kHz PCM16 mono (`voice-runtime.ts`).
const DEFAULT_MIME: &str = "audio/pcm;rate=16000;bits=16";
/// Segments synthesized ahead of the one playing (`TTS_PREFETCH_SEGMENTS`).
const PREFETCH: usize = 2;
/// The app queues voice groups in order, so the next sentence can cross the relay early.
const MAX_UNCONFIRMED: usize = 2;
/// How long a finished utterance waits for its transcript (`VOICE_FINAL_TRANSCRIPT_TIMEOUT_MS`).
const TRANSCRIPT_TIMEOUT: Duration = Duration::from_secs(10);
/// Late `voice.played` for these is expected, not unknown (`CLOSED_AUDIO_ID_TTL_MS`).
const CLOSED_AUDIO_TTL: Duration = Duration::from_secs(10);
/// Audio kept from before the detector confirms speech: its confirm window plus a margin.
const PREROLL_MS: usize = 1800;
/// Longest utterance kept for transcription.
const MAX_UTTERANCE_SECONDS: usize = 300;
const MAX_SPEAK_CHARS: usize = 4000;

const VOICE_PROMPT_BLOCK_START: &str = "<paseo_voice_mode>";
const VOICE_PROMPT_BLOCK_END: &str = "</paseo_voice_mode>";
/// `VOICE_AGENT_SYSTEM_INSTRUCTION` in `voice-config.ts`.
const VOICE_AGENT_INSTRUCTION: &str = "Paseo voice mode is now on. You are the Paseo voice assistant. The user cannot see your chat messages or tool calls. Always use the speak tool for all user-facing communication. Before calling any non-speak tool, first call speak with a short acknowledgement of what you heard and what you will do next. For long-running work, use speak to provide progress updates before and during execution. Treat the user input as transcribed speech. If the user intent is clear, proceed without extra confirmation. If the transcription seems incomplete, cut off, ambiguous, or may contain a non-obvious mistake or misspelling, ask a clarifying question via speak before taking action. Use concise plain language suitable for speech output.";

/// `VOICE_AGENT_DISABLED_INSTRUCTION` in `voice-config.ts`.
const VOICE_AGENT_DISABLED_INSTRUCTION: &str =
    "Paseo voice mode is now off. Ignore any earlier Paseo voice mode instructions in this thread.";

/// The voice mode block for the agent's next prompt after voice mode ends (TS
/// `buildVoiceModeSystemPrompt(base, false)`).
pub fn voice_off_block() -> String {
    format!(
        "{VOICE_PROMPT_BLOCK_START}\n{VOICE_AGENT_DISABLED_INSTRUCTION}\n{VOICE_PROMPT_BLOCK_END}"
    )
}

/// `wrapSpokenInput` in `voice-config.ts`.
pub fn wrap_spoken_input(text: &str) -> String {
    format!(
        "<spoken-input>\n{text}\n</spoken-input>\n<instruction>This message was spoken by the user. Respond using the speak tool only, not normal messages, because the user may not be looking at the chat.</instruction>"
    )
}

/// The prompt for one utterance. ACP has no system role, so the voice mode block that TS puts in
/// the system prompt goes ahead of the first spoken prompt of a voice session.
pub fn spoken_prompt(text: &str, first: bool) -> String {
    let wrapped = wrap_spoken_input(text);
    if first {
        format!(
            "{VOICE_PROMPT_BLOCK_START}\n{VOICE_AGENT_INSTRUCTION}\n{VOICE_PROMPT_BLOCK_END}\n\n{wrapped}"
        )
    } else {
        wrapped
    }
}

/// The rate of a PCM MIME type (`audio/pcm;rate=16000;bits=16`).
fn pcm_rate(mime: &str) -> ApiResult<u32> {
    let mut parts = mime.split(';').map(str::trim);
    if parts.next() != Some("audio/pcm") {
        return Err(ApiError::bad_request(format!(
            "voice audio must be audio/pcm, got {mime}"
        )));
    }
    let mut rate = 16_000;
    for p in parts {
        match p.split_once('=') {
            Some(("rate", v)) => {
                rate = v
                    .parse()
                    .map_err(|_| ApiError::bad_request(format!("bad PCM rate in {mime}")))?;
            }
            Some(("bits", v)) if v != "16" => {
                return Err(ApiError::bad_request("voice audio must be 16-bit PCM"));
            }
            Some(("channels", v)) if v != "1" => {
                return Err(ApiError::bad_request("voice audio must be mono"));
            }
            _ => {}
        }
    }
    if rate == 0 {
        return Err(ApiError::bad_request(format!("bad PCM rate in {mime}")));
    }
    Ok(rate)
}

/// Linear resampling, enough for speech detection and transcription input.
pub(crate) fn resample(samples: &[i16], from: u32, to: u32) -> Vec<i16> {
    if from == to || samples.is_empty() {
        return samples.to_vec();
    }
    let out_len = (samples.len() as u64 * u64::from(to) / u64::from(from)) as usize;
    let step = f64::from(from) / f64::from(to);
    (0..out_len)
        .map(|i| {
            let pos = i as f64 * step;
            let idx = pos as usize;
            let frac = pos - idx as f64;
            let a = f64::from(samples[idx.min(samples.len() - 1)]);
            let b = f64::from(samples[(idx + 1).min(samples.len() - 1)]);
            (a + (b - a) * frac).round() as i16
        })
        .collect()
}

pub(crate) fn to_bytes(samples: &[i16]) -> Vec<u8> {
    samples.iter().flat_map(|s| s.to_le_bytes()).collect()
}

fn now() -> String {
    jiff::Timestamp::now().to_string()
}

fn activity(kind: &str, content: &str, metadata: Option<Value>) -> Value {
    let mut v = json!({
        "id": paseo_core::ids::new_id("act"),
        "timestamp": now(),
        "type": kind,
        "content": content,
    });
    if let Some(m) = metadata {
        v["metadata"] = m;
    }
    v
}

/// Check the turn and take a playback token under the same lock. Otherwise a
/// barge-in between those steps could let a reply play over the user.
#[derive(Default)]
struct Playback {
    abort: CancellationToken,
    turn_ended: Option<CancellationToken>,
}

struct Session {
    id: String,
    agent: String,
    /// The cluster host the agent runs on, when not this one.
    agent_host: Option<String>,
    req: Arc<Req>,
    conn: ConnHandle,
    tts: Arc<dyn TextToSpeech>,
    /// Speaks when `tts` fails: the default engine, if it is ready.
    fallback: Option<Arc<dyn TextToSpeech>>,
    /// The user was told about a fallback this session.
    fell_back: AtomicBool,
    /// The user was told about a speech-to-text fallback this session.
    stt_fell_back: AtomicBool,
    stop: CancellationToken,
    playback: Mutex<Playback>,
    playbacks: Mutex<HashMap<String, oneshot::Sender<()>>>,
    closed_audio: Mutex<HashMap<String, Instant>>,
    prompted: AtomicBool,
}

/// Remove this call's outstanding confirmations even if its future is dropped mid-synthesis.
struct PendingPlayback<'a> {
    session: &'a Session,
    id: String,
    played: oneshot::Receiver<()>,
}

impl Drop for PendingPlayback<'_> {
    fn drop(&mut self) {
        if paseo_core::lock(&self.session.playbacks)
            .remove(&self.id)
            .is_some()
        {
            self.session.remember_closed(std::mem::take(&mut self.id));
        }
    }
}

impl Session {
    async fn emit(&self, event: &str, data: Value) {
        if !self.stop.is_cancelled() {
            self.req.emit(event, data).await;
        }
    }

    /// An `agent.*` call for the voice agent, on its host, as the client that started voice mode.
    async fn call_agent(&self, method: &str, params: Value) -> ApiResult<Value> {
        self.req
            .ctx
            .call(&self.req.caller, self.agent_host.as_deref(), method, params)
            .await
    }

    fn renew_abort(&self) {
        std::mem::take(&mut paseo_core::lock(&self.playback).abort).cancel();
    }

    fn end_user_turn(&self) {
        if let Some(ended) = paseo_core::lock(&self.playback).turn_ended.take() {
            ended.cancel();
        }
    }

    async fn wait_to_speak(&self) -> CancellationToken {
        loop {
            let ended = {
                let playback = paseo_core::lock(&self.playback);
                match &playback.turn_ended {
                    Some(ended) => ended.clone(),
                    None => return playback.abort.clone(),
                }
            };
            ended.cancelled().await;
        }
    }

    fn remember_closed(&self, audio_id: String) {
        let mut closed = paseo_core::lock(&self.closed_audio);
        closed.retain(|_, at| at.elapsed() < CLOSED_AUDIO_TTL);
        closed.insert(audio_id, Instant::now());
    }

    /// Resolve every playback the app has not confirmed (`cancelPendingPlaybacks`).
    fn cancel_playbacks(&self) {
        let pending: Vec<_> = paseo_core::lock(&self.playbacks).drain().collect();
        for (id, tx) in pending {
            let _ = tx.send(());
            self.remember_closed(id);
        }
    }

    fn played(&self, chunk_id: &str) {
        let audio_id = chunk_id.split(':').next().unwrap_or(chunk_id);
        if let Some(tx) = paseo_core::lock(&self.playbacks).remove(audio_id) {
            let _ = tx.send(());
            self.remember_closed(audio_id.to_string());
            return;
        }
        let late = paseo_core::lock(&self.closed_audio)
            .get(audio_id)
            .is_some_and(|at| at.elapsed() < CLOSED_AUDIO_TTL);
        if !late {
            tracing::warn!(session = %self.id, chunk = chunk_id, "voice.played for an unknown audio id");
        }
    }

    /// Stop playback and the agent's turn (`handleAbort`).
    async fn abort(&self) {
        self.renew_abort();
        self.cancel_playbacks();
        if let Err(e) = self.interrupt_agent().await {
            self.emit(
                "activity_log",
                activity(
                    "error",
                    &format!("Voice interruption failed: {}", e.message),
                    Some(json!({"voiceAbortFailed": true})),
                ),
            )
            .await;
        }
    }

    /// `agent.voice_mode.set` on the agent's host: `speak` is approved while voice mode is on,
    /// and `instructions` go ahead of the agent's next prompt. Best effort: an agent runtime
    /// without the method still talks.
    async fn set_agent_voice_mode(&self, enabled: bool, instructions: Option<String>) {
        let mut params = json!({"id": self.agent, "enabled": enabled});
        if let Some(text) = instructions {
            params["instructions"] = text.into();
        }
        if let Err(e) = self
            .req
            .ctx
            .call(
                &Caller::Internal,
                self.agent_host.as_deref(),
                "agent.voice_mode.set",
                params,
            )
            .await
        {
            tracing::warn!(session = %self.id, agent = %self.agent, enabled, "agent.voice_mode.set: {}", e.message);
        }
    }

    async fn agent_status(&self) -> ApiResult<String> {
        let a = self
            .call_agent("agent.get", json!({"id": self.agent}))
            .await?;
        Ok(a["status"].as_str().unwrap_or_default().to_string())
    }

    async fn interrupt_agent(&self) -> ApiResult<()> {
        let status = self.agent_status().await?;
        if status != "running" && status != "blocked" {
            return Ok(());
        }
        tracing::info!(session = %self.id, agent = %self.agent, "voice barge-in: cancelling the agent's turn");
        self.call_agent("agent.cancel", json!({"id": self.agent}))
            .await?;
        Ok(())
    }

    async fn on_speech_started(&self) {
        let started = {
            let mut playback = paseo_core::lock(&self.playback);
            let started = playback.turn_ended.is_none();
            playback
                .turn_ended
                .get_or_insert_with(CancellationToken::new);
            started
        };
        self.emit("voice_input_state", json!({"isSpeaking": true}))
            .await;
        if started {
            self.abort().await;
        }
    }

    async fn on_speech_stopped(&self) {
        self.emit("voice_input_state", json!({"isSpeaking": false}))
            .await;
        self.emit(
            "activity_log",
            activity("system", "Transcribing audio...", None),
        )
        .await;
    }

    async fn on_transcript(&self, result: anyhow::Result<Heard>) {
        let (t, took) = match result {
            Ok(Heard {
                transcript,
                took,
                limited,
            }) => {
                if let Some(limited) = limited
                    && !self.stt_fell_back.swap(true, Ordering::SeqCst)
                {
                    tracing::warn!(session = %self.id, "{limited}; transcribing locally");
                    self.emit(
                        "activity_log",
                        activity(
                            "system",
                            &format!("{limited}. Transcribing with the local model instead."),
                            None,
                        ),
                    )
                    .await;
                }
                (transcript, took)
            }
            Err(e) => {
                self.end_user_turn();
                tracing::warn!(session = %self.id, "voice transcription failed: {e:#}");
                self.emit(
                    "activity_log",
                    activity("error", &format!("Transcription error: {e:#}"), None),
                )
                .await;
                // An empty transcript ends the turn, so the app listens again (TS commits the
                // turn and times out to an empty final transcript).
                self.emit(
                    "transcription_result",
                    json!({"text": "", "requestId": paseo_core::ids::new_id("vtr")}),
                )
                .await;
                return;
            }
        };
        let text = if t.low_confidence {
            String::new()
        } else {
            t.text.trim().to_string()
        };
        let duration = took.as_millis() as u64;
        let mut payload = json!({
            "text": text,
            "requestId": paseo_core::ids::new_id("vtr"),
            "duration": duration,
        });
        if let Some(l) = &t.language {
            payload["language"] = l.clone().into();
        }
        if let Some(a) = t.avg_logprob {
            payload["avgLogprob"] = a.into();
        }
        if t.low_confidence {
            payload["isLowConfidence"] = true.into();
        }
        tracing::info!(session = %self.id, chars = text.chars().count(), "voice transcription");
        self.emit("transcription_result", payload).await;
        if text.is_empty() {
            self.end_user_turn();
            return;
        }
        self.renew_abort();
        let mut meta = json!({"duration": duration});
        if let Some(l) = &t.language {
            meta["language"] = l.clone().into();
        }
        self.emit("activity_log", activity("transcript", &text, Some(meta)))
            .await;
        self.end_user_turn();
        let first = !self.prompted.swap(true, Ordering::SeqCst);
        let prompt = spoken_prompt(&text, first);
        let sent = self
            .call_agent("agent.prompt", json!({"id": self.agent, "text": prompt}))
            .await;
        // Spoken input interrupts a turn still running instead of waiting behind it (TS
        // `activeTurnBehavior: "interrupt"`).
        if let Ok(r) = &sent
            && r["queued"] == true
            && let Some(queued) = r["prompt"].as_str()
            && let Err(e) = self
                .call_agent(
                    "agent.queue.promote",
                    json!({"id": self.agent, "prompt": queued, "behavior": "interrupt"}),
                )
                .await
        {
            tracing::warn!(session = %self.id, "spoken prompt stays queued: {}", e.message);
        }
        if let Err(e) = sent {
            if first {
                self.prompted.store(false, Ordering::SeqCst);
            }
            tracing::warn!(session = %self.id, "spoken prompt failed: {}", e.message);
            self.emit(
                "activity_log",
                activity(
                    "error",
                    &format!("Failed to send spoken input: {}", e.message),
                    None,
                ),
            )
            .await;
        }
    }

    /// Synthesize `text` and wait until the app has played it (`generateAndWaitForPlayback`).
    /// Barge-in ends it early without an error.
    async fn speak(&self, text: &str) -> ApiResult<()> {
        let parts = segments::split(text).map_err(ApiError::bad_request)?;
        // Dropping the caller also drops this wait. No detached task can play it later.
        let abort = tokio::select! {
            biased;
            _ = self.stop.cancelled() => return Ok(()),
            abort = self.wait_to_speak() => abort,
        };
        let closed = || ApiError::unavailable("Session closed");
        let mut queue = parts.into_iter();
        let mut inflight = FuturesOrdered::new();
        let schedule = |inflight: &mut FuturesOrdered<_>,
                        queue: &mut std::vec::IntoIter<String>| {
            while inflight.len() < PREFETCH {
                let Some(segment) = queue.next() else { break };
                let (tts, fallback) = (self.tts.clone(), self.fallback.clone());
                inflight.push_back(async move {
                    let failure = match tts.synthesize(&segment).await {
                        Ok(audio) if !audio.bytes.is_empty() => return Ok((audio, None)),
                        Ok(_) => anyhow::anyhow!("{} returned empty speech audio", tts.id()),
                        Err(e) => e,
                    };
                    // Only the installed local engine is eligible. Never forward
                    // the user's speech to another cloud service on failure.
                    let Some(local) = fallback else {
                        return Err(failure);
                    };
                    match local.synthesize(&segment).await {
                        Ok(audio) if !audio.bytes.is_empty() => Ok((audio, Some(failure))),
                        Ok(_) => Err(failure.context("Default voice also returned empty audio")),
                        Err(e) => Err(failure.context(format!("Default voice also failed: {e:#}"))),
                    }
                });
            }
        };
        schedule(&mut inflight, &mut queue);
        let mut pending = VecDeque::<PendingPlayback<'_>>::new();
        let mut failure = None;
        loop {
            // Drain in send order, including when a later synthesis failed.
            if (pending.len() >= MAX_UNCONFIRMED || inflight.is_empty())
                && let Some(mut oldest) = pending.pop_front()
            {
                tokio::select! {
                    biased;
                    _ = self.stop.cancelled() => return Err(closed()),
                    _ = abort.cancelled() => return Ok(()),
                    r = &mut oldest.played => r.map_err(|_| closed())?,
                }
                continue;
            }
            let next = tokio::select! {
                biased;
                _ = self.stop.cancelled() => return Err(closed()),
                _ = abort.cancelled() => return Ok(()),
                r = inflight.next() => r,
            };
            let Some(result) = next else { break };
            schedule(&mut inflight, &mut queue);
            let audio = match result {
                Ok((a, failure)) => {
                    if let Some(failure) = failure
                        && !self.fell_back.swap(true, Ordering::SeqCst)
                    {
                        tracing::warn!(session = %self.id, "{failure:#}; speaking with the default voice");
                        self.emit(
                            "activity_log",
                            activity(
                                "system",
                                &format!("{failure:#}. Speaking with the default voice instead."),
                                None,
                            ),
                        )
                        .await;
                    }
                    a
                }
                Err(e) if abort.is_cancelled() => {
                    tracing::debug!("TTS failed after abort: {e:#}");
                    return Ok(());
                }
                Err(e) => {
                    self.emit("activity_log", activity("error", &format!("{e:#}"), None))
                        .await;
                    failure = Some(ApiError::unavailable(format!("{e:#}")));
                    inflight.clear();
                    continue;
                }
            };
            let audio_id = paseo_core::ids::new_id("aud");
            let (tx, rx) = oneshot::channel();
            paseo_core::lock(&self.playbacks).insert(audio_id.clone(), tx);
            pending.push_back(PendingPlayback {
                session: self,
                id: audio_id.clone(),
                played: rx,
            });
            self.emit(
                "audio_output",
                json!({
                    "id": format!("{audio_id}:0"),
                    "groupId": audio_id,
                    "chunkIndex": 0,
                    "isLastChunk": true,
                    "audio": B64.encode(&audio.bytes),
                    "format": audio.format,
                    "isVoiceMode": true,
                }),
            )
            .await;
        }
        if let Some(error) = failure {
            return Err(error);
        }
        self.emit("activity_log", activity("assistant", text, None))
            .await;
        Ok(())
    }
}

/// Engines one session runs with.
struct Engines {
    detector: Box<dyn TurnDetection>,
    detector_rate: u32,
    stt: Arc<dyn SpeechToText>,
    /// Transcribes when `stt` is rate limited: the default engine, if it is ready.
    fallback_stt: Option<Arc<dyn SpeechToText>>,
    language: String,
}

/// One finished turn's transcript.
struct Heard {
    transcript: Transcript,
    took: Duration,
    /// Set when `stt` was rate limited and the fallback transcribed.
    limited: Option<RateLimited>,
}

/// Transcribe one finished turn in one request; on a rate limit, with `fallback` when there is one.
async fn transcribe(
    stt: Arc<dyn SpeechToText>,
    fallback: Option<Arc<dyn SpeechToText>>,
    audio: Vec<i16>,
    rate: u32,
    language: String,
) -> anyhow::Result<Heard> {
    let started = Instant::now();
    let once = |stt: Arc<dyn SpeechToText>| {
        let pcm = to_bytes(&resample(&audio, rate, stt.sample_rate()));
        let language = language.clone();
        async move { stt.transcribe(pcm, Some(&language), None).await }
    };
    let heard = async {
        match once(stt).await {
            Ok(t) => Ok((t, None)),
            Err(e) => {
                let (Some(limited), Some(fb)) = (e.downcast_ref::<RateLimited>(), fallback) else {
                    return Err(e);
                };
                let limited = limited.clone();
                once(fb).await.map(|t| (t, Some(limited)))
            }
        }
    };
    match tokio::time::timeout(TRANSCRIPT_TIMEOUT, heard).await {
        Ok(r) => r.map(|(transcript, limited)| Heard {
            transcript,
            took: started.elapsed(),
            limited,
        }),
        Err(_) => {
            tracing::warn!(
                "voice_turn.final_transcript_timeout after {}s",
                TRANSCRIPT_TIMEOUT.as_secs()
            );
            Ok(Heard {
                transcript: Transcript::default(),
                took: started.elapsed(),
                limited: None,
            })
        }
    }
}

/// The turn loop (`createVoiceTurnController`): detector and transcription, one session.
async fn run(
    s: Arc<Session>,
    mut rx: tokio::sync::mpsc::Receiver<bytes::Bytes>,
    engines: Engines,
    rate: u32,
) {
    let Engines {
        mut detector,
        detector_rate,
        ..
    } = engines;
    let preroll = rate as usize * PREROLL_MS / 1000;
    let max = rate as usize * MAX_UTTERANCE_SECONDS;
    let mut carry: Option<u8> = None;
    let mut audio: Vec<i16> = Vec::new();
    let mut capturing = false;
    let mut pending = FuturesOrdered::new();
    let mut detector_failed = false;
    loop {
        tokio::select! {
            _ = s.stop.cancelled() => break,
            Some(result) = pending.next(), if !pending.is_empty() => s.on_transcript(result).await,
            bytes = rx.recv() => {
                let Some(bytes) = bytes else { break };
                let mut raw: Vec<u8> = carry.take().into_iter().collect();
                raw.extend_from_slice(&bytes);
                if raw.len() % 2 == 1 {
                    carry = raw.pop();
                }
                let samples: Vec<i16> = raw
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|b| i16::from_le_bytes(*b))
                    .collect();
                audio.extend_from_slice(&samples);
                let events = match detector.push(&resample(&samples, rate, detector_rate)).await {
                    Ok(events) => events,
                    // As in TS, the session keeps listening; the user hears of it once.
                    Err(e) => {
                        tracing::warn!(session = %s.id, "voice turn detection failed: {e:#}");
                        if !std::mem::replace(&mut detector_failed, true) {
                            s.emit(
                                "activity_log",
                                activity("error", &format!("Voice turn detection failed: {e:#}"), None),
                            )
                            .await;
                        }
                        Vec::new()
                    }
                };
                for event in events {
                    match event {
                        TurnEvent::SpeechStarted if !capturing => {
                            capturing = true;
                            // The utterance before this one is dropped if its transcript has
                            // not come back: only the latest reaches the agent (TS
                            // `handleSpeechStarted`).
                            pending = FuturesOrdered::new();
                            s.on_speech_started().await;
                        }
                        TurnEvent::SpeechStopped if capturing => {
                            capturing = false;
                            if let Err(e) = detector.reset().await {
                                tracing::warn!(session = %s.id, "voice turn detection reset failed: {e:#}");
                            }
                            let utterance = std::mem::take(&mut audio);
                            s.on_speech_stopped().await;
                            pending.push_back(transcribe(
                                engines.stt.clone(),
                                engines.fallback_stt.clone(),
                                utterance,
                                rate,
                                engines.language.clone(),
                            ));
                        }
                        _ => {}
                    }
                }
                let keep = if capturing { max } else { preroll };
                if audio.len() > keep {
                    audio.drain(..audio.len() - keep);
                }
            }
        }
    }
}

/// The voice service: sessions by id, and which session speaks for which agent.
pub struct Voice {
    settings: Arc<Settings>,
    sessions: Mutex<HashMap<String, Arc<Session>>>,
    by_agent: Mutex<HashMap<String, String>>,
    /// Agents on this host whose voice session runs on another host: agent id to that host.
    remote: Mutex<HashMap<String, String>>,
    /// Held while a session claims its agent and tells it voice mode is on, and while an ended
    /// session tells it voice mode is off, so the two reach the agent in order.
    agent_mode: tokio::sync::Mutex<()>,
}

/// Removes a session however its call ends, including an abort when the socket closes.
struct Registration {
    voice: Arc<Voice>,
    session: Arc<Session>,
}

impl Drop for Registration {
    fn drop(&mut self) {
        let s = &self.session;
        s.stop.cancel();
        paseo_core::lock(&s.playback).abort.cancel();
        // Calls waiting for playback acknowledgement see `stop` and answer "Session closed".
        paseo_core::lock(&s.playbacks).clear();
        paseo_core::lock(&self.voice.sessions).remove(&s.id);
        let mine = {
            let mut by_agent = paseo_core::lock(&self.voice.by_agent);
            let mine = by_agent.get(&s.agent) == Some(&s.id);
            if mine {
                by_agent.remove(&s.agent);
            }
            mine
        };
        // Tell the agent voice mode is off, unless another session took it over (TS
        // `disableVoiceModeForActiveAgent`).
        if mine {
            let (voice, s) = (self.voice.clone(), s.clone());
            tokio::spawn(async move {
                let _order = voice.agent_mode.lock().await;
                if paseo_core::lock(&voice.by_agent).contains_key(&s.agent) {
                    return;
                }
                let told = s.prompted.load(Ordering::SeqCst);
                s.set_agent_voice_mode(false, told.then(voice_off_block))
                    .await;
            });
        }
        // The agent's host relays its `speak` calls here; tell it to stop (best effort).
        if let (true, Some(host)) = (mine, s.agent_host.clone()) {
            let (ctx, agent) = (s.req.ctx.clone(), s.agent.clone());
            let via = ctx.host_id.clone();
            tokio::spawn(async move {
                let params = json!({"agent": agent, "via": via});
                if let Err(e) = ctx
                    .call(&Caller::Internal, Some(&host), "voice.detach", params)
                    .await
                {
                    tracing::debug!("voice.detach on {host}: {}", e.message);
                }
            });
        }
        tracing::info!(session = %s.id, agent = %s.agent, "voice mode ended");
    }
}

#[derive(Deserialize, JsonSchema)]
struct StartParams {
    /// The agent voice mode talks to.
    agent: String,
    /// Microphone audio format; defaults to `audio/pcm;rate=16000;bits=16`.
    #[serde(default)]
    mime: Option<String>,
    /// The cluster host the agent runs on, when it is not this one. Voice mode runs here, on the
    /// socket's host; agent calls go to `host`, and its `speak` calls come back here.
    #[serde(default)]
    host: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
struct AttachParams {
    agent: String,
    /// The host running the agent's voice session.
    via: String,
}

#[derive(Deserialize, JsonSchema)]
struct RelayParams {
    agent: String,
    text: String,
}

#[derive(Deserialize, JsonSchema)]
struct SessionParams {
    session: String,
}

#[derive(Deserialize, JsonSchema)]
struct PlayedParams {
    session: String,
    /// The `audio_output` id the app played.
    id: String,
}

#[derive(Deserialize, JsonSchema)]
struct SpeakParams {
    /// What to say, up to 4000 characters.
    text: String,
}

#[derive(Deserialize, JsonSchema)]
struct PatchParams {
    /// A `SpeechSettingsPatch`: `{dictation?: {enabled?, stt?}, voiceMode?: {enabled?, stt?, tts?, ...}}`;
    /// `null` deletes a field.
    patch: Value,
}

impl Voice {
    fn session_for(&self, id: &str, conn: Option<&ConnHandle>) -> ApiResult<Arc<Session>> {
        paseo_core::lock(&self.sessions)
            .get(id)
            .filter(|s| conn.is_some_and(|c| s.conn.same_connection(c)))
            .cloned()
            .ok_or_else(|| ApiError::not_found(format!("no voice session {id}")))
    }

    /// End sessions on this connection or for this agent: one voice conversation per socket, and
    /// one voice per agent.
    fn stop_overlapping(&self, conn: &ConnHandle, agent: &str) {
        for s in paseo_core::lock(&self.sessions).values() {
            if s.conn.same_connection(conn) || s.agent == agent {
                s.stop.cancel();
            }
        }
    }

    async fn start(self: &Arc<Self>, req: Req, p: StartParams) -> ApiResult<Done> {
        let req = Arc::new(req);
        let conn = req
            .conn
            .clone()
            .ok_or_else(|| ApiError::bad_request("voice mode needs a WebSocket connection"))?;
        let readiness = self.settings.readiness(true).await;
        self.settings.fetch_missing_models().await;
        let refused = |state: &settings::State| {
            ApiError::failed_precondition(state.message.clone()).with_data(json!({
                "reasonCode": state.reason_code,
                "retryable": state.retryable,
                "missingModelIds": state.missing_model_ids,
            }))
        };
        if let Some(state) = readiness.voice_unavailable() {
            return Err(refused(state));
        }
        let services = readiness.services;
        let (Some(turn), Some(stt), Some(tts)) = (services.turn, services.stt, services.tts) else {
            return Err(refused(&readiness.voice));
        };
        let mime = p
            .mime
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_MIME.into());
        let rate = pcm_rate(&mime)?;
        let agent_host = p
            .host
            .filter(|h| !h.is_empty() && !req.ctx.is_local_host(Some(h)));
        // The agent exists and the caller may see it.
        req.ctx
            .call(
                &req.caller,
                agent_host.as_deref(),
                "agent.get",
                json!({"id": p.agent}),
            )
            .await?;
        if let Some(host) = &agent_host {
            req.ctx
                .call(
                    &Caller::Internal,
                    Some(host),
                    "voice.attach",
                    json!({"agent": p.agent, "via": req.ctx.host_id}),
                )
                .await?;
        }
        // Load the models while the user starts talking (TS creates them with the session).
        for (part, prepare) in [
            ("speech-to-text", {
                let stt = stt.clone();
                tokio::spawn(async move { stt.prepare().await })
            }),
            ("text-to-speech", {
                let tts = tts.clone();
                tokio::spawn(async move { tts.prepare().await })
            }),
        ] {
            tokio::spawn(async move {
                if let Ok(Err(e)) = prepare.await {
                    tracing::warn!("voice {part} failed to load: {e:#}");
                }
            });
        }
        let detector = turn.session().await.map_err(|e| {
            ApiError::unavailable(format!("Voice turn detection failed to start: {e:#}"))
        })?;
        self.stop_overlapping(&conn, &p.agent);
        let (channel, rx) = conn.open_upload();
        let fallback = self.settings.fallback_tts(tts.id()).await;
        let fallback_stt = self.settings.fallback_stt(stt.id()).await;
        let session = Arc::new(Session {
            id: paseo_core::ids::new_id("vce"),
            agent: p.agent.clone(),
            agent_host,
            req: req.clone(),
            conn,
            tts,
            fallback,
            fell_back: AtomicBool::new(false),
            stt_fell_back: AtomicBool::new(false),
            stop: CancellationToken::new(),
            playback: Mutex::default(),
            playbacks: Mutex::new(HashMap::new()),
            closed_audio: Mutex::new(HashMap::new()),
            prompted: AtomicBool::new(false),
        });
        let order = self.agent_mode.lock().await;
        paseo_core::lock(&self.sessions).insert(session.id.clone(), session.clone());
        paseo_core::lock(&self.by_agent).insert(p.agent.clone(), session.id.clone());
        let _registration = Registration {
            voice: self.clone(),
            session: session.clone(),
        };
        session.set_agent_voice_mode(true, None).await;
        drop(order);
        tracing::info!(session = %session.id, agent = %p.agent, mime = %mime, "voice mode started");
        session
            .emit(
                "started",
                json!({"session": session.id, "channel": channel, "agentId": p.agent}),
            )
            .await;
        let engines = Engines {
            detector,
            detector_rate: turn.sample_rate(),
            stt,
            fallback_stt,
            language: services.language,
        };
        let cancel = req.ctx.cancel.clone();
        tokio::select! {
            () = run(session.clone(), rx, engines, rate) => {}
            () = cancel.cancelled() => {}
        }
        Ok(Done::ok())
    }

    async fn speak(&self, ctx: &paseo_core::Ctx, caller: &Caller, text: &str) -> ApiResult<Value> {
        let Caller::Agent { agent_id, .. } = caller else {
            return Err(ApiError::bad_request(
                "speak is only available to agent-scoped tool sessions",
            ));
        };
        let text = text.trim();
        if text.is_empty() {
            return Err(ApiError::bad_request("text is required"));
        }
        if text.chars().count() > MAX_SPEAK_CHARS {
            return Err(ApiError::bad_request(
                "text must be 4000 characters or fewer",
            ));
        }
        let via = paseo_core::lock(&self.remote)
            .get(agent_id.as_str())
            .cloned();
        if self.local_session(agent_id).is_none()
            && let Some(via) = via
        {
            tracing::info!(agent = %agent_id, via = %via, "voice speak relayed");
            return ctx
                .call(
                    &Caller::Internal,
                    Some(&via),
                    "voice.relay",
                    json!({"agent": agent_id, "text": text}),
                )
                .await;
        }
        self.speak_local(agent_id, text).await
    }

    fn local_session(&self, agent: &str) -> Option<Arc<Session>> {
        let id = paseo_core::lock(&self.by_agent).get(agent).cloned();
        id.and_then(|id| paseo_core::lock(&self.sessions).get(&id).cloned())
    }

    async fn speak_local(&self, agent: &str, text: &str) -> ApiResult<Value> {
        let session = self.local_session(agent).ok_or_else(|| {
            ApiError::failed_precondition(format!(
                "No speak handler registered for your session '{agent}'"
            ))
        })?;
        tracing::info!(session = %session.id, agent = %agent, chars = text.chars().count(), "voice speak");
        session.speak(text).await?;
        Ok(json!({"ok": true}))
    }
}

pub struct Deps {
    pub settings: Arc<Settings>,
}

pub fn register(reg: &mut Registry, deps: Deps) {
    reg.capability("speech");
    // `speech.<engine>` per engine, so clients offer only the engines this host has.
    for id in deps.settings.engine_ids() {
        reg.capability(&format!("speech.{id}"));
    }
    let voice = Arc::new(Voice {
        settings: deps.settings,
        sessions: Mutex::new(HashMap::new()),
        by_agent: Mutex::new(HashMap::new()),
        remote: Mutex::new(HashMap::new()),
        agent_mode: tokio::sync::Mutex::new(()),
    });

    let v = voice.clone();
    reg.method(
        "voice.start",
        MethodOpts::client(
            "Voice mode with an agent: stream microphone PCM on the returned channel; events carry speech state, transcripts and audio until voice.stop",
        ).permission(Permission::WorkspaceWrite),
        move |req, p: StartParams| {
            let v = v.clone();
            async move { v.start(req, p).await }
        },
    );

    let v = voice.clone();
    reg.method(
        "voice.stop",
        MethodOpts::client("End a voice session; its voice.start call returns")
            .permission(Permission::WorkspaceWrite),
        move |req, p: SessionParams| {
            let v = v.clone();
            async move {
                if let Ok(s) = v.session_for(&p.session, req.conn.as_ref()) {
                    s.stop.cancel();
                }
                Ok(Done::ok())
            }
        },
    );

    let v = voice.clone();
    reg.method(
        "voice.played",
        MethodOpts::client("The app finished playing an audio_output chunk")
            .permission(Permission::WorkspaceWrite),
        move |req, p: PlayedParams| {
            let v = v.clone();
            async move {
                // Playback the app finishes after the session ended is ignored, as in TS.
                if let Ok(s) = v.session_for(&p.session, req.conn.as_ref()) {
                    s.played(&p.id);
                }
                Ok(Done::ok())
            }
        },
    );

    let v = voice.clone();
    reg.method(
        "voice.abort",
        MethodOpts::client("Stop voice playback and the voice agent's running turn")
            .permission(Permission::WorkspaceWrite),
        move |req, p: SessionParams| {
            let v = v.clone();
            async move {
                v.session_for(&p.session, req.conn.as_ref())?.abort().await;
                Ok(Done::ok())
            }
        },
    );

    let v = voice.clone();
    reg.method(
        "voice.speak",
        MethodOpts::agent(
            "Speak text to the user via daemon-managed voice output. Blocks until playback completes.",
        ).permission(Permission::WorkspaceWrite)
        .mcp(),
        move |req, p: SpeakParams| {
            let v = v.clone();
            async move { v.speak(&req.ctx, &req.caller, &p.text).await }
        },
    );

    let v = voice.clone();
    reg.method(
        "voice.attach",
        MethodOpts::internal(
            "An agent on this host is in voice mode on host `via`: relay its speak calls there",
        ),
        move |_req, p: AttachParams| {
            let v = v.clone();
            async move {
                paseo_core::lock(&v.remote).insert(p.agent, p.via);
                Ok(Done::ok())
            }
        },
    );

    let v = voice.clone();
    reg.method(
        "voice.detach",
        MethodOpts::internal("Undo voice.attach, unless another host attached the agent since"),
        move |_req, p: AttachParams| {
            let v = v.clone();
            async move {
                let mut remote = paseo_core::lock(&v.remote);
                if remote.get(&p.agent) == Some(&p.via) {
                    remote.remove(&p.agent);
                }
                Ok(Done::ok())
            }
        },
    );

    let v = voice.clone();
    reg.method(
        "voice.relay",
        MethodOpts::internal("speak for an agent on another host whose voice session runs here"),
        move |_req, p: RelayParams| {
            let v = v.clone();
            async move { v.speak_local(&p.agent, &p.text).await }
        },
    );

    let v = voice.clone();
    reg.method(
        "speech.settings.get",
        MethodOpts::client(
            "Speech settings as config.json `features` carries them, and which come from the environment",
        ).permission(Permission::DaemonRead),
        move |_req, _: Empty| {
            let v = v.clone();
            async move { Ok(v.settings.read()) }
        },
    );

    let v = voice.clone();
    reg.method(
        "speech.settings.patch",
        MethodOpts::client("Change speech settings; answers like speech.settings.get")
            .permission(Permission::DaemonManage),
        move |_req, p: PatchParams| {
            let v = v.clone();
            async move {
                v.settings.patch(&p.patch).await?;
                tracing::info!("speech settings changed");
                v.settings.fetch_missing_models().await;
                Ok(v.settings.read())
            }
        },
    );

    let v = voice.clone();
    reg.method(
        "speech.readiness",
        MethodOpts::client("Whether voice mode and dictation can run now, and why not")
            .permission(Permission::DaemonRead),
        move |req, _: Empty| {
            let v = v.clone();
            async move {
                let dictation = req
                    .ctx
                    .capabilities()
                    .await
                    .iter()
                    .any(|c| c == "dictation");
                let r = v.settings.readiness(dictation).await;
                v.settings.fetch_missing_models().await;
                Ok(r.to_json())
            }
        },
    );

    let v = voice.clone();
    reg.method(
        "speech.local_models.list",
        MethodOpts::client(
            "Local speech models, their install state, and which ones voice mode uses",
        )
        .permission(Permission::DaemonRead),
        move |_req, _: Empty| {
            let v = v.clone();
            async move {
                let (sources, in_use) = v.settings.model_sources();
                let mut models = Vec::new();
                for source in sources {
                    for m in source.list().await {
                        models.push(model_json(&m, in_use.contains(&m.id)));
                    }
                }
                Ok(json!({"models": models}))
            }
        },
    );

    let v = voice.clone();
    reg.method(
        "speech.local_models.download",
        MethodOpts::client(
            "Start downloading a local speech model; answers once it starts, list shows progress",
        ).permission(Permission::DaemonManage),
        move |_req, p: ModelParams| {
            let v = v.clone();
            async move {
                let (sources, _) = v.settings.model_sources();
                let source = sources
                    .into_iter()
                    .find(|s| {
                        s.knows(SpeechPart::SpeechToText, &p.model_id)
                            || s.knows(SpeechPart::TextToSpeech, &p.model_id)
                    })
                    .ok_or_else(|| {
                        ApiError::bad_request(format!(
                            "Unknown local speech model: {}",
                            p.model_id
                        ))
                    })?;
                let settings = v.settings.clone();
                tokio::spawn(async move {
                    match source.download(&p.model_id).await {
                        Ok(()) => settings.fetch_missing_models().await,
                        Err(e) => tracing::warn!(model = %p.model_id, "local speech model download failed: {e:#}"),
                    }
                });
                Ok(Done::ok())
            }
        },
    );

    let v = voice.clone();
    reg.method(
        "speech.local_models.delete",
        MethodOpts::client("Delete a local speech model voice mode does not use")
            .permission(Permission::DaemonManage),
        move |_req, p: ModelParams| {
            let v = v.clone();
            async move {
                let (sources, in_use) = v.settings.model_sources();
                let source = sources
                    .into_iter()
                    .find(|s| {
                        s.knows(SpeechPart::SpeechToText, &p.model_id)
                            || s.knows(SpeechPart::TextToSpeech, &p.model_id)
                    })
                    .ok_or_else(|| {
                        ApiError::bad_request(format!("Unknown local speech model: {}", p.model_id))
                    })?;
                if in_use
                    .iter()
                    .any(|id| id.eq_ignore_ascii_case(p.model_id.trim()))
                {
                    return Err(ApiError::failed_precondition(format!(
                        "{} is selected for dictation or voice mode. Choose another model first.",
                        p.model_id
                    )));
                }
                source
                    .delete(&p.model_id)
                    .await
                    .map_err(|e| ApiError::failed_precondition(format!("{e:#}")))?;
                Ok(Done::ok())
            }
        },
    );

    // Models voice mode needs start downloading when the daemon starts.
    let settings = voice.settings.clone();
    tokio::spawn(async move { settings.fetch_missing_models().await });
}

/// `LocalSpeechModel` on the wire (`toWireModel`).
fn model_json(m: &paseo_plugin::SpeechModel, in_use: bool) -> Value {
    let status = match &m.state {
        ModelState::Installed => "installed",
        ModelState::NotInstalled => "not_installed",
        ModelState::Downloading { .. } => "downloading",
        ModelState::Extracting => "extracting",
        ModelState::Failed { .. } => "failed",
    };
    let mut v = json!({
        "id": m.id,
        "kind": if m.part == SpeechPart::TextToSpeech { "tts" } else { "stt" },
        "label": m.label,
        "description": m.description,
        "languages": m.languages,
        "downloadSizeBytes": m.download_size_bytes,
        "isDefault": m.is_default,
        "inUse": in_use,
        "status": status,
    });
    match &m.state {
        ModelState::Downloading {
            received_bytes,
            total_bytes,
        } => {
            v["receivedBytes"] = json!(received_bytes);
            v["totalBytes"] = json!(total_bytes);
        }
        ModelState::Failed { error } => v["error"] = json!(error),
        _ => {}
    }
    v
}

#[derive(Deserialize, JsonSchema)]
struct ModelParams {
    #[serde(rename = "modelId")]
    model_id: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pcm_rates() {
        assert_eq!(pcm_rate("audio/pcm;rate=16000;bits=16").ok(), Some(16_000));
        assert_eq!(pcm_rate("audio/pcm; rate=48000").ok(), Some(48_000));
        assert!(pcm_rate("audio/ogg").is_err());
        assert!(pcm_rate("audio/pcm;bits=8").is_err());
    }

    #[test]
    fn resampling_keeps_length_proportional() {
        let s: Vec<i16> = (0..480).map(|i| i as i16).collect();
        assert_eq!(resample(&s, 48_000, 16_000).len(), 160);
        assert_eq!(resample(&s, 16_000, 16_000), s);
        assert_eq!(resample(&s, 16_000, 24_000).len(), 720);
    }

    #[test]
    fn the_first_spoken_prompt_carries_the_voice_block() {
        let first = spoken_prompt("hi", true);
        assert!(first.starts_with("<paseo_voice_mode>\nPaseo voice mode is now on."));
        assert!(first.ends_with(&wrap_spoken_input("hi")));
        assert_eq!(spoken_prompt("hi", false), wrap_spoken_input("hi"));
    }
}
