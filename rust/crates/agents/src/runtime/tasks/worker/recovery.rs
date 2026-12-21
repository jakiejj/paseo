//! Shadow of the Claude SDK worker's turn and session recovery decisions
//! (providers/claude/rs-recovery.ts). The worker sends each decision with its
//! input as a `paseo_claude_recovery` frame, and the frames recorded while a
//! session opens in the open response's `_meta.paseo.recovery`. Rust recomputes
//! every decision and counts the comparison by kind. TypeScript stays in charge.
//!
//! Kinds: `open` (resumed session id and model), `launch` (resume binding and
//! whether Claude Code keeps its recorded system prompt), `child` (subagents
//! replayed from history on resume and the ones the inventory lists), `turn`
//! (prompt start, turn start and end, cancellation), `prompt` (the prompt's
//! stop reason or error) and `exit` (the CLI exiting, mid-turn or between
//! prompts with work running).

#[cfg(test)]
use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::super::RecoveryComparison;
#[cfg(test)]
use super::super::RecoveryKindCounts;

#[derive(Deserialize)]
struct Frame {
    input: Input,
    expected: Value,
}

#[derive(Deserialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
enum Input {
    Open {
        resuming: bool,
        requested: String,
        stored_model: Option<String>,
    },
    Launch {
        binding: Binding,
        session: Option<String>,
        receipt: Option<Receipt>,
        append_hash: String,
    },
    Child {
        replay: bool,
        child: String,
        remove: bool,
        status: Option<String>,
    },
    PromptStart,
    TurnStart {
        turn: Option<String>,
    },
    TurnEnd {
        event: TurnEnd,
        turn: Option<String>,
        code: bool,
    },
    PromptEnd {
        outcome: Outcome,
        canceled: bool,
        error: bool,
    },
    Exit {
        current: bool,
        clean: bool,
        safe: bool,
        notification_turn: bool,
        running_tasks: bool,
        turn_active: bool,
    },
}

impl Input {
    fn kind(&self) -> &'static str {
        match self {
            Input::Open { .. } => "open",
            Input::Launch { .. } => "launch",
            Input::Child { .. } => "child",
            Input::PromptStart | Input::TurnStart { .. } | Input::TurnEnd { .. } => "turn",
            Input::PromptEnd { .. } => "prompt",
            Input::Exit { .. } => "exit",
        }
    }
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Binding {
    Fresh,
    Resume,
    None,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum TurnEnd {
    Completed,
    Failed,
    Canceled,
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    Returned,
    Threw,
}

/// Claude Code's record of the system prompt for one session: the append it
/// holds, or detached once a launch replaced it.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq)]
#[serde(untagged, rename_all = "camelCase")]
enum Receipt {
    #[serde(rename_all = "camelCase")]
    Append {
        session: String,
        append_hash: String,
    },
    Detached {
        session: String,
        detached: bool,
    },
}

impl Receipt {
    fn session(&self) -> &str {
        match self {
            Receipt::Append { session, .. } | Receipt::Detached { session, .. } => session,
        }
    }
}

struct Child {
    id: String,
    status: String,
    historical: bool,
}

#[derive(Default)]
struct State {
    active: Option<String>,
    autonomous: bool,
    foreground: bool,
    cancelled: bool,
    failure: bool,
    /// In first-seen order, as the worker lists them.
    children: Vec<Child>,
}

impl State {
    fn apply(&mut self, input: Input) -> Value {
        match input {
            Input::Open {
                resuming,
                requested,
                stored_model,
            } => {
                // A load resumes the requested session with the model stored
                // for it; a new session gets its id from the first query.
                json!({
                    "session": resuming.then_some(requested),
                    "model": stored_model.filter(|_| resuming),
                })
            }
            Input::Launch {
                binding,
                session,
                receipt,
                append_hash,
            } => launch(binding, session, receipt, append_hash),
            Input::Child {
                replay,
                child,
                remove,
                status,
            } => {
                let at = self.children.iter().position(|c| c.id == child);
                // History cannot replace what the live session reported.
                let applied = !(replay && at.is_some_and(|i| !self.children[i].historical));
                if applied {
                    match (remove, at) {
                        (true, Some(i)) => {
                            self.children.remove(i);
                        }
                        (true, None) => {}
                        (false, Some(i)) => {
                            let c = &mut self.children[i];
                            c.historical = replay;
                            if let Some(status) = status {
                                c.status = status;
                            }
                        }
                        (false, None) => self.children.push(Child {
                            id: child,
                            status: status.unwrap_or_else(|| "running".into()),
                            historical: replay,
                        }),
                    }
                }
                // A replayed child still running belongs to the session before
                // the restart, so it holds nothing now.
                let listed: Vec<&str> = self
                    .children
                    .iter()
                    .filter(|c| c.status != "running" || !c.historical)
                    .map(|c| c.id.as_str())
                    .collect();
                json!({"applied": applied, "listed": listed})
            }
            Input::PromptStart => {
                self.foreground = true;
                self.cancelled = false;
                self.failure = false;
                self.turn()
            }
            Input::TurnStart { turn } => {
                self.active = turn;
                if !self.foreground {
                    self.autonomous = true;
                }
                self.turn()
            }
            Input::TurnEnd { event, turn, code } => {
                // A terminal for another turn is stale and changes nothing.
                let stale = turn.is_some() && self.active.is_some() && turn != self.active;
                if event == TurnEnd::Failed && self.foreground && !stale {
                    self.failure = code;
                }
                let mut state = None;
                if !stale {
                    self.active = None;
                    if event == TurnEnd::Canceled {
                        self.cancelled = true;
                    }
                    if self.autonomous {
                        state = Some(match event {
                            TurnEnd::Completed => "completed",
                            TurnEnd::Failed => "failed",
                            TurnEnd::Canceled => "stopped",
                        });
                    }
                    self.autonomous = false;
                }
                let mut decision = self.turn();
                decision["applied"] = json!(!stale);
                decision["state"] = json!(state);
                decision
            }
            Input::PromptEnd {
                outcome,
                canceled,
                error,
            } => {
                self.foreground = false;
                let (stop, kind) = match outcome {
                    Outcome::Returned if canceled || self.cancelled => (Some("cancelled"), false),
                    Outcome::Returned => (Some("end_turn"), false),
                    Outcome::Threw if self.cancelled => (Some("cancelled"), false),
                    // The SDK error code travels with an Error only.
                    Outcome::Threw => (None, self.failure && error),
                };
                json!({"stopReason": stop, "errorKind": kind})
            }
            Input::Exit {
                current,
                clean,
                safe,
                notification_turn,
                running_tasks,
                turn_active,
            } => {
                let outcome = if !current {
                    "ignored"
                } else if clean && safe && !notification_turn && !running_tasks {
                    "clean"
                } else if turn_active {
                    // The query pump reports the failure with the real cause.
                    "pump"
                } else {
                    // Between prompts nothing else observes the exit: fail the
                    // idle agent so its dead background work reads as ended.
                    "failed"
                };
                json!({"outcome": outcome})
            }
        }
    }

    fn turn(&self) -> Value {
        json!({
            "active": self.active,
            "autonomous": self.autonomous,
            "cancelled": self.cancelled,
            "failure": self.failure,
        })
    }
}

/// Whether a launch leaves `systemPrompt.snapshot` at the SDK default, which
/// keeps the prompt Claude Code recorded, and the receipt that holds after it.
fn launch(
    binding: Binding,
    session: Option<String>,
    receipt: Option<Receipt>,
    append_hash: String,
) -> Value {
    let (keep, receipt, unbound) = match (binding, session) {
        (Binding::Fresh, Some(session)) => (
            true,
            Some(Receipt::Append {
                session,
                append_hash,
            }),
            false,
        ),
        (Binding::Resume, Some(session)) => {
            // A receipt for another session (a fork, or the parent of one)
            // says nothing about this record.
            let same = receipt.filter(|r| r.session() == session);
            match &same {
                Some(Receipt::Append {
                    append_hash: held, ..
                }) if *held == append_hash => (true, same, false),
                _ => (
                    false,
                    Some(Receipt::Detached {
                        session,
                        detached: true,
                    }),
                    false,
                ),
            }
        }
        // Claude Code reports the new conversation's id once it starts.
        _ => (true, None, true),
    };
    json!({"keepRecord": keep, "receipt": receipt, "unbound": unbound})
}

/// Replays the worker's recovery frames and counts how each kind compared.
#[derive(Default)]
pub(super) struct Recovery {
    state: State,
    counts: RecoveryComparison,
}

impl Recovery {
    pub(super) fn compare(&mut self, frame: &Value) {
        let Ok(Frame { input, expected }) = Frame::deserialize(frame) else {
            self.counts.invalid += 1;
            tracing::warn!("invalid Claude recovery frame");
            return;
        };
        let kind = input.kind();
        let actual = self.state.apply(input);
        let counts = &mut self.counts;
        let by_kind = counts.by_kind.entry(kind.into()).or_default();
        counts.compared += 1;
        by_kind.compared += 1;
        if actual == expected {
            counts.matched += 1;
            tracing::debug!(kind, "Claude recovery: Rust matched TypeScript");
            return;
        }
        counts.mismatched += 1;
        by_kind.mismatched += 1;
        // Both sides hold only the worker's labels and fixed vocabularies.
        tracing::warn!(
            kind,
            rust = %actual,
            typescript = %expected,
            "Claude recovery: Rust and TypeScript disagree"
        );
    }

    pub(super) fn counts(&self) -> RecoveryComparison {
        self.counts.clone()
    }
}

#[test]
fn claude_provider_parity_recovery() {
    let mut shadow = State::default();
    let cases = include_str!("../../../../tests/fixtures/claude-recovery.jsonl");
    let mut kinds = BTreeMap::<&str, usize>::new();
    for (n, line) in cases.lines().enumerate() {
        let line = line.trim();
        // A blank line starts the next recorded worker session.
        if line.is_empty() {
            shadow = State::default();
            continue;
        }
        let frame: Frame =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("frame {}: {e}", n + 1));
        *kinds.entry(frame.input.kind()).or_default() += 1;
        assert_eq!(shadow.apply(frame.input), frame.expected, "frame {}", n + 1);
    }
    for kind in ["open", "launch", "child", "turn", "prompt", "exit"] {
        assert!(kinds.contains_key(kind), "no {kind} frames recorded");
    }
}

/// A live Claude Code CLI killed between prompts with a background shell running
/// (`rs-recovery.real.e2e.test.ts`).
#[test]
fn claude_provider_parity_recovery_live_exit() {
    let cases = include_str!("../../../../tests/fixtures/claude-recovery-live.jsonl");
    let mut seen = 0;
    for (n, line) in cases.lines().enumerate() {
        let row: Value =
            serde_json::from_str(line).unwrap_or_else(|e| panic!("row {}: {e}", n + 1));
        let frame =
            Frame::deserialize(&row["frame"]).unwrap_or_else(|e| panic!("row {}: {e}", n + 1));
        assert_eq!(
            State::default().apply(frame.input),
            frame.expected,
            "row {}",
            n + 1
        );
        seen += 1;
    }
    assert!(seen > 0);
}

#[test]
fn recovery_counts_each_comparison_by_kind() {
    let mut shadow = Recovery::default();
    let open = |model: &str| {
        json!({"input": {"type": "open", "resuming": true, "requested": "r1", "storedModel": "r2"},
               "expected": {"session": "r1", "model": model}})
    };
    shadow.compare(&open("r2"));
    shadow.compare(&open("r3"));
    shadow.compare(&json!({"input": {"type": "exit", "current": false}}));
    shadow.compare(&json!({"input": {"type": "prompt_start"},
        "expected": {"active": null, "autonomous": false, "cancelled": false, "failure": false}}));
    let counts = shadow.counts();
    assert_eq!(
        (
            counts.compared,
            counts.matched,
            counts.mismatched,
            counts.invalid
        ),
        (3, 2, 1, 1)
    );
    assert_eq!(
        counts.by_kind["open"],
        RecoveryKindCounts {
            compared: 2,
            mismatched: 1
        }
    );
    assert_eq!(counts.by_kind["turn"].compared, 1);
}
