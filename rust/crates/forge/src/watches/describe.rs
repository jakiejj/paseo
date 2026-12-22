//! The update lines a watch sends for a change between two reads (TS
//! `change-request-watches/index.ts` `describeUpdate`).

use std::collections::HashSet;

use super::source::{
    Activity, ChangeRequestSnapshot, ChangeRequestState, ChangeRequestStatus, CheckState, Revisions,
};

/// What a read changed: the lines to send and the activity seen since.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Update {
    pub changes: Vec<String>,
    pub seen_activity: Vec<String>,
    pub activity_updated_at: Revisions,
}

fn check_updates(previous: &ChangeRequestStatus, next: &ChangeRequestStatus) -> Vec<String> {
    let failed: HashSet<&str> = previous
        .checks
        .iter()
        .filter(|c| c.state == CheckState::Failed)
        .map(|c| c.id.as_str())
        .collect();
    let new_head = next.head_sha != previous.head_sha;
    let mut changes: Vec<String> = next
        .checks
        .iter()
        .filter(|c| c.state == CheckState::Failed && (new_head || !failed.contains(c.id.as_str())))
        .map(|c| {
            let name = serde_json::Value::from(c.name.as_str());
            match &c.url {
                Some(url) => format!("Check failed on {}: {name} ({url})", next.head_sha),
                None => format!("Check failed on {}: {name}", next.head_sha),
            }
        })
        .collect();
    if next.checks_state == CheckState::Passed
        && (previous.checks_state != CheckState::Passed || new_head)
    {
        changes.push(format!("Checks passed on {}.", next.head_sha));
    }
    changes
}

fn activity_updates(
    _url: &str,
    seen: &[String],
    revisions: &Revisions,
    activity: &[Activity],
) -> (Vec<String>, Vec<String>, Revisions) {
    let mut known: HashSet<String> = seen.iter().cloned().collect();
    let mut order = seen.to_vec();
    let revisions = revisions.clone();
    let mut changes = Vec::new();
    for a in activity {
        if known.insert(a.id.clone()) {
            order.push(a.id.clone());
            changes.push(
                a.message
                    .clone()
                    .unwrap_or_else(|| format!("New {}: {}", a.kind.label(), a.url)),
            );
        }
    }
    (changes, order, revisions)
}

/// The revisions of the activity in a first read.
pub fn collect_revisions(activity: &[Activity]) -> Revisions {
    activity
        .iter()
        .filter_map(|a| Some((a.id.clone(), a.updated_at.clone()?)))
        .collect()
}

/// The lines for `next` against the baseline `status` and `seen` activity.
pub fn describe(
    url: &str,
    status: &ChangeRequestStatus,
    seen: &[String],
    revisions: &Revisions,
    next: &ChangeRequestSnapshot,
) -> Update {
    let mut changes = check_updates(status, &next.status);
    let (activity, seen_activity, activity_updated_at) =
        activity_updates(url, seen, revisions, &next.activity);
    changes.extend(activity);
    if next.status.state != ChangeRequestState::Open {
        changes.push(format!("Change request {}.", next.status.state.as_str()));
    }
    Update {
        changes,
        seen_activity,
        activity_updated_at,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::watches::source::{ActivityKind, CheckItem};

    const URL: &str = "https://github.com/o/r/pull/1";

    fn compare(
        status: &ChangeRequestStatus,
        seen: &[String],
        next: &ChangeRequestSnapshot,
    ) -> Update {
        describe(URL, status, seen, &Revisions::new(), next)
    }

    pub fn initial() -> ChangeRequestStatus {
        ChangeRequestStatus {
            state: ChangeRequestState::Open,
            head_sha: "aaa".into(),
            checks_state: CheckState::Pending,
            checks: vec![],
            review_decision: None,
        }
    }

    pub fn check(id: &str, name: &str, state: CheckState) -> CheckItem {
        CheckItem {
            id: id.into(),
            name: name.into(),
            url: None,
            state,
        }
    }

    pub fn snap(status: ChangeRequestStatus) -> ChangeRequestSnapshot {
        ChangeRequestSnapshot {
            status,
            activity: vec![],
        }
    }

    #[test]
    fn a_new_failure_names_the_check_and_its_url_once() {
        let base = initial();
        let mut next = initial();
        next.checks_state = CheckState::Failed;
        next.checks = vec![CheckItem {
            url: Some("https://github.com/o/r/actions/runs/1".into()),
            ..check("1", "build", CheckState::Failed)
        }];
        let u = compare(&base, &[], &snap(next.clone()));
        assert_eq!(
            u.changes,
            ["Check failed on aaa: \"build\" (https://github.com/o/r/actions/runs/1)"]
        );
        // The same failure on the same head is not news.
        assert!(compare(&next, &[], &snap(next.clone())).changes.is_empty());
        // On a new head it is.
        let mut moved = next.clone();
        moved.head_sha = "bbb".into();
        assert_eq!(compare(&next, &[], &snap(moved)).changes.len(), 1);
    }

    #[test]
    fn passing_checks_report_once_per_head() {
        let base = initial();
        let mut passed = initial();
        passed.checks_state = CheckState::Passed;
        assert_eq!(
            compare(&base, &[], &snap(passed.clone())).changes,
            ["Checks passed on aaa."]
        );
        assert!(
            compare(&passed, &[], &snap(passed.clone()))
                .changes
                .is_empty()
        );
    }

    #[test]
    fn new_activity_and_terminal_states_are_reported() {
        let base = initial();
        let mut next = snap(initial());
        next.status.state = ChangeRequestState::Merged;
        next.activity = vec![
            Activity {
                id: "r1".into(),
                kind: ActivityKind::Review,
                url: "https://x/pull/1#pullrequestreview-1".into(),
                updated_at: None,
                message: None,
            },
            Activity {
                id: "a1".into(),
                kind: ActivityKind::Approval,
                url: "https://x/-/merge_requests/9#note_77".into(),
                updated_at: None,
                message: Some("Merge request approved by @alice (1/1 approvals)".into()),
            },
        ];
        let u = compare(&base, &["old".into()], &next);
        assert_eq!(
            u.changes,
            [
                "New review: https://x/pull/1#pullrequestreview-1",
                "Merge request approved by @alice (1/1 approvals)",
                "Change request merged.",
            ]
        );
        assert_eq!(u.seen_activity, ["old", "r1", "a1"]);
        assert!(
            compare(&base, &u.seen_activity, &snap(initial()))
                .changes
                .is_empty()
        );
    }
}
