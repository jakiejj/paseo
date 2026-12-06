//! "Is this terminal waiting for me?" heuristic (spec 4.3).
//!
//! Mostly a guess from timing: once something was typed into the terminal,
//! output followed by a quiet period means the command finished or is
//! waiting for input. A shell that prints OSC 633 marks narrows the guess:
//! only a running command (after `C`) that printed since it started and
//! since the last input counts, so a quiet `sleep` is not waiting, and the
//! echo of the typed command line is not output. `D` (command finished)
//! raises without waiting for the quiet period. One raise per input; the
//! next input re-arms it. Terminals start disarmed: a fresh shell prompt,
//! or a dev server going quiet after startup, is not news.
//!
//! An agent CLI with Paseo's hooks installed reports its state itself
//! (`Manager::report_hook`). Its report beats both the guess and the shell:
//! from the first report the timing guess is off, and the shell's `C` and
//! `D` marks no longer move the terminal's activity, until the next `A`
//! (prompt) mark. The agent runs as one long shell command, so `C` came
//! when it started and `D` comes when it quits; neither says anything about
//! the agent's turn, and `A` means the agent is gone and the shell is back.

use std::time::{Duration, Instant};

use paseo_core::protocol::types::AttentionReason;

use crate::screen::ShellMark;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    /// Quiet after input, but watched: no attention.
    Quiet,
    /// Quiet after input while nobody watched: `finished` when the shell
    /// reported the command done (`D`), else `needs_input` (the guess).
    Raise(AttentionReason),
}

#[derive(Debug, Default)]
pub struct Activity {
    /// Something was asked of the terminal and no raise happened since.
    armed: bool,
    /// Last output while armed.
    last_output: Option<Instant>,
    raised: bool,
    /// The shell reported the command finished since the input.
    finished: bool,
    /// The shell prints OSC 633 marks.
    integrated: bool,
    /// Between `C` and the next `D` or `A`.
    running: bool,
    /// The running command printed since `C` and since the last input.
    command_output: bool,
    /// An agent hook reported since the last `A` mark (see the module doc).
    hooked: bool,
}

impl Activity {
    pub fn on_output(&mut self, now: Instant) {
        if self.armed {
            self.last_output = Some(now);
        }
    }

    /// An OSC 633 mark, in output order. `D` makes the next tick raise
    /// without waiting for quiet. False when the mark must not move the
    /// terminal's activity: `C` and `D` while an agent hook owns it.
    pub fn on_mark(&mut self, mark: ShellMark, now: Instant) -> bool {
        self.integrated = true;
        if self.hooked {
            if mark != ShellMark::Prompt {
                return false;
            }
            self.hooked = false;
        }
        match mark {
            ShellMark::Running => {
                self.running = true;
                self.command_output = false;
            }
            ShellMark::Prompt => self.running = false,
            ShellMark::Finished(_) => {
                self.running = false;
                if self.armed {
                    self.last_output = Some(now);
                    self.finished = true;
                }
            }
        }
        true
    }

    /// An agent hook reported: the guess is off until the next `A` mark.
    pub fn on_hook(&mut self) {
        self.hooked = true;
        self.armed = false;
        self.last_output = None;
        self.finished = false;
        self.running = false;
        self.command_output = false;
    }

    pub fn hooked(&self) -> bool {
        self.hooked
    }

    /// A hook report raised an attention item, cleared on the next input or watcher.
    pub fn set_raised(&mut self) {
        self.raised = true;
    }

    /// Printable output after the last mark (see `Effects::printed`).
    pub fn on_printed(&mut self, now: Instant) {
        if self.running {
            self.command_output = true;
            self.on_output(now);
        }
    }

    /// Returns true when an attention item was raised and should be cleared.
    pub fn on_input(&mut self) -> bool {
        // The agent's hooks report what the input led to.
        self.armed = !self.hooked;
        self.last_output = None;
        self.finished = false;
        self.command_output = false;
        std::mem::take(&mut self.raised)
    }

    /// Called periodically. A watched terminal disarms without raising
    /// ([`Action::Quiet`]): the user saw it go quiet.
    pub fn tick(&mut self, now: Instant, idle: Duration, watched: bool) -> Action {
        let Some(last) = self.last_output else {
            return Action::None;
        };
        if !self.finished {
            if now.saturating_duration_since(last) < idle {
                return Action::None;
            }
            // Stay armed: the command may still print a question.
            if self.integrated && !(self.running && self.command_output) {
                return Action::None;
            }
        }
        self.armed = false;
        let finished = std::mem::take(&mut self.finished);
        self.last_output = None;
        if watched {
            return Action::Quiet;
        }
        self.raised = true;
        Action::Raise(if finished {
            AttentionReason::Finished
        } else {
            AttentionReason::NeedsInput
        })
    }

    /// Clear the raised flag when a watcher arrives (attention is cleared there).
    pub fn seen(&mut self) -> bool {
        std::mem::take(&mut self.raised)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FINISHED: Action = Action::Raise(AttentionReason::Finished);
    const NEEDS_INPUT: Action = Action::Raise(AttentionReason::NeedsInput);

    const IDLE: Duration = Duration::from_secs(2);

    #[test]
    fn shell_prompt_alone_is_quiet() {
        let t0 = Instant::now();
        let mut a = Activity::default();
        a.on_output(t0);
        assert_eq!(a.tick(t0 + IDLE * 2, IDLE, false), Action::None);
    }

    #[test]
    fn raises_once_after_input_then_quiet() {
        let t0 = Instant::now();
        let mut a = Activity::default();
        assert!(!a.on_input());
        a.on_output(t0);
        assert_eq!(a.tick(t0 + IDLE / 2, IDLE, false), Action::None);
        assert_eq!(a.tick(t0 + IDLE, IDLE, false), NEEDS_INPUT);
        a.on_output(t0 + IDLE * 2);
        assert_eq!(a.tick(t0 + IDLE * 4, IDLE, false), Action::None);
        assert!(a.on_input());
        assert!(!a.on_input());
    }

    #[test]
    fn command_finished_raises_without_waiting() {
        let t0 = Instant::now();
        let mut a = Activity::default();
        // Not armed: a prompt's own marks are not news.
        a.on_mark(ShellMark::Finished(Some(0)), t0);
        assert_eq!(a.tick(t0, IDLE, false), Action::None);
        a.on_input();
        a.on_output(t0);
        a.on_mark(ShellMark::Finished(Some(0)), t0);
        assert_eq!(a.tick(t0, IDLE, false), FINISHED);
        a.on_mark(ShellMark::Finished(Some(0)), t0);
        assert_eq!(a.tick(t0 + IDLE * 2, IDLE, false), Action::None);
    }

    #[test]
    fn watched_disarms_without_raising() {
        let t0 = Instant::now();
        let mut a = Activity::default();
        a.on_input();
        a.on_output(t0);
        assert_eq!(a.tick(t0 + IDLE, IDLE, true), Action::Quiet);
        assert_eq!(a.tick(t0 + IDLE * 2, IDLE, false), Action::None);
    }

    #[test]
    fn output_keeps_it_busy() {
        let t0 = Instant::now();
        let mut a = Activity::default();
        a.on_input();
        a.on_output(t0);
        a.on_output(t0 + IDLE);
        assert_eq!(a.tick(t0 + IDLE + IDLE / 2, IDLE, false), Action::None);
        assert_eq!(a.tick(t0 + IDLE * 2, IDLE, false), NEEDS_INPUT);
        assert!(a.seen());
    }

    #[test]
    fn quiet_command_is_not_waiting() {
        // `sleep 8`: the echoed command line comes before `C`, then nothing.
        let t0 = Instant::now();
        let mut a = Activity::default();
        a.on_mark(ShellMark::Prompt, t0);
        a.on_input();
        a.on_output(t0);
        a.on_mark(ShellMark::Running, t0);
        assert_eq!(a.tick(t0 + IDLE * 4, IDLE, false), Action::None);
        // It finishes: that raises.
        a.on_mark(ShellMark::Finished(Some(0)), t0 + IDLE * 4);
        assert_eq!(a.tick(t0 + IDLE * 4, IDLE, false), FINISHED);
    }

    #[test]
    fn command_asking_a_question_is_waiting() {
        let t0 = Instant::now();
        let mut a = Activity::default();
        a.on_input();
        a.on_output(t0);
        a.on_mark(ShellMark::Running, t0);
        a.on_printed(t0);
        assert_eq!(a.tick(t0 + IDLE / 2, IDLE, false), Action::None);
        assert_eq!(a.tick(t0 + IDLE, IDLE, false), NEEDS_INPUT);
    }

    #[test]
    fn only_output_after_the_last_input_counts() {
        let t0 = Instant::now();
        let mut a = Activity::default();
        a.on_input();
        a.on_mark(ShellMark::Running, t0);
        a.on_printed(t0);
        // The user answers; the command goes quiet without asking again.
        a.on_input();
        a.on_output(t0 + IDLE);
        assert_eq!(a.tick(t0 + IDLE * 4, IDLE, false), Action::None);
        a.on_printed(t0 + IDLE * 4);
        assert_eq!(a.tick(t0 + IDLE * 5, IDLE, false), NEEDS_INPUT);
    }

    #[test]
    fn a_hook_overrides_the_guess_and_the_shell_until_the_prompt() {
        let t0 = Instant::now();
        let mut a = Activity::default();
        a.on_mark(ShellMark::Prompt, t0);
        a.on_input();
        // `claude` starts: `C`, then the agent's own screen.
        assert!(a.on_mark(ShellMark::Running, t0));
        a.on_printed(t0);
        a.on_hook();
        assert!(a.hooked());
        // Quiet, input and more quiet: the hooks report, the guess stays off.
        assert_eq!(a.tick(t0 + IDLE * 2, IDLE, false), Action::None);
        a.on_input();
        a.on_printed(t0 + IDLE * 2);
        assert_eq!(a.tick(t0 + IDLE * 4, IDLE, false), Action::None);
        // Marks from the shell (a nested one, or the agent quitting) are ignored...
        assert!(!a.on_mark(ShellMark::Running, t0 + IDLE * 4));
        assert!(!a.on_mark(ShellMark::Finished(Some(0)), t0 + IDLE * 4));
        assert_eq!(a.tick(t0 + IDLE * 4, IDLE, false), Action::None);
        // ...until the prompt is back: the guess and the marks apply again.
        assert!(a.on_mark(ShellMark::Prompt, t0 + IDLE * 4));
        assert!(!a.hooked());
        a.on_input();
        assert!(a.on_mark(ShellMark::Running, t0 + IDLE * 5));
        a.on_output(t0 + IDLE * 5);
        assert!(a.on_mark(ShellMark::Finished(Some(0)), t0 + IDLE * 5));
        assert_eq!(a.tick(t0 + IDLE * 5, IDLE, false), FINISHED);
    }

    #[test]
    fn a_hook_raise_clears_on_input() {
        let mut a = Activity::default();
        a.on_hook();
        a.set_raised();
        assert!(a.on_input());
        assert!(!a.seen());
    }

    #[test]
    fn prompt_text_is_not_command_output() {
        // Typing at a prompt without running anything is not waiting.
        let t0 = Instant::now();
        let mut a = Activity::default();
        a.on_mark(ShellMark::Prompt, t0);
        a.on_input();
        a.on_output(t0);
        a.on_printed(t0);
        assert_eq!(a.tick(t0 + IDLE * 4, IDLE, false), Action::None);
    }
}
