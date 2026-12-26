use std::collections::BTreeSet;
use std::path::Path;

pub const OP_LINES: &str = r#"id ++ "\t" ++ user ++ "\t" ++ description.first_line() ++ "\n""#;

pub const OP_LIMIT: &str = "50";

pub fn checkout_op(root: &Path) -> Option<String> {
    let bytes = std::fs::read(root.join(".jj/working_copy/checkout")).ok()?;
    if bytes.len() < 66 || bytes[0] != 0x12 || bytes[1] != 0x40 {
        return None;
    }
    Some(bytes[2..66].iter().map(|b| format!("{b:02x}")).collect())
}

pub fn is_stale_message(stderr: &str) -> bool {
    stderr.contains("working copy is stale")
}

pub fn copies_revset(change_id: &str) -> String {
    format!("change_id({change_id})")
}

pub const COMMIT_LINES: &str = r#"commit_id ++ "\n""#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Op {
    pub id: String,
    pub user: String,
    pub description: String,
}

pub fn ops_since(op_log: &str, since: &str) -> Vec<Op> {
    let mut out = Vec::new();
    for line in op_log.lines() {
        let mut f = line.splitn(3, '\t');
        let (Some(id), Some(user), Some(description)) = (f.next(), f.next(), f.next()) else {
            continue;
        };
        if !since.is_empty() && (since.starts_with(id) || id.starts_with(since)) {
            break;
        }
        if description != "snapshot working copy" {
            out.push(Op {
                id: id.to_string(),
                user: user.to_string(),
                description: description.to_string(),
            });
        }
    }
    out
}

pub fn new_copies(before: &str, after: &str, current: &str) -> Vec<String> {
    let old: BTreeSet<&str> = before.lines().map(str::trim).collect();
    after
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty() && *id != current && !old.contains(id))
        .map(String::from)
        .collect()
}

pub fn squash_args(copy: &str) -> Vec<String> {
    [
        "squash",
        "--from",
        copy,
        "--into",
        "@",
        "--use-destination-message",
    ]
    .map(String::from)
    .into()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Updated,
    Kept { conflicted: bool },
    Ambiguous(Vec<String>),
}

pub fn report(ops: &[Op], outcome: &Outcome) -> String {
    let cause = if ops.is_empty() {
        "another workspace's operation rewrote its commits".to_string()
    } else {
        let list = ops
            .iter()
            .take(3)
            .map(|o| {
                let who = o.user.split('@').next().unwrap_or(&o.user);
                format!("{} by {who} ({})", short(&o.id), o.description)
            })
            .collect::<Vec<_>>()
            .join("; ");
        let more = if ops.len() > 3 {
            format!(" and {} more", ops.len() - 3)
        } else {
            String::new()
        };
        format!("operation {list}{more} rewrote its commits")
    };
    let result = match outcome {
        Outcome::Updated => "No unrecorded edits needed moving.".to_string(),
        Outcome::Kept { conflicted: false } => {
            "Edits made since the last snapshot are kept on @.".to_string()
        }
        Outcome::Kept { conflicted: true } => {
            "Edits made since the last snapshot are kept on @, with conflicts where they \
             clash with the rewrite: see `jj st` and resolve them."
                .to_string()
        }
        Outcome::Ambiguous(ids) => format!(
            "Your edits may be in one of these commits, not on @: {}. Compare them with \
             `jj diff -r <commit>` and move the right one with `jj squash --from <commit> --into @`.",
            ids.iter().map(|i| short(i)).collect::<Vec<_>>().join(", ")
        ),
    };
    format!("Paseo updated this stale workspace: {cause}. {result}")
}

fn short(id: &str) -> &str {
    id.get(..12).unwrap_or(id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOG: &str = "ccc\tagt_b@Mac\tsnapshot working copy
bbb\tagt_b@Mac\trebase commit 2f934d58 and descendants
aaa\tagt_a@Mac\tsnapshot working copy
999\tagt_a@Mac\tcommit 1234
";

    #[test]
    fn ops_since_the_checkout_skip_snapshots() {
        let ops = ops_since(LOG, "aaa000");
        assert_eq!(ops.len(), 1);
        assert_eq!(ops[0].description, "rebase commit 2f934d58 and descendants");
        let msg = report(&ops, &Outcome::Kept { conflicted: false });
        assert!(
            msg.contains("bbb by agt_b (rebase commit 2f934d58"),
            "{msg}"
        );
        assert!(msg.contains("kept on @"), "{msg}");
    }

    #[test]
    fn only_copies_the_update_made_count() {
        assert_eq!(new_copies("a\nb\n", "a\nb\nc\nd\n", "d"), ["c"]);
        assert!(new_copies("a\n", "a\nd\n", "d").is_empty());
    }

    #[test]
    fn checkout_reads_the_operation_id() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let wc = dir.path().join(".jj/working_copy");
        std::fs::create_dir_all(&wc)?;
        let mut bytes = vec![0x12, 0x40];
        bytes.extend([0xab; 64]);
        bytes.extend([0x1a, 0x01, b'x']);
        std::fs::write(wc.join("checkout"), bytes)?;
        assert_eq!(checkout_op(dir.path()), Some("ab".repeat(64)));
        Ok(())
    }
}
