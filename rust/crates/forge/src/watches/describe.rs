use std::collections::HashSet;

use super::source::{
    Activity, ChangeRequestSnapshot, ChangeRequestState, ChangeRequestStatus, CheckState, Revisions,
};

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Update {
    pub changes: Vec<String>,
    pub seen_activity: Vec<String>,
    pub activity_updated_at: Revisions,
}

fn has_pending_checks(s: &ChangeRequestStatus) -> bool {
    s.checks_state == CheckState::Pending || s.checks.iter().any(|c| c.state == CheckState::Pending)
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
    } else if changes.is_empty()
        && !new_head
        && next.checks_state == CheckState::Failed
        && has_pending_checks(previous)
        && !has_pending_checks(next)
    {
        changes.push(format!(
            "Checks settled with failures on {}.",
            next.head_sha
        ));
    }
    changes
}

fn activity_updates(
    url: &str,
    seen: &[String],
    revisions: &Revisions,
    activity: &[Activity],
) -> (Vec<String>, Vec<String>, Revisions) {
    let mut known: HashSet<String> = seen.iter().cloned().collect();
    let mut order = seen.to_vec();
    let mut revisions = revisions.clone();
    let mut changes = Vec::new();
    let mut reconciled_legacy = false;
    for a in activity {
        let is_known = known.contains(&a.id);
        let previous = revisions.get(&a.id);
        let revised = a
            .updated_at
            .as_ref()
            .is_some_and(|at| previous.is_none_or(|p| at > p));
        if is_known && !revised {
            continue;
        }
        if is_known && previous.is_none() {
            reconciled_legacy = true;
        } else {
            let verb = if is_known { "Updated" } else { "New" };
            changes.push(
                a.message
                    .clone()
                    .unwrap_or_else(|| format!("{verb} {}: {}", a.kind.label(), a.url)),
            );
        }
        if known.insert(a.id.clone()) {
            order.push(a.id.clone());
        }
        if let Some(at) = &a.updated_at {
            revisions.insert(a.id.clone(), at.clone());
        }
    }
    if reconciled_legacy {
        changes.push(format!(
            "Existing review activity reconciled after watcher upgrade; recheck current status: {url}"
        ));
    }
    (changes, order, revisions)
}

pub fn collect_revisions(activity: &[Activity]) -> Revisions {
    activity
        .iter()
        .filter_map(|a| Some((a.id.clone(), a.updated_at.clone()?)))
        .collect()
}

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
        assert!(compare(&next, &[], &snap(next.clone())).changes.is_empty());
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

    fn with(state: CheckState, checks: &[(&str, &str, CheckState)]) -> ChangeRequestStatus {
        ChangeRequestStatus {
            checks_state: state,
            checks: checks.iter().map(|(i, n, s)| check(i, n, *s)).collect(),
            ..initial()
        }
    }

    #[test]
    fn settling_with_earlier_failures_wakes_once() {
        use CheckState::*;
        let partial = with(Failed, &[("1", "lint", Failed), ("2", "build", Pending)]);
        let u = compare(&initial(), &[], &snap(partial.clone()));
        assert_eq!(u.changes, ["Check failed on aaa: \"lint\""]);
        let settled = with(Failed, &[("1", "lint", Failed), ("2", "build", Passed)]);
        let u = compare(&partial, &[], &snap(settled.clone()));
        assert_eq!(u.changes, ["Checks settled with failures on aaa."]);
        assert!(
            compare(&settled, &[], &snap(settled.clone()))
                .changes
                .is_empty()
        );
        let running = with(Pending, &[("j1", "unit", Failed), ("j2", "e2e", Pending)]);
        let done = with(Failed, &[("j1", "unit", Failed), ("j2", "e2e", Passed)]);
        assert_eq!(
            compare(&running, &[], &snap(done)).changes,
            ["Checks settled with failures on aaa."]
        );
    }

    #[test]
    fn passing_checks_mid_run_stay_quiet() {
        use CheckState::*;
        let a = with(Pending, &[("1", "lint", Pending), ("2", "unit", Pending)]);
        let b = with(Pending, &[("1", "lint", Passed), ("2", "unit", Pending)]);
        assert!(compare(&a, &[], &snap(b)).changes.is_empty());
        let c = with(
            Failed,
            &[
                ("2", "unit", Failed),
                ("3", "e2e", Pending),
                ("4", "docs", Pending),
            ],
        );
        let d = with(
            Failed,
            &[
                ("2", "unit", Failed),
                ("3", "e2e", Passed),
                ("4", "docs", Pending),
            ],
        );
        assert!(compare(&c, &[], &snap(d.clone())).changes.is_empty());
        let e = with(
            Failed,
            &[
                ("2", "unit", Failed),
                ("3", "e2e", Passed),
                ("4", "docs", Passed),
            ],
        );
        assert_eq!(
            compare(&d, &[], &snap(e)).changes,
            ["Checks settled with failures on aaa."]
        );
    }

    #[test]
    fn a_failing_last_check_is_reported_alone() {
        use CheckState::*;
        let a = with(Pending, &[("1", "lint", Passed), ("2", "test", Pending)]);
        let b = with(Failed, &[("1", "lint", Passed), ("2", "test", Failed)]);
        assert_eq!(
            compare(&a, &[], &snap(b.clone())).changes,
            ["Check failed on aaa: \"test\""]
        );
        let mut c = with(Failed, &[("3", "lint", Failed), ("4", "test", Pending)]);
        c.head_sha = "bbb".into();
        assert_eq!(
            compare(&b, &[], &snap(c.clone())).changes,
            ["Check failed on bbb: \"lint\""]
        );
        let mut d = with(Failed, &[("3", "lint", Failed), ("4", "test", Failed)]);
        d.head_sha = "bbb".into();
        assert_eq!(
            compare(&c, &[], &snap(d.clone())).changes,
            ["Check failed on bbb: \"test\""]
        );
        assert!(compare(&d, &[], &snap(d.clone())).changes.is_empty());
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

    fn comment(id: &str, at: &str) -> Activity {
        Activity {
            id: id.into(),
            kind: ActivityKind::Comment,
            url: format!("{URL}#issuecomment-{id}"),
            updated_at: Some(at.into()),
            message: None,
        }
    }

    #[test]
    fn an_edited_comment_is_reported_once_per_revision() {
        let first = comment("summary", "2026-11-27T10:00:00Z");
        let read = |a: Vec<Activity>| ChangeRequestSnapshot {
            status: initial(),
            activity: a,
        };
        let u = describe(
            URL,
            &initial(),
            &[],
            &Revisions::new(),
            &read(vec![first.clone()]),
        );
        assert_eq!(
            u.changes,
            [format!("New comment: {URL}#issuecomment-summary")]
        );
        let edited = comment("summary", "2026-11-27T11:00:00Z");
        let u2 = describe(
            URL,
            &initial(),
            &u.seen_activity,
            &u.activity_updated_at,
            &read(vec![edited.clone()]),
        );
        assert_eq!(
            u2.changes,
            [format!("Updated comment: {URL}#issuecomment-summary")]
        );
        for again in [edited, first] {
            let u3 = describe(
                URL,
                &initial(),
                &u2.seen_activity,
                &u2.activity_updated_at,
                &read(vec![again]),
            );
            assert!(u3.changes.is_empty(), "{:?}", u3.changes);
        }
        let u4 = describe(
            URL,
            &initial(),
            &u2.seen_activity,
            &u2.activity_updated_at,
            &read(vec![comment("summary", "2026-11-27T12:00:00Z")]),
        );
        assert_eq!(u4.changes.len(), 1);
        assert_eq!(u4.seen_activity, ["summary"]);
    }

    #[test]
    fn an_id_only_baseline_reconciles_once() {
        let seen = vec!["first".to_string(), "second".to_string()];
        let read = ChangeRequestSnapshot {
            status: initial(),
            activity: vec![
                comment("first", "2026-11-27T10:00:00Z"),
                comment("second", "2026-11-27T10:00:00Z"),
            ],
        };
        let u = describe(URL, &initial(), &seen, &Revisions::new(), &read);
        assert_eq!(u.changes.len(), 1);
        assert!(
            u.changes[0].contains("recheck current status"),
            "{:?}",
            u.changes
        );
        assert!(!u.changes[0].contains("#issuecomment-"));
        let again = describe(
            URL,
            &initial(),
            &u.seen_activity,
            &u.activity_updated_at,
            &read,
        );
        assert!(again.changes.is_empty());
    }
}
