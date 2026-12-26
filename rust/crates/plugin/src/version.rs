pub fn version_of(out: &str) -> Option<String> {
    let plain = strip_csi(out);
    let out = plain.as_str();
    let found = out.split_whitespace().find_map(|word| {
        let start = word.find(|c: char| c.is_ascii_digit())?;
        if start > 0 && word[..start].ends_with(|c: char| c.is_alphanumeric() || c == '_') {
            return None;
        }
        let rest = &word[start..];
        triplet_at(rest, false).is_some().then(|| rest.to_string())
    });
    found.or_else(|| {
        let first = out.trim().lines().next()?.trim();
        (!first.is_empty()).then(|| first.to_string())
    })
}

fn strip_csi(out: &str) -> String {
    let mut plain = String::with_capacity(out.len());
    let mut chars = out.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for c in chars.by_ref() {
                if ('@'..='~').contains(&c) {
                    break;
                }
            }
        } else {
            plain.push(c);
        }
    }
    plain
}

pub fn parse_semver_triplet(version: &str) -> Option<[u64; 3]> {
    let bytes = version.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let boundary = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'_');
        if boundary
            && bytes[i].is_ascii_digit()
            && let Some(v) = triplet_at(&version[i..], true)
        {
            return Some(v);
        }
        i += 1;
    }
    None
}

fn triplet_at(s: &str, bounded: bool) -> Option<[u64; 3]> {
    let mut parts = [0u64; 3];
    let mut rest = s;
    for (n, part) in parts.iter_mut().enumerate() {
        let len = rest
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(rest.len());
        if len == 0 {
            return None;
        }
        *part = rest[..len].parse().ok()?;
        rest = &rest[len..];
        if n < 2 {
            rest = rest.strip_prefix('.')?;
        }
    }
    if bounded && rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
        return None;
    }
    Some(parts)
}

#[cfg(test)]
mod tests {
    use super::version_of;

    #[test]
    fn a_styled_version_reads_as_plain_text() {
        let styled = "\x1b[1m\x1b[32mtool 1.2.3\x1b[0m\n";
        assert_eq!(version_of(styled).as_deref(), Some("1.2.3"));
        let no_number = "\x1b[1m\x1b[32mdev build\x1b[0m\n";
        assert_eq!(version_of(no_number).as_deref(), Some("dev build"));
    }
}
