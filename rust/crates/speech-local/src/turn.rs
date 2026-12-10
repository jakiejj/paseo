//! Turn boundaries from a per-window speech flag, the TS `SherpaSileroVadSession` state machine
//! (`silero-vad-session.ts`): speech has to last `CONFIRM_MS` before `speech_started`, and
//! silence `SILENCE_MS` before `speech_stopped`. Time is counted in samples, not wall time.

use crate::protocol::VadEvent;

pub const SAMPLE_RATE: u32 = 16_000;
pub const WINDOW: usize = 512;
pub const CONFIRM_MS: f64 = 800.0;
pub const SILENCE_MS: f64 = 1000.0;
pub const MS_PER_WINDOW: f64 = WINDOW as f64 * 1000.0 / SAMPLE_RATE as f64;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Idle,
    Confirming { started_at: f64 },
    Speaking,
    Ending { started_at: f64 },
}

#[derive(Debug, Clone)]
pub struct Boundaries {
    phase: Phase,
    now_ms: f64,
}

impl Default for Boundaries {
    fn default() -> Self {
        Self {
            phase: Phase::Idle,
            now_ms: 0.0,
        }
    }
}

impl Boundaries {
    /// One window: whether the detector heard speech in it.
    pub fn step(&mut self, detected: bool) -> Option<VadEvent> {
        self.now_ms += MS_PER_WINDOW;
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
                    return Some(VadEvent::SpeechStarted);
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
                    return Some(VadEvent::SpeechStopped);
                }
                None
            }
        }
    }

    pub fn reset(&mut self) {
        self.phase = Phase::Idle;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(b: &mut Boundaries, detected: bool, ms: f64) -> Vec<VadEvent> {
        let windows = (ms / MS_PER_WINDOW).ceil() as usize;
        (0..windows).filter_map(|_| b.step(detected)).collect()
    }

    #[test]
    fn speech_needs_confirming_and_silence_ends_it() {
        let mut b = Boundaries::default();
        assert!(run(&mut b, true, 300.0).is_empty(), "too short to confirm");
        assert!(run(&mut b, false, 200.0).is_empty());
        assert_eq!(run(&mut b, true, 1200.0), vec![VadEvent::SpeechStarted]);
        assert!(run(&mut b, false, 500.0).is_empty(), "a short pause");
        assert!(run(&mut b, true, 300.0).is_empty(), "speech resumed");
        assert_eq!(run(&mut b, false, 1300.0), vec![VadEvent::SpeechStopped]);
    }
}
