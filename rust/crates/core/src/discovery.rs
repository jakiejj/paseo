//! Bounded, queryable discovery shared by `agent.list` and `workspace.list` (TS
//! `queryAgents` / `queryWorkspaces`): ranked text matching, directory filters and page bounds.

use std::cmp::Ordering;
use std::path::{Component, Path, PathBuf};

/// MCP discovery timestamps use the ISO format shared with the TypeScript tools.
pub fn timestamp(ms: i64) -> Option<String> {
    jiff::Timestamp::from_millisecond(ms)
        .ok()
        .map(|t| format!("{t:.3}"))
}

/// The page size the MCP tools use when the caller names none.
pub const DEFAULT_LIMIT: usize = 20;
/// The largest page one call returns.
pub const MAX_LIMIT: usize = 100;

/// How closely a query matched, best first (TS `MatchClass`): every token at a word boundary,
/// some token inside a word, or some token only scattered across one word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MatchClass {
    Word,
    InsideWord,
    Scattered,
}

fn is_word_char(c: char) -> bool {
    c.is_ascii_lowercase() || c.is_ascii_digit()
}

/// One lowercased token against one lowercased field (TS `scoreMatch` without typo tolerance).
fn token_class(token: &str, field: &str) -> Option<MatchClass> {
    let mut best: Option<MatchClass> = None;
    for (at, _) in field.match_indices(token) {
        let starts_at_boundary = field[..at]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let class = if starts_at_boundary {
            MatchClass::Word
        } else {
            MatchClass::InsideWord
        };
        best = Some(best.map_or(class, |b| b.min(class)));
        if best == Some(MatchClass::Word) {
            return best;
        }
    }
    if best.is_some() {
        return best;
    }
    // Characters in order within one whitespace-delimited word (TS `scoreSubsequenceMatch`).
    let want: Vec<char> = token.chars().collect();
    let mut i = 0;
    for c in field.chars() {
        if c.is_whitespace() {
            i = 0;
            continue;
        }
        if c == want[i] {
            i += 1;
            if i == want.len() {
                return Some(MatchClass::Scattered);
            }
        }
    }
    None
}

/// The class of the query's loosest token, or `None` when some token matches no field (TS
/// `textFieldsMatchClass`). An empty query matches as [`MatchClass::Word`].
pub fn text_fields_match_class(query: &str, fields: &[&str]) -> Option<MatchClass> {
    let fields: Vec<String> = fields.iter().map(|f| f.to_lowercase()).collect();
    let mut loosest = MatchClass::Word;
    for token in query.to_lowercase().split_whitespace() {
        let best = fields.iter().filter_map(|f| token_class(token, f)).min()?;
        loosest = loosest.max(best);
    }
    Some(loosest)
}

/// Expand a leading `~` and drop `.` and `..` components, without touching the disk.
fn normalize(path: &str) -> PathBuf {
    let expanded = crate::services::expand_home(Path::new(path.trim()));
    let mut out = PathBuf::new();
    for c in expanded.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

/// Whether `candidate` is the directory `filter` names or lies inside it (TS
/// `isSameOrDescendantPath` after `expandUserPath`). An empty filter matches everything.
pub fn matches_cwd(filter: Option<&str>, candidate: &str) -> bool {
    match filter.map(str::trim).filter(|f| !f.is_empty()) {
        None => true,
        Some(f) => normalize(candidate).starts_with(normalize(f)),
    }
}

/// `limit` clamped to `1..=MAX_LIMIT`.
pub fn clamp_limit(limit: usize) -> usize {
    limit.clamp(1, MAX_LIMIT)
}

/// The order of a ranked query result: match class first when there is a query, then most
/// recent, then id (TS `queryWorkspaces` / `matchAndRankAgents`).
pub fn compare_ranked(
    a: (Option<MatchClass>, i64, &str),
    b: (Option<MatchClass>, i64, &str),
) -> Ordering {
    if let (Some(x), Some(y)) = (a.0, b.0) {
        let by_class = x.cmp(&y);
        if by_class != Ordering::Equal {
            return by_class;
        }
    }
    b.1.cmp(&a.1).then_with(|| a.2.cmp(b.2))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn match_classes_rank_word_inside_word_and_scattered() {
        let f = |q: &str, fields: &[&str]| text_fields_match_class(q, fields);
        assert_eq!(f("auth", &["Fix auth bug"]), Some(MatchClass::Word));
        assert_eq!(f("fix", &["Fix auth bug"]), Some(MatchClass::Word));
        assert_eq!(f("uth", &["Fix auth bug"]), Some(MatchClass::InsideWord));
        assert_eq!(f("pasbab", &["paseo-babysit"]), Some(MatchClass::Scattered));
        // Scattered characters may not cross words.
        assert_eq!(f("labdes", &["Label as Design"]), None);
        // Every token has to match some field; the loosest decides.
        assert_eq!(
            f("auth uth", &["auth", "south"]),
            Some(MatchClass::InsideWord)
        );
        assert_eq!(f("auth zzz", &["auth"]), None);
        assert_eq!(f("", &["anything"]), Some(MatchClass::Word));
    }

    #[test]
    fn cwd_filter_matches_the_directory_and_its_descendants() {
        assert!(matches_cwd(None, "/a/b"));
        assert!(matches_cwd(Some("/a/b"), "/a/b"));
        assert!(matches_cwd(Some("/a/b/"), "/a/b/c"));
        assert!(!matches_cwd(Some("/a/b"), "/a/bc"));
        assert!(!matches_cwd(Some("/a/b/c"), "/a/b"));
        if let Some(home) = dirs::home_dir() {
            let inside = home.join("project");
            assert!(matches_cwd(Some("~/project"), &inside.to_string_lossy()));
        }
    }

    #[test]
    fn ranked_order_is_class_then_recency_then_id() {
        let w = Some(MatchClass::Word);
        let i = Some(MatchClass::InsideWord);
        assert_eq!(compare_ranked((w, 1, "b"), (i, 9, "a")), Ordering::Less);
        assert_eq!(compare_ranked((w, 9, "b"), (w, 1, "a")), Ordering::Less);
        assert_eq!(
            compare_ranked((None, 5, "a"), (None, 5, "b")),
            Ordering::Less
        );
    }
}
