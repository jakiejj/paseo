//! A stand-in `local` turn detector for voice mode tests: the Silero boundary state machine over an
//! energy detector, so tests can drive turns with synthesized tones and no speech worker.

use std::sync::Arc;

use paseo_plugin::{SpeechEngine, SpeechSite, TurnDetection, TurnDetector, TurnEvent};

const SAMPLE_RATE: u32 = 16_000;
const WINDOW: usize = 512;
const CONFIRM_MS: f64 = 800.0;
const SILENCE_MS: f64 = 1000.0;
/// RMS (full scale 1.0) a voiced window must reach: about -42 dBFS.
const MIN_LEVEL: f64 = 0.008;
/// A voiced window is this many times the noise level.
const NOISE_RATIO: f64 = 3.0;
/// How fast the noise level follows quieter windows, and louder ones while nobody speaks.
const NOISE_FALL: f64 = 0.2;
const NOISE_RISE: f64 = 0.01;

/// Turn detection, and a fake local voice for the rate-limit fallback; speech-to-text comes from
/// `openai` in these tests.
pub struct LocalEngine;

impl SpeechEngine for LocalEngine {
    fn id(&self) -> &str {
        "local"
    }

    fn turn_detector(&self, _site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn TurnDetector>>> {
        Ok(Some(Arc::new(EnergyVad)))
    }

    fn text_to_speech(
        &self,
        _site: &SpeechSite,
    ) -> anyhow::Result<Option<Arc<dyn paseo_plugin::TextToSpeech>>> {
        Ok(Some(Arc::new(FakeLocalVoice)))
    }
}

/// [`LocalEngine`] that also transcribes, as [`LOCAL_TRANSCRIPT`], for the speech-to-text
/// rate-limit fallback.
pub struct LocalEngineWithStt;

pub const LOCAL_TRANSCRIPT: &str = "heard locally";

impl SpeechEngine for LocalEngineWithStt {
    fn id(&self) -> &str {
        "local"
    }

    fn turn_detector(&self, site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn TurnDetector>>> {
        LocalEngine.turn_detector(site)
    }

    fn text_to_speech(
        &self,
        site: &SpeechSite,
    ) -> anyhow::Result<Option<Arc<dyn paseo_plugin::TextToSpeech>>> {
        LocalEngine.text_to_speech(site)
    }

    fn speech_to_text(
        &self,
        _site: &SpeechSite,
    ) -> anyhow::Result<Option<Arc<dyn paseo_plugin::SpeechToText>>> {
        Ok(Some(Arc::new(FakeLocalEars)))
    }
}

struct FakeLocalEars;

#[async_trait::async_trait]
impl paseo_plugin::SpeechToText for FakeLocalEars {
    fn id(&self) -> &str {
        "local"
    }

    fn sample_rate(&self) -> u32 {
        SAMPLE_RATE
    }

    async fn transcribe(
        &self,
        _pcm16le: Vec<u8>,
        _language: Option<&str>,
        _prompt: Option<&str>,
    ) -> anyhow::Result<paseo_plugin::Transcript> {
        Ok(paseo_plugin::Transcript {
            text: LOCAL_TRANSCRIPT.into(),
            ..paseo_plugin::Transcript::default()
        })
    }
}

/// Speaks [`LOCAL_AUDIO`], so tests can tell the local voice from a cloud one.
struct FakeLocalVoice;

pub const LOCAL_AUDIO: &[u8] = b"LO";

#[async_trait::async_trait]
impl paseo_plugin::TextToSpeech for FakeLocalVoice {
    fn id(&self) -> &str {
        "local"
    }

    async fn synthesize(&self, text: &str) -> anyhow::Result<paseo_plugin::SpeechAudio> {
        anyhow::ensure!(text != "Fail synthesis.", "Local synthesis failed");
        Ok(paseo_plugin::SpeechAudio {
            bytes: LOCAL_AUDIO.to_vec(),
            format: "pcm;rate=16000".into(),
        })
    }
}

struct EnergyVad;

#[async_trait::async_trait]
impl TurnDetector for EnergyVad {
    fn id(&self) -> &str {
        "local"
    }

    fn sample_rate(&self) -> u32 {
        SAMPLE_RATE
    }

    async fn session(&self) -> anyhow::Result<Box<dyn TurnDetection>> {
        Ok(Box::new(EnergyVadSession::default()))
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Idle,
    Confirming { started_at: f64 },
    Speaking,
    Ending { started_at: f64 },
}

#[derive(Debug)]
struct EnergyVadSession {
    pending: Vec<i16>,
    noise: Option<f64>,
    phase: Phase,
    now_ms: f64,
}

impl Default for EnergyVadSession {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            noise: None,
            phase: Phase::Idle,
            now_ms: 0.0,
        }
    }
}

const MS_PER_WINDOW: f64 = WINDOW as f64 * 1000.0 / SAMPLE_RATE as f64;

impl EnergyVadSession {
    fn detect(&mut self, window: &[i16]) -> bool {
        let sum: f64 = window
            .iter()
            .map(|&s| {
                let v = f64::from(s) / 32768.0;
                v * v
            })
            .sum();
        let rms = (sum / window.len() as f64).sqrt();
        let noise = *self.noise.get_or_insert(rms);
        let voiced = rms >= MIN_LEVEL && rms >= noise * NOISE_RATIO;
        // Track the background: fall quickly to quieter windows, creep up only while no one speaks.
        let next = if rms < noise {
            noise + (rms - noise) * NOISE_FALL
        } else if !voiced {
            noise + (rms - noise) * NOISE_RISE
        } else {
            noise
        };
        self.noise = Some(next.max(1e-5));
        voiced
    }

    fn step(&mut self, detected: bool) -> Option<TurnEvent> {
        let now = self.now_ms;
        match self.phase {
            Phase::Idle => {
                if detected {
                    self.phase = Phase::Confirming { started_at: now };
                }
                None
            }
            Phase::Confirming { started_at } => {
                if !detected {
                    self.phase = Phase::Idle;
                    return None;
                }
                if now - started_at >= CONFIRM_MS {
                    self.phase = Phase::Speaking;
                    return Some(TurnEvent::SpeechStarted);
                }
                None
            }
            Phase::Speaking => {
                if !detected {
                    self.phase = Phase::Ending { started_at: now };
                }
                None
            }
            Phase::Ending { started_at } => {
                if detected {
                    self.phase = Phase::Speaking;
                    return None;
                }
                if now - started_at >= SILENCE_MS {
                    self.phase = Phase::Idle;
                    return Some(TurnEvent::SpeechStopped);
                }
                None
            }
        }
    }
}

#[async_trait::async_trait]
impl TurnDetection for EnergyVadSession {
    async fn push(&mut self, samples: &[i16]) -> anyhow::Result<Vec<TurnEvent>> {
        self.pending.extend_from_slice(samples);
        let mut events = Vec::new();
        let mut start = 0;
        while self.pending.len() - start >= WINDOW {
            let window = self.pending[start..start + WINDOW].to_vec();
            start += WINDOW;
            let detected = self.detect(&window);
            self.now_ms += MS_PER_WINDOW;
            events.extend(self.step(detected));
        }
        self.pending.drain(..start);
        Ok(events)
    }

    async fn reset(&mut self) -> anyhow::Result<()> {
        self.pending.clear();
        self.phase = Phase::Idle;
        Ok(())
    }
}

/// [`LocalEngineWithStt`] whose turn detector fails its first push, as a crashed worker would.
pub struct LocalEngineFlakyVad;

impl SpeechEngine for LocalEngineFlakyVad {
    fn id(&self) -> &str {
        "local"
    }

    fn turn_detector(&self, _site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn TurnDetector>>> {
        Ok(Some(Arc::new(FlakyVad)))
    }

    fn text_to_speech(
        &self,
        site: &SpeechSite,
    ) -> anyhow::Result<Option<Arc<dyn paseo_plugin::TextToSpeech>>> {
        LocalEngine.text_to_speech(site)
    }

    fn speech_to_text(
        &self,
        site: &SpeechSite,
    ) -> anyhow::Result<Option<Arc<dyn paseo_plugin::SpeechToText>>> {
        LocalEngineWithStt.speech_to_text(site)
    }
}

struct FlakyVad;

#[async_trait::async_trait]
impl TurnDetector for FlakyVad {
    fn id(&self) -> &str {
        "local"
    }

    fn sample_rate(&self) -> u32 {
        SAMPLE_RATE
    }

    async fn session(&self) -> anyhow::Result<Box<dyn TurnDetection>> {
        Ok(Box::new(FlakySession {
            failed: false,
            inner: EnergyVadSession::default(),
        }))
    }
}

struct FlakySession {
    failed: bool,
    inner: EnergyVadSession,
}

#[async_trait::async_trait]
impl TurnDetection for FlakySession {
    async fn push(&mut self, samples: &[i16]) -> anyhow::Result<Vec<TurnEvent>> {
        if !self.failed {
            self.failed = true;
            anyhow::bail!("detector hiccup");
        }
        self.inner.push(samples).await
    }

    async fn reset(&mut self) -> anyhow::Result<()> {
        self.inner.reset().await
    }
}
