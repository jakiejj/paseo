//! The two sides of a conflicted file, read from jj's git-style conflict
//! markers (`ui.conflict-marker-style = "git"`).
//!
//! A two-sided conflict prints, with the base section optional:
//!
//! ```text
//! <<<<<<< <label of side 1>
//! side 1 lines
//! ||||||| <label of the base>
//! base lines
//! =======
//! side 2 lines
//! >>>>>>> <label of side 2>
//! ```
//!
//! A conflict with more than two sides, or a file whose markers don't parse,
//! gives no usable sides, and the app sends the user to the editor.

use paseo_core::{ApiError, ApiResult};
use paseo_jj::Workspace;
use serde::{Deserialize, Serialize};

/// Filter before limiting. A clean tip can hide a conflict below the status page.
pub(super) async fn require_clean(ws: &Workspace, revisions: &str, outcome: &str) -> ApiResult<()> {
    let roots = format!("roots(({revisions}) & conflicts())");
    if let Some(change) = ws.log(&roots, 1, false).await?.first() {
        let id = &change.change_id[..change.short_change_id.len().max(8)];
        return Err(ApiError::conflict(format!(
            "{outcome}. Resolve conflicts in change {id} before pushing."
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ConflictSide {
    /// The label jj prints for the side: the change and its description.
    pub label: String,
    pub text: String,
}

/// Parse the first conflict in `text` into its two sides. `None` when the
/// text has no complete two-sided conflict.
pub fn two_sides(text: &str) -> Option<Vec<ConflictSide>> {
    let mut lines = text.split_inclusive('\n');
    // Everything before the first start marker is not part of the conflict.
    let start = lines.by_ref().find(|l| l.starts_with("<<<<<<<"))?;
    let first_label = marker_label(start, "<<<<<<<")?;

    let mut first = String::new();
    let mut seen_base = false;
    let mut second = String::new();
    let mut in_second = false;
    for line in lines {
        if !in_second {
            if line.starts_with("|||||||") {
                seen_base = true;
                continue;
            }
            if line.starts_with("=======") && line.trim_end() == "=======" {
                in_second = true;
                continue;
            }
            if line.starts_with("<<<<<<<") || line.starts_with(">>>>>>>") {
                // Another conflict or a marker out of place: refuse.
                return None;
            }
            if !seen_base {
                first.push_str(line);
            }
            // Base lines (after `|||||||`) are dropped.
        } else if line.starts_with(">>>>>>>") {
            let second_label = marker_label(line, ">>>>>>>")?;
            return Some(vec![
                ConflictSide {
                    label: first_label,
                    text: first,
                },
                ConflictSide {
                    label: second_label,
                    text: second,
                },
            ]);
        } else if line.starts_with("<<<<<<<")
            || line.starts_with("|||||||")
            || line.starts_with("=======")
        {
            // A third side or a second base: more than two sides.
            return None;
        } else {
            second.push_str(line);
        }
    }
    None
}

/// The label after a marker, with the marker and its line ending removed.
fn marker_label(line: &str, marker: &str) -> Option<String> {
    let rest = line.strip_prefix(marker)?;
    Some(rest.trim_end_matches(['\n', '\r']).trim_start().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real output of `jj file show` with `ui.conflict-marker-style=git`:
    /// `left` (rebase destination) with `LEFT`, `right` with `RIGHT`, base `l2`.
    const TWO_SIDED: &str = "l1\n<<<<<<< qoyywtnw 6e2a5fd3 \"left\" (rebase destination)\nLEFT\n||||||| wuownvqp 92c873c0 \"base\" (parents of rebased revision)\nl2\n=======\nRIGHT\n>>>>>>> rosxprkl 1f0ac4d9 \"right\" (rebased revision)\nl3\n";

    #[test]
    fn splits_a_two_sided_conflict_and_drops_the_base() {
        let sides = two_sides(TWO_SIDED).expect("two sides");
        assert_eq!(
            sides,
            vec![
                ConflictSide {
                    label: "qoyywtnw 6e2a5fd3 \"left\" (rebase destination)".into(),
                    text: "LEFT\n".into(),
                },
                ConflictSide {
                    label: "rosxprkl 1f0ac4d9 \"right\" (rebased revision)".into(),
                    text: "RIGHT\n".into(),
                },
            ]
        );
    }

    #[test]
    fn a_conflict_without_a_base_section_still_has_two_sides() {
        let text = "<<<<<<< a\nx\n=======\ny\n>>>>>>> b\n";
        let sides = two_sides(text).expect("two sides");
        assert_eq!(sides[0].text, "x\n");
        assert_eq!(sides[1].text, "y\n");
    }

    #[test]
    fn a_third_side_or_no_conflict_gives_no_sides() {
        assert_eq!(two_sides("plain text\n"), None);
        let three =
            "<<<<<<< a\nx\n||||||| base\nb\n=======\ny\n||||||| base2\nb\n=======\nz\n>>>>>>> c\n";
        assert_eq!(two_sides(three), None);
    }
}
