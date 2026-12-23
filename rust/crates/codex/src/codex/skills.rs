//! Codex composer skills. A `/name` or `$name` mention in user text loads the skill
//! only when it arrives as a structured `skill` input at turn start; Codex ignores both
//! skill items and `$name` mentions on `turn/steer`.
//!
//! Mirrors `packages/server/src/server/agent/providers/codex/skill-mentions.ts`.

use std::collections::HashSet;

use serde_json::{Value, json};

/// An enabled skill Codex lists for the session's directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub path: String,
}

/// A prompt after its skill mentions are rewritten to `$name`.
#[derive(Debug, PartialEq)]
pub struct Resolved {
    /// The skills the prompt mentions, in first-mention order.
    pub mentioned: Vec<Skill>,
    /// The prompt's blocks, with each mention in user text rewritten to `$name`.
    pub blocks: Vec<Value>,
}

/// Trailing punctuation that closes a mention (`/deploy.` is `/deploy`).
const TRAILING: &[char] = &['.', ',', '!', '?', ';', ':', ')', ']', '}'];
/// Characters a skill name never contains, so paths and quoted text never match.
const DISALLOWED: &[char] = &['/', '"', '\''];

impl Skill {
    /// The `UserInput` that loads this skill.
    pub fn to_input(&self) -> Value {
        json!({"type": "skill", "name": self.name, "path": self.path})
    }
}

/// The enabled skills from a `skills/list` response (`data[].skills`), first name wins.
pub fn from_list(response: &Value) -> Vec<Skill> {
    let mut seen = HashSet::new();
    let mut out = vec![];
    for entry in response["data"].as_array().into_iter().flatten() {
        for skill in entry["skills"].as_array().into_iter().flatten() {
            if skill["enabled"] == json!(false) {
                continue;
            }
            let (Some(name), Some(path)) = (skill["name"].as_str(), skill["path"].as_str()) else {
                continue;
            };
            if seen.insert(name.to_string()) {
                out.push(Skill {
                    name: name.to_string(),
                    path: path.to_string(),
                });
            }
        }
    }
    out
}

/// Whether any user text block has a `/token` that could name a skill. Lets callers
/// skip the `skills/list` round trip for prompts that cannot mention one.
pub fn has_candidate(blocks: &[Value]) -> bool {
    blocks
        .iter()
        .filter(|b| is_user_text(b))
        .any(|b| slash_tokens(text_of(b)).any(|(s, e)| parse(&text_of(b)[s + 1..e]).is_some()))
}

/// Rewrite every mention of `skills` in the user text blocks to `$name`.
pub fn resolve(blocks: &[Value], skills: &[Skill]) -> Resolved {
    let mut mentioned: Vec<Skill> = vec![];
    let blocks = blocks
        .iter()
        .map(|b| {
            if !is_user_text(b) {
                return b.clone();
            }
            let text = rewrite(text_of(b), skills, &mut mentioned);
            json!({"type": "text", "text": text})
        })
        .collect();
    Resolved { mentioned, blocks }
}

/// Only plain user text is a prompt. Attachments (images, resources, resource links,
/// and text marked as context or a file) are not, even when they carry `/` paths.
fn is_user_text(block: &Value) -> bool {
    block["type"] == "text"
        && block.get("contextKind").is_none()
        && block.get("mimeType").is_none()
        && block["text"].is_string()
}

fn text_of(block: &Value) -> &str {
    block["text"].as_str().unwrap_or_default()
}

/// Byte ranges of each whitespace-delimited run that starts with `/` and has more
/// after it: the `/token` a mention is written as.
fn slash_tokens(text: &str) -> impl Iterator<Item = (usize, usize)> + '_ {
    let mut runs = vec![];
    let mut start: Option<usize> = None;
    for (i, c) in text.char_indices() {
        if c.is_whitespace() {
            if let Some(s) = start.take() {
                runs.push((s, i));
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start {
        runs.push((s, text.len()));
    }
    runs.into_iter()
        .filter(move |(s, e)| text[*s..*e].starts_with('/') && e - s > 1)
}

/// The skill name a mention body names, and the punctuation after it.
fn parse(body: &str) -> Option<(&str, &str)> {
    let name_end = body.trim_end_matches(TRAILING).len();
    let (name, trailing) = body.split_at(name_end);
    if name.is_empty() || name.contains(DISALLOWED) {
        return None;
    }
    Some((name, trailing))
}

fn rewrite(text: &str, skills: &[Skill], mentioned: &mut Vec<Skill>) -> String {
    let mut out = String::with_capacity(text.len());
    let mut last = 0;
    for (s, e) in slash_tokens(text) {
        let Some((name, trailing)) = parse(&text[s + 1..e]) else {
            continue;
        };
        let Some(skill) = skills.iter().find(|k| k.name == name) else {
            continue;
        };
        if !mentioned.iter().any(|m| m.name == skill.name) {
            mentioned.push(skill.clone());
        }
        out.push_str(&text[last..s]);
        out.push('$');
        out.push_str(&skill.name);
        out.push_str(trailing);
        last = e;
    }
    out.push_str(&text[last..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(name: &str) -> Skill {
        Skill {
            name: name.into(),
            path: format!("/skills/{name}/SKILL.md"),
        }
    }

    fn text(t: &str) -> Value {
        json!({"type": "text", "text": t})
    }

    fn texts(r: &Resolved) -> Vec<String> {
        r.blocks
            .iter()
            .map(|b| b["text"].as_str().unwrap_or_default().to_string())
            .collect()
    }

    #[test]
    fn a_leading_and_an_inline_mention_both_resolve() {
        let r = resolve(
            &[text("/deploy the app, then /deploy again")],
            &[skill("deploy")],
        );
        assert_eq!(texts(&r), vec!["$deploy the app, then $deploy again"]);
        assert_eq!(r.mentioned, vec![skill("deploy")]);
    }

    #[test]
    fn several_skills_are_mentioned_in_first_mention_order() {
        let r = resolve(
            &[text("run /lint and /test, then /lint")],
            &[skill("test"), skill("lint")],
        );
        assert_eq!(texts(&r), vec!["run $lint and $test, then $lint"]);
        assert_eq!(r.mentioned, vec![skill("lint"), skill("test")]);
    }

    #[test]
    fn trailing_punctuation_stays_after_the_mention() {
        // A mention must begin a whitespace-delimited token, as in the TS resolver.
        let r = resolve(
            &[text("ship it, /deploy! Then /deploy?")],
            &[skill("deploy")],
        );
        assert_eq!(texts(&r), vec!["ship it, $deploy! Then $deploy?"]);
    }

    #[test]
    fn paths_and_extensions_never_match_a_skill() {
        let r = resolve(
            &[text("read /docs/api.md and /docs.md, not /docs")],
            &[skill("docs")],
        );
        assert_eq!(texts(&r), vec!["read /docs/api.md and /docs.md, not $docs"]);
        assert_eq!(r.mentioned, vec![skill("docs")]);
    }

    #[test]
    fn attachments_keep_their_text_and_mentions() {
        let blocks = [
            json!({"type": "resource", "resource": {"uri": "file:///a", "text": "/deploy"}}),
            json!({"type": "text", "text": "/deploy", "contextKind": "file"}),
            json!({"type": "text", "text": "/deploy", "mimeType": "text/plain"}),
            json!({"type": "resource_link", "uri": "/deploy"}),
        ];
        let r = resolve(&blocks, &[skill("deploy")]);
        assert!(r.mentioned.is_empty());
        assert_eq!(r.blocks, blocks.to_vec());
    }

    #[test]
    fn an_unknown_skill_is_left_as_written() {
        let r = resolve(&[text("/nope and /deploy")], &[skill("deploy")]);
        assert_eq!(texts(&r), vec!["/nope and $deploy"]);
    }

    #[test]
    fn candidates_need_a_parsable_slash_token() {
        assert!(has_candidate(&[text("hi /deploy")]));
        assert!(!has_candidate(&[text("see /docs/api.md")]));
        assert!(!has_candidate(&[text("a / b // c /. /")]));
        assert!(!has_candidate(&[
            json!({"type": "image", "data": "/deploy"})
        ]));
    }

    #[test]
    fn from_list_drops_disabled_and_duplicate_skills() {
        let response = json!({"data": [
            {"cwd": "/w", "skills": [
                {"name": "deploy", "path": "/a", "enabled": true},
                {"name": "off", "path": "/b", "enabled": false},
            ]},
            {"cwd": "/w2", "skills": [
                {"name": "deploy", "path": "/dup"},
                {"name": "lint", "path": "/c"},
            ]},
        ]});
        assert_eq!(
            from_list(&response),
            vec![
                Skill {
                    name: "deploy".into(),
                    path: "/a".into()
                },
                Skill {
                    name: "lint".into(),
                    path: "/c".into()
                },
            ]
        );
    }

    #[test]
    fn a_skill_input_carries_its_name_and_path() {
        assert_eq!(
            skill("deploy").to_input(),
            json!({"type": "skill", "name": "deploy", "path": "/skills/deploy/SKILL.md"})
        );
    }
}
