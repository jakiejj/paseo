//! The `local` engine's turn detection. The boundary state machine is the TS
//! `SherpaSileroVadSession` one (`silero-vad-session.ts`): speech has to last `CONFIRM_MS` before
//! `speech_started`, and silence `SILENCE_MS` before `speech_stopped`. Each 512-sample window is
//! voiced when its RMS level clears both an absolute floor and a multiple of the tracked noise
//! level, which stands in for the Silero probability.

use std::sync::Arc;

use paseo_plugin::{SpeechEngine, SpeechSite, TurnDetection, TurnDetector, TurnEvent};

pub const SAMPLE_RATE: u32 = 16_000;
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

pub struct LocalEngine;

impl SpeechEngine for LocalEngine {
    fn id(&self) -> &str {
        "local"
    }

    fn turn_detector(&self, _site: &SpeechSite) -> anyhow::Result<Option<Arc<dyn TurnDetector>>> {
        Ok(Some(Arc::new(EnergyVad)))
    }
}

pub struct EnergyVad;

impl TurnDetector for EnergyVad {
    fn id(&self) -> &str {
        "local"
    }

    fn sample_rate(&self) -> u32 {
        SAMPLE_RATE
    }

    fn session(&self) -> Box<dyn TurnDetection> {
        Box::new(EnergyVadSession::default())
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
pub struct EnergyVadSession {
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

impl TurnDetection for EnergyVadSession {
    fn push(&mut self, samples: &[i16]) -> Vec<TurnEvent> {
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
        events
    }

    fn reset(&mut self) {
        self.pending.clear();
        self.phase = Phase::Idle;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(ms: u32, amplitude: f64) -> Vec<i16> {
        let n = (SAMPLE_RATE * ms / 1000) as usize;
        (0..n)
            .map(|i| {
                let t = i as f64 / f64::from(SAMPLE_RATE);
                (amplitude * 32767.0 * (2.0 * std::f64::consts::PI * 220.0 * t).sin()) as i16
            })
            .collect()
    }

    #[test]
    fn speech_needs_confirming_and_silence_ends_it() {
        let mut s = EnergyVadSession::default();
        assert!(s.push(&tone(500, 0.0005)).is_empty(), "background noise");
        assert!(s.push(&tone(300, 0.3)).is_empty(), "too short to confirm");
        assert!(s.push(&tone(500, 0.0005)).is_empty());
        let started = s.push(&tone(1200, 0.3));
        assert_eq!(started, vec![TurnEvent::SpeechStarted]);
        assert!(
            s.push(&tone(500, 0.0005)).is_empty(),
            "a pause shorter than the silence"
        );
        assert!(s.push(&tone(400, 0.3)).is_empty(), "speech resumed");
        assert_eq!(s.push(&tone(1300, 0.0005)), vec![TurnEvent::SpeechStopped]);
    }

    #[test]
    fn steady_loud_noise_never_counts_as_speech_after_it_is_learned() {
        let mut s = EnergyVadSession::default();
        // Starts loud: the first window sets the noise level, so it is not 3x louder than itself.
        assert!(s.push(&tone(3000, 0.05)).is_empty());
    }

    #[test]
    fn pushes_carry_partial_windows_over() {
        let mut s = EnergyVadSession::default();
        let quiet = tone(200, 0.0005);
        s.push(&quiet);
        let loud = tone(1500, 0.3);
        let mut events = Vec::new();
        for chunk in loud.chunks(100) {
            events.extend(s.push(chunk));
        }
        assert_eq!(events, vec![TurnEvent::SpeechStarted]);
    }
}
