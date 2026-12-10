//! Text to speech segments (`splitTextForTts` in `agent/tts-manager.ts`): sentences, then clauses,
//! then words, each segment at most [`MAX_SEGMENT_CHARS`] characters.

pub const MAX_SEGMENT_CHARS: usize = 260;

/// Split after each character in `ends` that is followed by whitespace, like the TS
/// `split(/(?<=[.!?])\s+/)`.
fn split_after(text: &str, ends: &[char]) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        current.push(c);
        if ends.contains(&c) && chars.peek().is_some_and(|n| n.is_whitespace()) {
            while chars.peek().is_some_and(|n| n.is_whitespace()) {
                chars.next();
            }
            parts.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        parts.push(current);
    }
    parts
}

fn len(s: &str) -> usize {
    s.chars().count()
}

/// The byte index of the `n`th character, or the end.
fn char_index(s: &str, n: usize) -> usize {
    s.char_indices().nth(n).map_or(s.len(), |(i, _)| i)
}

fn split_oversized(fragment: &str, max: usize) -> Vec<String> {
    let trimmed = fragment.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if len(trimmed) <= max {
        return vec![trimmed.to_string()];
    }
    let clauses = split_after(trimmed, &[',', ';', ':']);
    if clauses.len() > 1 {
        let mut parts = Vec::new();
        let mut current = String::new();
        for clause in clauses {
            let clause = clause.trim();
            if clause.is_empty() {
                continue;
            }
            if len(clause) > max {
                if !current.trim().is_empty() {
                    parts.push(current.trim().to_string());
                }
                current.clear();
                parts.extend(split_oversized(clause, max));
                continue;
            }
            if current.is_empty() {
                current = clause.to_string();
                continue;
            }
            let candidate = format!("{current} {clause}");
            if len(&candidate) <= max {
                current = candidate;
                continue;
            }
            parts.push(current.trim().to_string());
            current = clause.to_string();
        }
        if !current.trim().is_empty() {
            parts.push(current.trim().to_string());
        }
        if parts.len() > 1 || parts.first().map(String::as_str) != Some(trimmed) {
            return parts;
        }
    }
    let mut parts = Vec::new();
    let mut remaining = trimmed.to_string();
    while len(&remaining) > max {
        // The last space at or before `max` characters, unless it leaves under half a segment.
        let limit = char_index(&remaining, max + 1);
        let space = remaining[..limit.min(remaining.len())].rfind(' ');
        let cut = match space {
            Some(i) if len(&remaining[..i]) >= max / 2 => i,
            _ => char_index(&remaining, max),
        };
        parts.push(remaining[..cut].trim().to_string());
        remaining = remaining[cut..].trim().to_string();
    }
    if !remaining.is_empty() {
        parts.push(remaining);
    }
    parts
}

/// Segments to synthesize, in order. Errors on empty text.
pub fn split(text: &str) -> Result<Vec<String>, &'static str> {
    let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return Err("Cannot synthesize empty text");
    }
    Ok(split_after(&normalized, &['.', '!', '?'])
        .iter()
        .flat_map(|s| split_oversized(s, MAX_SEGMENT_CHARS))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentences_become_segments() {
        assert_eq!(
            split("Hello there.  How are you?\nFine!").ok(),
            Some(vec![
                "Hello there.".to_string(),
                "How are you?".into(),
                "Fine!".into()
            ])
        );
        assert_eq!(split("version 1.2 works").ok().map(|s| s.len()), Some(1));
        assert!(split("   ").is_err());
    }

    #[test]
    fn long_sentences_split_on_clauses_then_words() -> Result<(), &'static str> {
        let clause = "word ".repeat(30);
        let sentence = format!("{}, {}, {}.", clause.trim(), clause.trim(), clause.trim());
        let parts = split(&sentence)?;
        assert!(parts.len() >= 2, "{parts:?}");
        assert!(parts.iter().all(|p| p.chars().count() <= MAX_SEGMENT_CHARS));
        assert_eq!(parts.join(" "), sentence);

        let words = "abcdefghij ".repeat(60);
        let parts = split(&words)?;
        assert!(parts.iter().all(|p| p.chars().count() <= MAX_SEGMENT_CHARS));
        assert_eq!(parts.join(" "), words.trim());

        let blob = "x".repeat(600);
        let parts = split(&blob)?;
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            [260, 260, 80]
        );
        Ok(())
    }
}
