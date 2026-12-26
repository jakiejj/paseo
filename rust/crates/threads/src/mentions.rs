use crate::Member;

pub const USER: &str = "user";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mention {
    User,
    Agent(String),
}

pub fn agent_ref(host: &str, id: &str) -> String {
    if id.contains('/') {
        id.to_string()
    } else {
        paseo_core::agent_ref(host, id)
    }
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn looks_like_agent(token: &str) -> bool {
    token.contains('/') || token.starts_with("agt_")
}

pub fn resolve_one(s: &str, members: &[Member], host: &str) -> Option<Mention> {
    let s = s.trim().trim_start_matches('@');
    if s.eq_ignore_ascii_case(USER) {
        return Some(Mention::User);
    }
    if let Some(m) = members
        .iter()
        .find(|m| m.agent == s || m.agent.rsplit('/').next() == Some(s))
    {
        return Some(Mention::Agent(m.agent.clone()));
    }
    if let Some(m) = members.iter().find(|m| m.name.eq_ignore_ascii_case(s)) {
        return Some(Mention::Agent(m.agent.clone()));
    }
    looks_like_agent(s).then(|| Mention::Agent(agent_ref(host, s)))
}

pub fn parse(text: &str, members: &[Member], host: &str) -> Vec<Mention> {
    let mut out: Vec<Mention> = vec![];
    let mut names: Vec<&Member> = members.iter().filter(|m| !m.name.is_empty()).collect();
    names.sort_by_key(|m| std::cmp::Reverse(m.name.len()));
    let mut prev: Option<char> = None;
    for (i, c) in text.char_indices() {
        let at_start = c == '@' && !prev.is_some_and(is_word);
        prev = Some(c);
        if !at_start {
            continue;
        }
        let rest = &text[i + 1..];
        let by_name = names.iter().find(|m| {
            rest.get(..m.name.len())
                .is_some_and(|head| head.eq_ignore_ascii_case(&m.name))
                && !rest[m.name.len()..].starts_with(is_word)
        });
        let found = match by_name {
            Some(m) => Some(Mention::Agent(m.agent.clone())),
            None => {
                let end = rest
                    .find(|c: char| !(is_word(c) || c == '/' || c == '-'))
                    .unwrap_or(rest.len());
                let token = rest[..end].trim_end_matches(['/', '-']);
                if token.is_empty() {
                    None
                } else {
                    resolve_one(token, members, host)
                }
            }
        };
        if let Some(m) = found
            && !out.contains(&m)
        {
            out.push(m);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member(agent: &str, name: &str) -> Member {
        Member {
            agent: agent.into(),
            name: name.into(),
            joined_at: 0,
        }
    }

    #[test]
    fn finds_ids_names_and_the_user() {
        let members = [
            member("hst_a/agt_1", "Code"),
            member("hst_b/agt_2", "Code Reviewer"),
        ];
        let got = parse(
            "@user see @code reviewer's note, cc @agt_1 and @agt_9, mail a@b.c @Code.",
            &members,
            "hst_a",
        );
        assert_eq!(
            got,
            vec![
                Mention::User,
                Mention::Agent("hst_b/agt_2".into()),
                Mention::Agent("hst_a/agt_1".into()),
                Mention::Agent("hst_a/agt_9".into()),
            ]
        );
        assert_eq!(
            parse("@hst_c/agt_3, @nobody", &members, "hst_a"),
            vec![Mention::Agent("hst_c/agt_3".into())]
        );
        assert_eq!(
            resolve_one("Code Reviewer", &members, "hst_a"),
            Some(Mention::Agent("hst_b/agt_2".into()))
        );
        assert_eq!(resolve_one("stranger", &members, "hst_a"), None);
    }
}
