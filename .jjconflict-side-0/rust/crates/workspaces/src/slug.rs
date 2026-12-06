//! Branch and directory naming, with Paseo's rules: `slugify` from
//! `packages/protocol/src/branch-slug.ts`; the worktree directory hash, the
//! `-N` suffixes and branch namespace conflicts from
//! `packages/server/src/utils/worktree.ts`. Ported by hand (small pure
//! functions); their test cases are kept below.

use std::collections::BTreeSet;

use sha2::{Digest, Sha256};

pub const MAX_SLUG_LENGTH: usize = 50;

/// Kebab-case slug for branch and worktree directory names.
pub fn slugify(input: &str) -> String {
    let mut slug = String::with_capacity(input.len());
    let mut pending_hyphen = false;
    for c in input.chars().flat_map(char::to_lowercase) {
        if c.is_ascii_lowercase() || c.is_ascii_digit() {
            if pending_hyphen && !slug.is_empty() {
                slug.push('-');
            }
            pending_hyphen = false;
            slug.push(c);
        } else {
            pending_hyphen = true;
        }
    }
    if slug.len() <= MAX_SLUG_LENGTH {
        return slug;
    }
    // ASCII only from here, so byte slicing is safe.
    let truncated = &slug[..MAX_SLUG_LENGTH];
    match truncated.rfind('-') {
        Some(i) if i > MAX_SLUG_LENGTH / 2 => truncated[..i].to_string(),
        _ => truncated.trim_end_matches('-').to_string(),
    }
}

/// Slug for a worktree directory: branch slashes become hyphens too. A
/// branch with no ASCII letters or digits (CJK, emoji) gets `worktree-` and a
/// hash of the branch, so two such branches get different directories.
pub fn dir_slug(branch: &str) -> String {
    let s = slugify(branch);
    if s.is_empty() {
        format!("worktree-{}", &project_hash(branch)[..6])
    } else {
        s
    }
}

/// Directory under the worktree root that holds a project's worktrees: the
/// first 8 base-36 digits of the SHA-256 of the repository's path, so two
/// repos with the same name never share it (Paseo's `deriveWorktreeProjectHash`).
pub fn project_hash(repo_root: &str) -> String {
    let digest = Sha256::digest(repo_root.as_bytes());
    let mut n = digest[..8]
        .iter()
        .fold(0u64, |acc, b| (acc << 8) | u64::from(*b));
    let mut digits = vec![];
    while n > 0 {
        let d = (n % 36) as u32;
        digits.push(char::from_digit(d, 36).unwrap_or('0'));
        n /= 36;
    }
    // u64::MAX is 13 base-36 digits; pad like `padStart(13, "0")`.
    while digits.len() < 13 {
        digits.push('0');
    }
    digits.iter().rev().take(8).collect()
}

/// `name`, else `name-1`, `name-2`, ... : the first for which `taken` is false
/// (Paseo's worktree path rule).
pub fn first_free(name: &str, mut taken: impl FnMut(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    (1..)
        .map(|n| format!("{name}-{n}"))
        .find(|c| !taken(c))
        .unwrap_or_else(|| name.to_string())
}

/// A branch name that does not collide with `existing`, Paseo's
/// `resolveUniqueLocalBranchName`. Git refs form a namespace: `a/b` cannot
/// exist next to `a`, nor `a` next to `a/b`. The conflicting segment gets
/// `-1`, `-2`, ... and the rest is kept.
pub fn unique_branch(existing: &BTreeSet<String>, candidate: &str) -> String {
    let original: Vec<&str> = candidate.split('/').collect();
    let mut segments: Vec<String> = original.iter().map(|s| s.to_string()).collect();
    let mut suffix = 1;
    loop {
        let name = segments.join("/");
        let parent_conflict =
            (0..segments.len()).find(|&i| existing.contains(&segments[..=i].join("/")));
        let prefix = format!("{name}/");
        let child_conflict = existing.iter().any(|b| b.starts_with(&prefix));
        if parent_conflict.is_none() && !child_conflict {
            return name;
        }
        let i = parent_conflict.unwrap_or(segments.len() - 1);
        segments[i] = format!("{}-{suffix}", original[i]);
        suffix += 1;
    }
}

const ADJECTIVES: &[&str] = &[
    "amber", "bold", "brave", "bright", "calm", "clever", "cosmic", "crisp", "curious", "daring",
    "eager", "fancy", "fluffy", "gentle", "golden", "happy", "hidden", "humble", "jolly", "keen",
    "kind", "lively", "lucky", "mellow", "merry", "mighty", "misty", "nimble", "noble", "plucky",
    "proud", "quick", "quiet", "rapid", "rosy", "rustic", "shiny", "silent", "silver", "sleepy",
    "smooth", "snowy", "spry", "steady", "sunny", "swift", "tidy", "witty",
];
const ANIMALS: &[&str] = &[
    "badger", "beaver", "bison", "camel", "cheetah", "cobra", "crane", "dingo", "dolphin", "eagle",
    "falcon", "ferret", "gecko", "gibbon", "heron", "ibis", "jackal", "koala", "lemur", "lynx",
    "magpie", "marmot", "moose", "newt", "ocelot", "otter", "owl", "panda", "parrot", "pelican",
    "puffin", "quail", "rabbit", "raven", "salmon", "seal", "sloth", "swan", "tapir", "tiger",
    "toucan", "turtle", "walrus", "weasel", "wombat", "yak", "zebra",
];

/// A readable random name like `brave-otter`, for worktrees created without
/// a branch or title (Paseo uses `mnemonic-id`'s `createNameId`).
pub fn name_id() -> String {
    let r = u64::from_str_radix(&paseo_core::ids::secret(8), 16).unwrap_or(0);
    let adj = ADJECTIVES[(r % ADJECTIVES.len() as u64) as usize];
    let animal = ANIMALS[((r >> 32) % ANIMALS.len() as u64) as usize];
    format!("{adj}-{animal}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(v: &[&str]) -> BTreeSet<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn unique_branch_matches_paseo() {
        // From packages/server/src/utils/worktree.test.ts (`main` always exists there).
        let cases = [
            (vec!["main"], "main/patch-1", "main-1/patch-1"),
            (vec!["main", "main-1"], "main/patch-1", "main-2/patch-1"),
            (
                vec!["main", "main-1/patch-1"],
                "main/patch-1",
                "main-1/patch-1-2",
            ),
            (
                vec!["main", "bob/patch-1/child"],
                "bob/patch-1",
                "bob/patch-1-1",
            ),
            // worktree.posix.test.ts: `hello` exists, then `hello` and `hello-1`.
            (vec!["hello"], "hello", "hello-1"),
            (vec!["hello", "hello-1"], "hello", "hello-2"),
            (vec!["other"], "free", "free"),
        ];
        for (existing, preferred, expected) in cases {
            assert_eq!(
                unique_branch(&set(&existing), preferred),
                expected,
                "{existing:?}"
            );
        }
    }

    #[test]
    fn first_free_counts_from_one() {
        let taken = set(&["x", "x-1"]);
        assert_eq!(first_free("x", |c| taken.contains(c)), "x-2");
        assert_eq!(first_free("y", |c| taken.contains(c)), "y");
    }

    #[test]
    fn project_hash_is_paseos() {
        // Node: deriveShortAlphanumericHash("/home/me/code/app")
        assert_eq!(project_hash("/home/me/code/app"), "3ngnjxi7");
        assert_eq!(project_hash("/a").len(), 8);
        assert_ne!(project_hash("/a"), project_hash("/b"));
    }

    #[test]
    fn name_ids_are_slugs() {
        for _ in 0..50 {
            let n = name_id();
            assert_eq!(slugify(&n), n);
            assert_eq!(n.split('-').count(), 2);
        }
    }

    #[test]
    fn normalizes_display_names() {
        assert_eq!(slugify("My Feature"), "my-feature");
    }

    #[test]
    fn collapses_punctuation_and_whitespace() {
        assert_eq!(slugify("My___Feature! @#$ Next"), "my-feature-next");
    }

    #[test]
    fn trims_leading_and_trailing_hyphens() {
        assert_eq!(slugify(" --- My Feature !!! "), "my-feature");
    }

    #[test]
    fn enforces_length_limit() {
        assert_eq!(slugify(&"a".repeat(60)), "a".repeat(50));
        let long = "word ".repeat(20);
        let s = slugify(&long);
        assert!(s.len() <= MAX_SLUG_LENGTH && !s.ends_with('-'), "{s}");
    }

    #[test]
    fn non_ascii_is_a_separator() {
        assert_eq!(slugify("café ünïcode"), "caf-n-code");
        assert_eq!(dir_slug("feat/login"), "feat-login");
        assert!(dir_slug("///").starts_with("worktree-"));
        assert_eq!(dir_slug("功能"), dir_slug("功能"));
        assert_ne!(dir_slug("功能"), dir_slug("修复"));
        assert_ne!(dir_slug("🚀"), dir_slug("🔥"));
        assert_eq!(slugify(&dir_slug("功能")), dir_slug("功能"));
    }
}
