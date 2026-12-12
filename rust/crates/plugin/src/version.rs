//! Reading the version a provider CLI's `--version` prints.

/// `\d+.\d+.\d+\S*` anywhere in the output, else its first non-empty line.
pub fn version_of(out: &str) -> Option<String> {
    let found = out.split_whitespace().find_map(|word| {
        let start = word.find(|c: char| c.is_ascii_digit())?;
        // A word boundary before the digits.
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

/// The first `major.minor.patch` in `version`.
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

/// `major.minor.patch` at the start of `s`; `bounded`: and a word boundary after it.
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
    // A word boundary after the patch number.
    if bounded && rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
        return None;
    }
    Some(parts)
}
