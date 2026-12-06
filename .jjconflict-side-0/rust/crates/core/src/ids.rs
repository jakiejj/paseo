use rand::Rng;

/// New id like `agt_3f9a1c0d2b7e4a51`. Prefixes: `prj`, `wks`, `agt`, `trm`, `att`, `tok`, `hst`.
pub fn new_id(prefix: &str) -> String {
    let n: u64 = rand::rng().random();
    format!("{prefix}_{n:016x}")
}

/// Random secret as hex (tokens, ntfy topics).
pub fn secret(bytes: usize) -> String {
    let mut b = vec![0u8; bytes];
    rand::rng().fill(&mut b[..]);
    hex::encode(b)
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `<prefix>_` then exactly 16 lowercase hex digits, leading zeros kept.
    fn well_formed(id: &str, prefix: &str) -> bool {
        id.strip_prefix(prefix)
            .and_then(|r| r.strip_prefix('_'))
            .is_some_and(|hex| {
                hex.len() == 16 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            })
    }

    #[test]
    fn ids_are_prefix_and_16_hex_digits() {
        for prefix in ["prj", "wks", "agt", "trm", "att", "tok", "hst"] {
            for _ in 0..200 {
                let id = new_id(prefix);
                assert!(well_formed(&id, prefix), "{id}");
            }
        }
        assert!(!well_formed("prj_123", "prj"));
        assert!(!well_formed("prj_00000000000000AB", "prj"));
        assert_ne!(new_id("prj"), new_id("prj"));
    }
}
