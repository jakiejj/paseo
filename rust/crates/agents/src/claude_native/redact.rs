//! The Claude Agent SDK's redaction of tokens in the stderr it quotes (`xc` in
//! sdk.mjs 0.3.354), pattern by pattern and in its order. No `crate::` imports, so
//! rust-anything compiles this file against the SDK's own code.

use std::sync::LazyLock;

use fancy_regex::Regex;

/// JavaScript's `\s`.
const SPACE: &str = r"[\t\n\x0B\x0C\r \xA0\x{1680}\x{2000}-\x{200A}\x{2028}\x{2029}\x{202F}\x{205F}\x{3000}\x{FEFF}]";
/// JavaScript's `\b` before a word character.
const WORD: &str = "(?<![A-Za-z0-9_])";
/// The two last parts of a JWT inside a GitHub token.
const JWT_REST: &str = r"(?:\.[A-Za-z0-9_-]{10}[A-Za-z0-9_-]*\.(?:[A-Za-z0-9]|_(?!arn:)|-(?!----|arn:)){10,1024}|\.eyJ(?:[A-Za-z0-9]|_(?!arn:)|-(?!----|arn:)){10,1024})";

/// The letters of `literal` in either case: JavaScript's `/i` ignores case for ASCII only.
fn any_case(literal: &str) -> String {
    literal
        .chars()
        .map(|c| match c {
            c if c.is_ascii_alphabetic() => {
                format!("[{}{}]", c.to_ascii_uppercase(), c.to_ascii_lowercase())
            }
            c => c.to_string(),
        })
        .collect()
}

/// `kc`: a digit follows.
fn digit(class: &str) -> String {
    format!("(?={class}{{0,64}}[0-9])")
}

/// `mw`: a run of `n` with a digit and a letter follows.
fn mixed(n: usize) -> String {
    format!(
        "(?=[A-Za-z0-9_-]{{0,64}}?(?=[A-Za-z0-9]{{{n}}})(?=[A-Za-z0-9]{{0,64}}[0-9])(?=[A-Za-z0-9]{{0,64}}[A-Za-z]))"
    )
}

/// `vf`: a token by its prefix at a word start, or anywhere when `inside` holds.
fn token(prefix: &str, class: &str, n: usize, inside: &str, end: &str, start: &str) -> String {
    let body = format!("{class}{{{n},}}{end}");
    format!("(?:{WORD}{prefix}{start}{body}|{prefix}{inside}{body})")
}

static PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    let bearer = format!(
        r"{WORD}{}{SPACE}+(?=[A-Za-z0-9._~+/=-](?:[A-Za-z0-9._~+/=-]|%[0-9A-Fa-f]{{2}}){{7}})[A-Za-z0-9._~+/=-](?:[A-Za-z0-9._~+/=-]+|%[0-9A-Fa-f]{{2}})*",
        any_case("bearer")
    );
    let anthropic = token("sk-ant-", "[A-Za-z0-9_-]", 8, &mixed(8), "", "");
    let openai = token(
        "sk-(?:proj|svcacct|admin)-",
        "[A-Za-z0-9_-]",
        20,
        &mixed(20),
        "",
        "",
    );
    let slack = "[A-Za-z0-9+/=%_-]";
    let xox = any_case("xox");
    let slack_app = format!(
        r"(?:{xox}[abe-zABE-Z](?:\.{xox}[a-zA-Z])?|{}|{})-",
        any_case("xapp"),
        any_case("xwfp")
    );
    let github_jwt = format!(
        r"gh[opusr]_(?:[0-9A-Za-z]{{1,20}}(?:\.[0-9A-Za-z]{{1,20}})?_)?eyJ[A-Za-z0-9_-]{{16,256}}{JWT_REST}"
    );
    [
        (bearer.clone(), "Bearer <token>"),
        (github_jwt, "<token>"),
        (anthropic.clone(), "<token>"),
        (format!(r"<token>(?=\.eyJ){JWT_REST}"), "<token>"),
        (bearer, "Bearer <token>"),
        (
            format!(r"(:{SPACE}*){}{SPACE}+[A-Za-z0-9+/=]{{8,}}", any_case("basic")),
            "${1}Basic <token>",
        ),
        (anthropic, "<token>"),
        (openai, "<token>"),
        (format!("{WORD}sk-[A-Za-z0-9_-]{{20,}}"), "<token>"),
        (
            "(^|[^A-Za-z0-9+])(?:AKIA|ASIA|ABIA|ACCA|A3T[A-Z0-9])[A-Z0-9]{16}(?![A-Za-z0-9+=])"
                .into(),
            "${1}<token>",
        ),
        (
            token(
                "gh[opusr]_",
                "[A-Za-z0-9]",
                20,
                &digit("[A-Za-z0-9]"),
                "",
                "",
            ),
            "<token>",
        ),
        ("github_pat_[A-Za-z0-9_]{82,}".into(), "<token>"),
        ("sq0(?:atp|csp)-[A-Za-z0-9_-]{22,}".into(), "<token>"),
        (
            "(^|[^A-Za-z0-9+/])EAAA[A-Za-z0-9+/=%_-]{56,}".into(),
            "${1}<token>",
        ),
        (
            token(
                "gl(?:pat|dt|rt|ft|soat|oas|agent|ptt|cbt|imt|ffct)-",
                "[A-Za-z0-9_=-]",
                20,
                &digit("[A-Za-z0-9_=-]"),
                r"(?:\.[0-9a-z]{9})?",
                "",
            ),
            "<token>",
        ),
        (
            token(&slack_app, slack, 10, "(?=[0-9])", "", &digit(slack)),
            "<token>",
        ),
        (
            format!(
                "(?:{WORD}{xox}[cdCD]-{slack}{{10,}}|{xox}[cdCD]-{}{slack}{{16,}})",
                digit(slack)
            ),
            "<token>",
        ),
        (
            format!(
                r"{}\.{}\.{}/(?:{}|{}|{})/[A-Za-z0-9/_-]+",
                any_case("hooks"),
                any_case("slack"),
                any_case("com"),
                any_case("services"),
                any_case("workflows"),
                any_case("triggers")
            ),
            "hooks.slack.com/<redacted>",
        ),
        (
            r"(?<![A-Za-z0-9_-])(?=[A-Za-z0-9_-]+\.[A-Za-z0-9_-]{10}[A-Za-z0-9_-]*\.[A-Za-z0-9_-]{10}[A-Za-z0-9_-]*)((?:[A-Za-z0-9_-]*?-)??)ey[A-Za-z0-9_-]{10}[A-Za-z0-9_-]*\.[A-Za-z0-9_-]{10}[A-Za-z0-9_-]*\.[A-Za-z0-9_-]{10}[A-Za-z0-9_-]*"
                .into(),
            "${1}<jwt>",
        ),
        (
            "(^|[^A-Za-z0-9+_-])AIza[A-Za-z0-9_-]{35}(?![A-Za-z0-9+=_-])".into(),
            "${1}<token>",
        ),
        (
            "(^|[^A-Za-z0-9+_-])GOCSPX-[A-Za-z0-9_-]{28}(?![A-Za-z0-9+=_-])".into(),
            "${1}<token>",
        ),
        (
            "(^|[^A-Za-z0-9+_-])[sr]k_(?:live|test|prod)_(?=[A-Za-z0-9]{0,64}[0-9])[A-Za-z0-9]{24,}(?![A-Za-z0-9+=_-])"
                .into(),
            "${1}<token>",
        ),
    ]
    .into_iter()
    .map(|(pattern, with)| (Regex::new(&pattern).expect("a constant pattern"), with))
    .collect()
});

/// Port of `xc`: `text` without the tokens it quotes. Text that a pattern gives up on is
/// dropped whole, so that a secret never gets through.
pub fn redact(text: &str) -> String {
    let mut text = text.to_string();
    for (pattern, with) in PATTERNS.iter() {
        match pattern.try_replacen(&text, 0, *with) {
            Ok(next) => text = next.into_owned(),
            Err(_) => return "<redacted>".into(),
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_are_hidden_as_the_sdk_hides_them() {
        // Made up, and joined here so that no secret scanner takes them for real ones.
        let fake = "abcDEF0123456789abcDEF0123456789";
        for (text, want) in [
            (
                format!("Authorization: Bearer {fake}"),
                "Authorization: Bearer <token>",
            ),
            (
                format!("key {}{fake} rejected", "sk-ant-api03-"),
                "key <token> rejected",
            ),
            (format!("proxy: basic {fake}"), "proxy: Basic <token>"),
            (format!("({}{fake})", "ghp_"), "(<token>)"),
            (format!("at {}{fake}", "xoxb-1"), "at <token>"),
            (format!("jwt eyJ{fake}.eyJ{fake}.{fake}"), "jwt <jwt>"),
        ] {
            assert_eq!(redact(&text), want);
        }
        assert_eq!(redact("exit 1: no such file"), "exit 1: no such file");
    }
}
