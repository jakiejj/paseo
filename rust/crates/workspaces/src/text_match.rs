//! Ranked text matching for archive search, ported from Paseo's
//! `packages/protocol/src/search/text-match.ts` and `archived-workspace-match.ts`.
//!
//! The app ranks the archive heads it holds with the TypeScript matcher, so the host must accept
//! the same rows: a row the app shows on a keystroke is one `workspace.archive.list` also returns.
//! Keep the tiers, the typo budget and the match classes identical to the TypeScript.

// JS measures token lengths and edit distances in UTF-16 code units.
fn lower(text: &str) -> Vec<u16> {
    text.to_lowercase().encode_utf16().collect()
}

fn is_word_char(ch: u16) -> bool {
    u8::try_from(ch).is_ok_and(|c| c.is_ascii_alphanumeric())
}

fn whitespace(c: char) -> bool {
    c == '\u{feff}' || (c.is_whitespace() && c != '\u{85}')
}

fn subsequence(query: &[u16], text: &[u16]) -> bool {
    let mut index = 0;
    for &ch in text {
        if char::from_u32(ch.into()).is_some_and(whitespace) {
            index = 0;
        } else if ch == query[index] {
            index += 1;
            if index == query.len() {
                return true;
            }
        }
    }
    false
}

/// Damerau-Levenshtein distance, abandoned as soon as every cell in a row is over budget.
fn bounded_edit_distance(query: &[u16], word: &[u16], budget: usize) -> Option<usize> {
    if query.len().abs_diff(word.len()) > budget {
        return None;
    }
    let mut two_back: Vec<usize> = Vec::new();
    let mut previous: Vec<usize> = (0..=word.len()).collect();
    for qi in 1..=query.len() {
        let mut current = vec![qi];
        let mut row_best = qi;
        for wi in 1..=word.len() {
            let substitution = usize::from(query[qi - 1] != word[wi - 1]);
            let mut cost = (current[wi - 1] + 1)
                .min(previous[wi] + 1)
                .min(previous[wi - 1] + substitution);
            if qi > 1 && wi > 1 && query[qi - 1] == word[wi - 2] && query[qi - 2] == word[wi - 1] {
                cost = cost.min(two_back[wi - 2] + 1);
            }
            current.push(cost);
            row_best = row_best.min(cost);
        }
        if row_best > budget {
            return None;
        }
        two_back = previous;
        previous = current;
    }
    let distance = previous[word.len()];
    (distance <= budget).then_some(distance)
}

/// True when the two differ only by one swap of neighbouring characters.
fn is_adjacent_transposition(query: &[u16], word: &[u16]) -> bool {
    if query.len() != word.len() {
        return false;
    }
    let mut i = 0;
    while i < query.len() && query[i] == word[i] {
        i += 1;
    }
    if i + 1 >= query.len() {
        return false;
    }
    query[i] == word[i + 1] && query[i + 1] == word[i] && query[i + 2..] == word[i + 2..]
}

/// Compare each ASCII word and its leading slices so a typo in a prefix still matches.
fn fuzzy(query: &[u16], text: &[u16]) -> bool {
    let budget = match query.len() {
        0..=3 => return false,
        4..=7 => 1,
        _ => 2,
    };
    text.split(|&ch| !is_word_char(ch)).any(|word| {
        if query.len() == 4 {
            return word
                .get(..4)
                .is_some_and(|prefix| is_adjacent_transposition(query, prefix));
        }
        [query.len(), query.len() + budget, word.len()]
            .into_iter()
            .filter_map(|len| word.get(..len))
            .any(|candidate| bounded_edit_distance(query, candidate, budget).is_some())
    })
}

/// How closely a query matched: every token at a word boundary, some token inside a word, or
/// some token only scattered across a word or misspelled. Closer classes order first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchClass {
    Word,
    InsideWord,
    Scattered,
}

// The archive only compares classes. Offsets and spreads break ties within a
// tier in other search surfaces, but here a tie preserves last-use order.
fn match_class(query: &[u16], field: &[u16]) -> Option<MatchClass> {
    let mut inside = false;
    for (i, slice) in field.windows(query.len()).enumerate() {
        if slice == query {
            if i == 0 || !is_word_char(field[i - 1]) {
                return Some(MatchClass::Word);
            }
            inside = true;
        }
    }
    if inside {
        return Some(MatchClass::InsideWord);
    }
    (subsequence(query, field) || fuzzy(query, field)).then_some(MatchClass::Scattered)
}

pub fn tokenize(query: &str) -> Vec<Vec<u16>> {
    query
        .split(whitespace)
        .filter(|s| !s.is_empty())
        .map(lower)
        .collect()
}

/// Match names alone first. Otherwise combine each title with the same per-token
/// name scores. Two different agents cannot supply different words of a query.
pub fn match_archived_workspace<'a, A>(
    tokens: &[Vec<u16>],
    names: &[&str],
    agents: &'a [A],
    title: impl Fn(&A) -> &str,
) -> Option<(MatchClass, Vec<&'a A>)> {
    let names: Vec<_> = names.iter().map(|name| lower(name)).collect();
    let scores: Vec<_> = tokens
        .iter()
        .map(|token| {
            names
                .iter()
                .filter_map(|name| match_class(token, name))
                .min()
        })
        .collect();
    let class = |title: Option<&[u16]>| {
        let mut loosest = MatchClass::Word;
        for (token, &own) in tokens.iter().zip(&scores) {
            let best = own
                .into_iter()
                .chain(title.and_then(|t| match_class(token, t)))
                .min()?;
            loosest = loosest.max(best);
        }
        Some(loosest)
    };
    if let Some(own) = class(None) {
        return Some((own, Vec::new()));
    }
    let mut matched: Vec<_> = agents
        .iter()
        .filter_map(|agent| class(Some(&lower(title(agent)))).map(|score| (score, agent)))
        .collect();
    // Stable, so ties preserve last-use order.
    matched.sort_by_key(|(score, _)| *score);
    let best = matched.first()?.0;
    Some((best, matched.into_iter().map(|(_, agent)| agent).collect()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAMES: [&str; 3] = ["Billing dashboard", "paseo", "main"];

    fn run<'a>(query: &str, agents: &'a [&'a str]) -> Option<(MatchClass, Vec<&'a str>)> {
        let (class, matched) = match_archived_workspace(&tokenize(query), &NAMES, agents, |a| a)?;
        Some((class, matched.into_iter().copied().collect()))
    }

    #[test]
    fn matches_on_the_workspaces_own_names_without_naming_an_agent() {
        let m = run("billing", &["Billing audit"]).expect("match");
        assert_eq!(m.0, MatchClass::Word);
        assert!(m.1.is_empty());
    }

    #[test]
    fn matches_through_an_agents_title_together_with_the_names() {
        let m = run("billing audit", &["Notes", "Invoice audit"]).expect("match");
        assert_eq!(m.0, MatchClass::Word);
        assert_eq!(m.1, ["Invoice audit"]);
    }

    #[test]
    fn lists_matched_agents_closest_first_keeping_their_order_on_a_tie() {
        let m = run("audit", &["Reaudit", "Audit invoices", "Audit receipts"]).expect("match");
        assert_eq!(m.0, MatchClass::Word);
        assert_eq!(m.1, ["Audit invoices", "Audit receipts", "Reaudit"]);
    }

    #[test]
    fn returns_none_when_neither_the_names_nor_any_agent_match() {
        assert!(run("receipts", &[""]).is_none());
        assert!(run("audit receipts", &["Audit", "Receipts"]).is_none());
    }

    #[test]
    fn forgives_typos_per_token_as_history_search_does() {
        let fields = ["Configuration loader"];
        let class = |q: &str| {
            match_archived_workspace(&tokenize(q), &fields, &[] as &[&str], |a| a).map(|m| m.0)
        };
        // Long token: up to two edits, also against a word's leading slice.
        assert_eq!(class("confugiration"), Some(MatchClass::Scattered));
        assert_eq!(class("confug"), Some(MatchClass::Scattered));
        // Four characters: a swap only.
        assert_eq!(class("laod"), Some(MatchClass::Scattered));
        assert_eq!(class("laxd"), None);
        // Short tokens allow subsequences but no edits.
        assert_eq!(class("lod"), Some(MatchClass::Scattered)); // subsequence of "loader"
        assert_eq!(class("lxd"), None);
        assert_eq!(class("load conf"), Some(MatchClass::Word));
        assert_eq!(class("oader"), Some(MatchClass::InsideWord));
    }
}
