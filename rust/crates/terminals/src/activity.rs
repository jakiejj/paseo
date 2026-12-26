use std::time::{Duration, Instant};

use paseo_core::protocol::types::AttentionReason;

use crate::screen::ShellMark;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    Quiet,
    Raise(AttentionReason),
}

#[derive(Debug, Default)]
pub struct Activity {
    armed: bool,
    last_output: Option<Instant>,
    raised: bool,
    finished: bool,
    integrated: bool,
    running: bool,
    command_output: bool,
    hooked: bool,
}

impl Activity {
    pub fn on_output(&mut self, now: Instant) {
        if self.armed {
            self.last_output = Some(now);
        }
    }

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

    pub fn set_raised(&mut self) {
        self.raised = true;
    }

    pub fn on_printed(&mut self, now: Instant) {
        if self.running {
            self.command_output = true;
            self.on_output(now);
        }
    }

    pub fn on_input(&mut self) -> bool {
        self.armed = !self.hooked;
        self.last_output = None;
        self.finished = false;
        self.command_output = false;
        std::mem::take(&mut self.raised)
    }

    pub fn tick(&mut self, now: Instant, idle: Duration, watched: bool) -> Action {
        let Some(last) = self.last_output else {
            return Action::None;
        };
        if !self.finished {
            if now.saturating_duration_since(last) < idle {
                return Action::None;
            }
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
        let t0 = Instant::now();
        let mut a = Activity::default();
        a.on_mark(ShellMark::Prompt, t0);
        a.on_input();
        a.on_output(t0);
        a.on_mark(ShellMark::Running, t0);
        assert_eq!(a.tick(t0 + IDLE * 4, IDLE, false), Action::None);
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
        assert!(a.on_mark(ShellMark::Running, t0));
        a.on_printed(t0);
        a.on_hook();
        assert!(a.hooked());
        assert_eq!(a.tick(t0 + IDLE * 2, IDLE, false), Action::None);
        a.on_input();
        a.on_printed(t0 + IDLE * 2);
        assert_eq!(a.tick(t0 + IDLE * 4, IDLE, false), Action::None);
        assert!(!a.on_mark(ShellMark::Running, t0 + IDLE * 4));
        assert!(!a.on_mark(ShellMark::Finished(Some(0)), t0 + IDLE * 4));
        assert_eq!(a.tick(t0 + IDLE * 4, IDLE, false), Action::None);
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
        let t0 = Instant::now();
        let mut a = Activity::default();
        a.on_mark(ShellMark::Prompt, t0);
        a.on_input();
        a.on_output(t0);
        a.on_printed(t0);
        assert_eq!(a.tick(t0 + IDLE * 4, IDLE, false), Action::None);
    }
}
