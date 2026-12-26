//! Long recordings, cut into pieces a speech-to-text model can take. Whisper hears only the first
//! 30 seconds of a clip, and Parakeet's memory grows with the square of the length: about 13
//! minutes in one piece crashed the worker. TS cuts at 15 seconds while the audio arrives; here
//! the whole clip is at hand, so the cut goes where it is quietest.

use crate::turn::SAMPLE_RATE;

const SECOND: usize = SAMPLE_RATE as usize;
/// Under Whisper's 30 seconds.
const LONGEST: usize = 25 * SECOND;
/// The cut falls in the last part of a piece.
const SEARCH: usize = 5 * SECOND;
/// How much sound decides what is quiet.
const FRAME: usize = SECOND / 10;

/// `samples` in order, in pieces of at most 25 seconds.
pub fn pieces(mut samples: &[i16]) -> Vec<&[i16]> {
    let mut out = Vec::new();
    while samples.len() > LONGEST {
        let start = LONGEST - SEARCH;
        let quietest = samples[start..LONGEST]
            .chunks_exact(FRAME)
            .enumerate()
            .min_by_key(|(_, frame)| {
                frame
                    .iter()
                    .map(|s| u64::from(s.unsigned_abs()))
                    .sum::<u64>()
            })
            .map_or(0, |(i, _)| i);
        let (piece, rest) = samples.split_at(start + quietest * FRAME + FRAME / 2);
        out.push(piece);
        samples = rest;
    }
    if !samples.is_empty() {
        out.push(samples);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_clip_is_cut_at_its_pauses_and_loses_nothing() {
        // Loud, with a pause of 0.3 s every 7 s.
        let clip: Vec<i16> = (0..810 * SECOND)
            .map(|i| match i % (7 * SECOND) < 3 * FRAME {
                true => 0,
                false => 8_000 + (i % 100) as i16,
            })
            .collect();
        let pieces = pieces(&clip);
        assert_eq!(pieces.concat(), clip);
        assert!(pieces.iter().all(|p| p.len() <= LONGEST));
        let mut at = 0;
        for piece in &pieces[..pieces.len() - 1] {
            at += piece.len();
            // Not every 5 s window holds a pause; a cut that found one is inside it.
            let has_pause = (at.saturating_sub(SEARCH)..at).any(|i| clip[i] == 0);
            assert!(clip[at] == 0 || !has_pause, "cut in speech at {at}");
        }
    }

    #[test]
    fn a_short_clip_stays_whole() {
        assert_eq!(pieces(&[1; LONGEST]).len(), 1);
        assert_eq!(pieces(&[1; LONGEST + 1]).len(), 2);
        assert!(pieces(&[]).is_empty());
    }
}
