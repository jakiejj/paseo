//! Headless mirror of a terminal (vt100): replay for new subscribers, plain
//! text capture for agents, answers to terminal queries and shell integration marks.

use std::num::NonZeroU16;

use vt100::capture::BasicFormattedCaptureRange;

use paseo_core::{ApiError, ApiResult};

#[derive(serde::Deserialize, schemars::JsonSchema)]
#[schemars(rename = "TerminalDefaultColors")]
pub(crate) struct Colors {
    foreground: String,
    background: String,
    cursor: Option<String>,
}

#[derive(Clone, Copy)]
pub(crate) struct Palette([[u8; 3]; 3]);

impl Default for Palette {
    fn default() -> Self {
        Self([[0xe6; 3], [0x0b; 3], [0xe6; 3]])
    }
}

impl Palette {
    pub(crate) fn resolve(colors: Colors) -> ApiResult<Self> {
        // OSC replies have no alpha. Match terminal-palette.ts by compositing
        // the background over the dark default, then both inks over it.
        fn blend(value: &str, base: [u8; 3]) -> ApiResult<[u8; 3]> {
            let invalid = || ApiError::bad_request("Must be a hex color");
            let hex = value
                .strip_prefix('#')
                .filter(|v| {
                    matches!(v.len(), 3 | 6 | 8) && v.bytes().all(|b| b.is_ascii_hexdigit())
                })
                .ok_or_else(invalid)?;
            let width = if hex.len() == 3 { 1 } else { 2 };
            let alpha = if hex.len() == 8 {
                u16::from_str_radix(&hex[6..], 16).map_err(|_| invalid())?
            } else {
                255
            };
            let mut result = base;
            for (i, c) in result.iter_mut().enumerate() {
                let n = u16::from_str_radix(&hex[i * width..(i + 1) * width], 16)
                    .map_err(|_| invalid())?;
                let n = if width == 1 { 17 * n } else { n };
                *c = ((n * alpha + u16::from(*c) * (255 - alpha) + 127) / 255) as u8;
            }
            Ok(result)
        }
        let bg = blend(&colors.background, Self::default().0[1])?;
        let fg = blend(&colors.foreground, bg)?;
        let cursor = colors
            .cursor
            .as_deref()
            .map(|c| blend(c, bg))
            .transpose()?
            .unwrap_or(fg);
        Ok(Self([fg, bg, cursor]))
    }
    fn light(self) -> bool {
        let [r, g, b] = self.0[1].map(u32::from);
        2126 * r + 7152 * g + 722 * b >= 1_275_000
    }
    pub(crate) fn colorfgbg(self) -> &'static str {
        if self.light() { "0;15" } else { "15;0" }
    }
    fn report(self) -> &'static str {
        if self.light() {
            "\x1b[?997;2n"
        } else {
            "\x1b[?997;1n"
        }
    }
}

/// OSC 633 (VS Code shell integration) marks we act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellMark {
    /// `A`: the prompt is being drawn.
    Prompt,
    /// `C`: a command started running.
    Running,
    /// `D[;code]`: the command finished.
    Finished(Option<i32>),
}

/// What parsing a chunk asks of the daemon.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Effects {
    /// Bytes to write back to the pty (query answers).
    pub reply: Vec<u8>,
    pub marks: Vec<ShellMark>,
    /// Printable text came after the last OSC 633 mark (anywhere, when the
    /// chunk has no mark). Escape sequences and control bytes don't count,
    /// so a title update or a bare newline is not output.
    pub printed: bool,
    /// The last window title (OSC 0/2) set, with control characters removed,
    /// trimmed and capped at [`MAX_TITLE`] characters; empty when the
    /// program cleared it.
    pub title: Option<String>,
}

/// Longest window title kept, in characters (as `terminal.rename`).
pub const MAX_TITLE: usize = 200;

/// A window title a program set, safe to show: no control characters,
/// trimmed, at most [`MAX_TITLE`] characters.
pub fn clean_title(raw: &[u8]) -> String {
    let s: String = String::from_utf8_lossy(raw)
        .chars()
        .filter(|c| !c.is_control())
        .collect();
    s.trim()
        .chars()
        .take(MAX_TITLE)
        .collect::<String>()
        .trim_end()
        .to_string()
}

#[derive(Default)]
struct Hooks {
    out: Effects,
    palette: Palette,
    palette_owner: Option<String>,
    report_scheme: bool,
    /// Kitty keyboard protocol flags and their push stack, so `CSI ? u`
    /// reports the current flags.
    kitty_flags: u16,
    kitty_stack: Vec<u16>,
}

/// Bound on pushed kitty keyboard flags; a program that only pushes would
/// otherwise grow the stack forever. The oldest entry is dropped.
const KITTY_STACK_MAX: usize = 256;

impl Hooks {
    /// `CSI > n u` push, `CSI = n;m u` set, `CSI < n u` pop, `CSI ? u` query,
    /// with the TS daemon's semantics (`terminal-input-mode.ts`): `=` with
    /// mode 0 clears and any other mode sets the flags to `n`. vte reports an
    /// omitted parameter as 0, so `CSI > u` pushes flags 0 where TS uses 1;
    /// programs send the flags explicitly.
    fn kitty(&mut self, prefix: u8, p: &[Option<u16>]) -> Option<String> {
        let first = p.first().copied().flatten();
        match prefix {
            b'>' => {
                if self.kitty_stack.len() == KITTY_STACK_MAX {
                    self.kitty_stack.remove(0);
                }
                self.kitty_stack.push(self.kitty_flags);
                self.kitty_flags = first.unwrap_or(1);
            }
            b'=' => {
                let mode = p.get(1).copied().flatten().unwrap_or(1);
                self.kitty_flags = if mode == 0 { 0 } else { first.unwrap_or(0) };
            }
            b'<' => {
                for _ in 0..first.unwrap_or(1).max(1) {
                    self.kitty_flags = self.kitty_stack.pop().unwrap_or(0);
                }
            }
            b'?' => return Some(format!("\x1b[?{}u", self.kitty_flags)),
            _ => {}
        }
        None
    }
}

fn first_params(params: &[&[u16]]) -> Vec<u16> {
    params
        .iter()
        .map(|p| p.first().copied().unwrap_or(0))
        .collect()
}

/// An OSC 633 `D` exit code: `-?[0-9]+` as the TS daemon accepts it (no
/// `+`, no spaces), clamped to the i32 range so an out-of-range code still
/// marks the command finished.
fn exit_code(b: &[u8]) -> Option<i32> {
    let (neg, digits) = match b.split_first() {
        Some((b'-', rest)) => (true, rest),
        _ => (false, b),
    };
    if digits.is_empty() || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut n: i64 = 0;
    for d in digits {
        // Saturates well past i32 before it could overflow i64.
        n = (n * 10 + i64::from(d - b'0')).min(i64::from(u32::MAX));
    }
    let n = if neg { -n } else { n };
    i32::try_from(n.clamp(i64::from(i32::MIN), i64::from(i32::MAX))).ok()
}

impl vt100::Callbacks for Hooks {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.out.title = Some(clean_title(title));
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        if i1 == Some(b'?') && i2 == Some(b'$') && c == 'p' && first_params(params) == [2031] {
            let state = if self.report_scheme { 1 } else { 2 };
            self.out
                .reply
                .extend_from_slice(format!("\x1b[?2031;{state}$y").as_bytes());
            return;
        }
        if i2.is_some() {
            return;
        }
        if c == 'u'
            && let Some(prefix) = i1
        {
            let p: Vec<Option<u16>> = params.iter().map(|p| p.first().copied()).collect();
            if let Some(reply) = self.kitty(prefix, &p) {
                self.out.reply.extend_from_slice(reply.as_bytes());
            }
            return;
        }
        let p = first_params(params);
        let none = p.is_empty() || p == [0];
        let reply = match (i1, c) {
            (Some(b'?'), 'n') if p == [996] => self.palette.report().into(),
            (Some(b'?'), 'h' | 'l') if p.contains(&2031) => {
                self.report_scheme = c == 'h';
                return;
            }
            // DA1: VT220 with ANSI colour, as xterm.js answers.
            (None, 'c') if none => "\x1b[?62;4;22c".to_string(),
            // DA2
            (Some(b'>'), 'c') if none => "\x1b[>0;276;0c".to_string(),
            (None, 'n') if p == [5] => "\x1b[0n".to_string(),
            (None, 'n') if p == [6] => {
                let (r, c) = screen.cursor_position();
                format!("\x1b[{};{}R", r + 1, c + 1)
            }
            (Some(b'?'), 'n') if p == [6] => {
                let (r, c) = screen.cursor_position();
                format!("\x1b[?{};{}R", r + 1, c + 1)
            }
            _ => return,
        };
        self.out.reply.extend_from_slice(reply.as_bytes());
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        match params {
            [b"633", b"A", ..] => self.out.marks.push(ShellMark::Prompt),
            [b"633", b"C", ..] => self.out.marks.push(ShellMark::Running),
            [b"633", b"D"] => self.out.marks.push(ShellMark::Finished(None)),
            // Only the exact shape our integration prints: a foreground
            // command can print arbitrary control bytes.
            [b"633", b"D", code] => {
                if let Some(code) = exit_code(code) {
                    self.out.marks.push(ShellMark::Finished(Some(code)));
                }
            }
            [first, rest @ ..] => {
                // `OSC 10;?;? ST` asks for 10 and 11: each `?` queries the next colour.
                let Some(start) = [b"10", b"11", b"12"]
                    .iter()
                    .position(|code| code.as_slice() == *first)
                else {
                    return;
                };
                for (i, q) in rest.iter().enumerate() {
                    let Some([r, g, b]) = self.palette.0.get(start + i) else {
                        break;
                    };
                    if *q == b"?" {
                        let code = 10 + start + i;
                        let rgb = format!("rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}");
                        let r = format!("\x1b]{code};{rgb}\x1b\\");
                        self.out.reply.extend_from_slice(r.as_bytes());
                    }
                }
            }
            _ => {}
        }
    }
}

/// The bytes after the last OSC 633 sequence's terminator; `None` when it
/// started in an earlier chunk or ends in a later one.
fn after_last_mark(bytes: &[u8]) -> Option<&[u8]> {
    const START: &[u8] = b"\x1b]633;";
    let start = bytes.windows(START.len()).rposition(|w| w == START)? + START.len();
    let rest = &bytes[start..];
    let end = rest.iter().enumerate().find_map(|(i, b)| match b {
        0x07 => Some(i + 1),
        0x1b if rest.get(i + 1) == Some(&b'\\') => Some(i + 2),
        _ => None,
    })?;
    Some(&rest[end..])
}

/// True if `bytes` holds text a person would see: anything but control
/// bytes and escape sequences (CSI, OSC/DCS/APC strings, two-byte escapes).
fn has_printable(bytes: &[u8]) -> bool {
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            0x1b => {
                i += 1;
                match bytes.get(i) {
                    Some(b'[') => {
                        i += 1;
                        while bytes.get(i).is_some_and(|b| !(0x40..=0x7e).contains(b)) {
                            i += 1;
                        }
                    }
                    Some(b']' | b'P' | b'_' | b'^' | b'X') => {
                        while i < bytes.len() && bytes[i] != 0x07 {
                            if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'\\') {
                                i += 1;
                                break;
                            }
                            i += 1;
                        }
                    }
                    _ => {}
                }
            }
            b if b < 0x20 || b == 0x7f => {}
            _ => return true,
        }
        i += 1;
    }
    false
}

/// The scrollback and screen rows of `screen` as plain lines with SGR kept,
/// wrapped rows joined so the client re-wraps them identically, then a
/// reset. Nothing when there is no scrollback.
fn push_history(screen: &vt100::Screen, out: &mut String) {
    if screen.scrollback_len() == 0 {
        return;
    }
    let mut basic = String::new();
    let mut state = Default::default();
    // Writing into a String cannot fail.
    let _ = screen
        .write_contents_formatted_basic(&mut basic, BasicFormattedCaptureRange::Full(&mut state));
    out.push_str(&basic.replace('\n', "\r\n"));
    out.push_str("\x1b[m");
}

pub struct Screen {
    parser: vt100::Parser<Hooks>,
    /// The main screen as it was when a program switched to the alternate
    /// screen, so a replay can draw it (and its scrollback) underneath:
    /// vt100 hides the main grid while the alternate one is active. The
    /// main screen takes no output meanwhile, only resizes.
    main: Option<vt100::Screen>,
}

fn nz(n: u16) -> NonZeroU16 {
    NonZeroU16::new(n).unwrap_or(NonZeroU16::MIN)
}

/// Where the first switch to the alternate screen starts in `bytes`, and its
/// length. A switch split across chunks is missed; the replay then has no
/// main screen under the alternate one.
fn alt_enter(bytes: &[u8]) -> Option<(usize, usize)> {
    [&b"\x1b[?1049h"[..], b"\x1b[?1047h", b"\x1b[?47h"]
        .iter()
        .filter_map(|seq| {
            let at = bytes.windows(seq.len()).position(|w| w == *seq)?;
            Some((at, seq.len()))
        })
        .min()
}

/// Resolve a line number (negative counts from the end) to an index in
/// `0..total`, clamped, as the TS daemon's capture does.
fn line_index(n: Option<i64>, total: usize, default: usize) -> usize {
    let Some(n) = n else { return default };
    let total = i64::try_from(total).unwrap_or(i64::MAX);
    let i = if n < 0 { total + n } else { n };
    usize::try_from(i.clamp(0, total - 1)).unwrap_or(0)
}

pub struct Capture {
    pub text: String,
    pub cursor: (u16, u16),
}

impl Screen {
    pub fn new(cols: u16, rows: u16, scrollback: usize) -> Self {
        Self {
            parser: vt100::Parser::new_with_callbacks(
                nz(rows),
                nz(cols),
                scrollback,
                Hooks::default(),
            ),
            main: None,
        }
    }

    pub(crate) fn palette(
        &mut self,
        client: String,
        claim: bool,
        palette: Palette,
    ) -> Option<&'static str> {
        let hooks = self.parser.callbacks_mut();
        if !claim && hooks.palette_owner.as_ref() != Some(&client) {
            return None;
        }
        hooks.palette_owner = Some(client);
        let changed = hooks.palette.light() != palette.light();
        hooks.palette = palette;
        (changed && hooks.report_scheme).then(|| palette.report())
    }

    /// Parse output. Terminal queries (DSR, DA1/DA2, OSC 10/11/12, kitty
    /// `CSI ? u`) are answered in [`Effects::reply`] whether or not a client
    /// is attached, as the TS daemon does: the app's renderer never answers,
    /// and `paseo terminal attach` drops its local terminal's answers.
    pub fn process(&mut self, bytes: &[u8]) -> Effects {
        let mut rest = bytes;
        while let Some((at, len)) = alt_enter(rest) {
            self.parser.process(&rest[..at]);
            if !self.parser.screen().alternate_screen() {
                self.main = Some(self.parser.screen().clone());
            }
            self.parser.process(&rest[at..at + len]);
            rest = &rest[at + len..];
        }
        self.parser.process(rest);
        if !self.parser.screen().alternate_screen() {
            self.main = None;
        }
        let mut out = std::mem::take(&mut self.parser.callbacks_mut().out);
        let after = if out.marks.is_empty() {
            Some(bytes)
        } else {
            after_last_mark(bytes)
        };
        out.printed = after.is_some_and(has_printable);
        out
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.parser.screen_mut().set_size(nz(rows), nz(cols));
        if let Some(main) = &mut self.main {
            main.set_size(nz(rows), nz(cols));
        }
    }

    /// ANSI that redraws scrollback, screen, cursor and input modes on a
    /// fresh terminal of the same size.
    ///
    /// Scrollback goes first as plain lines (SGR kept, wrapped rows joined so
    /// the client re-wraps them identically); printing scrollback + screen rows
    /// leaves exactly the scrollback above the viewport, and then the exact
    /// screen redraw (which starts with a clear) paints over the viewport.
    /// With the alternate screen active, the main screen is drawn that way
    /// first, then the switch, then the alternate screen.
    pub fn replay(&self) -> String {
        let screen = self.parser.screen();
        let mut out = String::new();
        if screen.alternate_screen() {
            if let Some(main) = &self.main {
                push_history(main, &mut out);
                out.push_str(&main.contents_formatted());
            }
            out.push_str("\x1b[?1049h");
        } else {
            push_history(screen, &mut out);
        }
        out.push_str(&screen.state_formatted());
        out
    }

    /// Plain text of the screen, preceded by up to `scrollback` history lines.
    /// Trailing whitespace and trailing blank lines are trimmed.
    pub fn capture(&mut self, scrollback: usize) -> Capture {
        let screen = self.parser.screen();
        let skip = screen.scrollback_len().saturating_sub(scrollback);
        let mut lines: Vec<String> = screen.all_rows(false).skip(skip).collect();
        while lines.last().is_some_and(String::is_empty) {
            lines.pop();
        }
        Capture {
            text: lines.join("\n"),
            cursor: screen.cursor_position(),
        }
    }

    /// Lines `start..=end` of the whole buffer (scrollback then screen rows,
    /// trailing whitespace trimmed), like the TS
    /// daemon's capture: negative numbers count from the end, out-of-range
    /// ones clamp, and the defaults are the first and last line. With `ansi`
    /// the lines keep their SGR attributes.
    pub fn lines(&self, start: Option<i64>, end: Option<i64>, ansi: bool) -> Vec<String> {
        let total = self.total_lines();
        if total == 0 {
            return vec![];
        }
        let first = line_index(start, total, 0);
        let last = line_index(end, total, total - 1);
        if first > last {
            return vec![];
        }
        self.parser
            .screen()
            .all_rows(ansi)
            .skip(first)
            .take(last - first + 1)
            .collect()
    }

    /// Lines in the buffer: history plus screen rows.
    pub fn total_lines(&self) -> usize {
        self.parser.screen().scrollback_len() + usize::from(self.size_rc().0)
    }

    /// The last `limit` lines of output (history included), blank lines at
    /// either end dropped, and at most `max_chars` characters counted from
    /// the end: what a terminal printed before it exited.
    pub fn last_lines(&mut self, limit: usize, max_chars: usize) -> Vec<String> {
        let text = self.capture(limit).text;
        let lines: Vec<&str> = text.lines().skip_while(|l| l.is_empty()).collect();
        let mut out: Vec<String> = vec![];
        let mut budget = max_chars;
        for line in lines.iter().rev().take(limit) {
            let n = line.chars().count();
            if n >= budget {
                if budget > 0 {
                    out.push(line.chars().skip(n - budget).collect());
                }
                break;
            }
            budget -= n;
            out.push((*line).to_string());
        }
        out.reverse();
        out
    }

    fn size_rc(&self) -> (u16, u16) {
        let (r, c) = self.parser.screen().size();
        (r.get(), c.get())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(s: &mut Screen, text: &str) {
        s.process(text.as_bytes());
    }

    fn reply(s: &mut Screen, text: &str) -> String {
        String::from_utf8_lossy(&s.process(text.as_bytes()).reply).into_owned()
    }

    #[test]
    fn palette_tracks_focus_and_answers_queries_from_the_first_byte() -> ApiResult<()> {
        let mut s = Screen::new(80, 24, 0);
        let light = Palette::resolve(Colors {
            background: "#fff".into(),
            foreground: "#00000080".into(),
            cursor: Some("#123".into()),
        })?;
        assert_eq!(light.colorfgbg(), "0;15");
        assert_eq!(s.palette("one".into(), true, light), None);
        assert_eq!(
            reply(&mut s, "\x1b]10;?;?;?\x07\x1b[?996n"),
            "\x1b]10;rgb:7f7f/7f7f/7f7f\x1b\\\x1b]11;rgb:ffff/ffff/ffff\x1b\\\x1b]12;rgb:1111/2222/3333\x1b\\\x1b[?997;2n"
        );
        assert_eq!(reply(&mut s, "\x1b[?2031h\x1b[?2031$p"), "\x1b[?2031;1$y");
        assert_eq!(
            s.palette("two".into(), true, Palette::default()),
            Some("\x1b[?997;1n")
        );
        assert_eq!(s.palette("one".into(), false, light), None);
        assert_eq!(reply(&mut s, "\x1b[?996n"), "\x1b[?997;1n");
        assert_eq!(s.palette("two".into(), false, light), Some("\x1b[?997;2n"));
        Ok(())
    }

    #[test]
    fn answers_queries() {
        let mut s = Screen::new(20, 5, 0);
        assert_eq!(reply(&mut s, "ab\r\ncd\x1b[6n"), "\x1b[2;3R");
        assert_eq!(reply(&mut s, "\x1b[?6n"), "\x1b[?2;3R");
        assert_eq!(reply(&mut s, "\x1b[5n"), "\x1b[0n");
        assert_eq!(reply(&mut s, "\x1b[c"), "\x1b[?62;4;22c");
        assert_eq!(reply(&mut s, "\x1b[0c"), "\x1b[?62;4;22c");
        assert_eq!(reply(&mut s, "\x1b[>c"), "\x1b[>0;276;0c");
        assert_eq!(
            reply(&mut s, "\x1b]11;?\x07"),
            "\x1b]11;rgb:0b0b/0b0b/0b0b\x1b\\"
        );
        assert_eq!(
            reply(&mut s, "\x1b]10;?;?\x1b\\"),
            "\x1b]10;rgb:e6e6/e6e6/e6e6\x1b\\\x1b]11;rgb:0b0b/0b0b/0b0b\x1b\\"
        );
        // Setting a colour is not a query.
        assert_eq!(reply(&mut s, "\x1b]11;#000000\x07"), "");
    }

    #[test]
    fn shell_integration_marks() {
        let mut s = Screen::new(20, 5, 0);
        let e = s.process(
            b"\x1b]633;A\x07$ \x1b]633;B\x07\x1b]633;C\x07out\x1b]633;D;2\x07\x1b]633;D\x07\x1b]633;D;x\x07"
        );
        assert_eq!(
            e.marks,
            vec![
                ShellMark::Prompt,
                ShellMark::Running,
                ShellMark::Finished(Some(2)),
                ShellMark::Finished(None),
            ]
        );
        assert_eq!(s.capture(0).text, "$ out");
    }

    #[test]
    fn printed_counts_text_after_the_last_mark() {
        let mut s = Screen::new(40, 5, 0);
        let mut printed = |t: &str| s.process(t.as_bytes()).printed;
        // Control bytes and escape sequences are not output.
        assert!(!printed(
            "\x1b]633;C\x07\r\n\x1b]0;title\x07\x1b[31m\x1b[m\x1b=\x1b]2;t\x1b\\"
        ));
        assert!(printed("\x1b]633;C\x07Continue? [y/n] "));
        assert!(printed("\x1b[1mout"));
        assert!(!printed("out\x1b]633;D;0\x07\r\n"));
        assert!(printed("\x1b]633;D;0\x07\x1b]633;A\x07$ "));
        assert!(!printed(""));
        // A mark split across chunks: unknown, so not output.
        assert!(!printed("\x1b]633;"));
        assert!(!printed("C\x07"));
    }

    #[test]
    fn titles_are_cleaned() {
        let mut s = Screen::new(20, 5, 0);
        assert_eq!(s.process(b"x").title, None);
        let e = s.process(b"\x1b]0;one\x07\x1b]2;  two\x08\x7f words \x1b\\");
        assert_eq!(e.title.as_deref(), Some("two words"));
        // OSC 1 sets the icon name only.
        assert_eq!(s.process(b"\x1b]1;icon\x07").title, None);
        assert_eq!(s.process(b"\x1b]2;\x07").title.as_deref(), Some(""));
        let long = format!("\x1b]2;{}\x07", "\u{e9}".repeat(300));
        let t = s.process(long.as_bytes()).title.unwrap_or_default();
        assert_eq!(t.chars().count(), MAX_TITLE);
        assert_eq!(clean_title("a\u{9b}b\tc".as_bytes()), "abc");
    }

    #[test]
    fn last_lines_keep_the_tail() {
        let mut s = Screen::new(10, 3, 100);
        feed(&mut s, "\r\n\r\na\r\nb\r\nc\r\nd\r\nlonger\r\n");
        assert_eq!(s.last_lines(12, 1000), ["a", "b", "c", "d", "longer"]);
        assert_eq!(s.last_lines(2, 1000), ["d", "longer"]);
        assert_eq!(s.last_lines(12, 7), ["d", "longer"]);
        assert_eq!(s.last_lines(12, 4), ["nger"]);
        assert!(Screen::new(10, 3, 0).last_lines(12, 100).is_empty());
    }

    #[test]
    fn answers_kitty_keyboard_query() {
        // Recorded against the TS daemon (terminal-input-mode.ts).
        let mut s = Screen::new(20, 5, 0);
        assert_eq!(reply(&mut s, "\x1b[?u"), "\x1b[?0u");
        assert_eq!(reply(&mut s, "\x1b[?1u"), "\x1b[?0u");
        assert_eq!(reply(&mut s, "\x1b[?2004h\x1b[?u"), "\x1b[?0u");
        assert_eq!(reply(&mut s, "\x1b[>1u\x1b[?u"), "\x1b[?1u");
        // vte reads an omitted flag as 0, so `CSI > u` pushes 0 (TS: 1).
        assert_eq!(reply(&mut s, "\x1b[>u\x1b[?u"), "\x1b[?0u");
        assert_eq!(reply(&mut s, "\x1b[>5u\x1b[?u"), "\x1b[?5u");
        assert_eq!(reply(&mut s, "\x1b[<u\x1b[?u"), "\x1b[?0u");
        assert_eq!(reply(&mut s, "\x1b[<u\x1b[?u"), "\x1b[?1u");
        assert_eq!(reply(&mut s, "\x1b[<9u\x1b[?u"), "\x1b[?0u");
        assert_eq!(reply(&mut s, "\x1b[=3u\x1b[?u"), "\x1b[?3u");
        assert_eq!(reply(&mut s, "\x1b[=7;0u\x1b[?u"), "\x1b[?0u");
        // Restore cursor (`CSI u`) is not a kitty sequence.
        assert_eq!(reply(&mut s, "\x1b[u"), "");
        assert_eq!(reply(&mut s, "\x1b[>8u\x1b[?u"), "\x1b[?8u");
        // The recorded mixed case.
        let mut s = Screen::new(80, 24, 0);
        let e = s.process(b"ab\r\ncd\x1b[6n\x1b[c\x1b]633;D;7\x07\x1b]633;D;+7\x07\x1b[?u");
        assert_eq!(
            String::from_utf8_lossy(&e.reply),
            "\x1b[2;3R\x1b[?62;4;22c\x1b[?0u"
        );
        assert_eq!(e.marks, vec![ShellMark::Finished(Some(7))]);
    }

    #[test]
    fn exit_codes_follow_ts_grammar_and_clamp() {
        let mut s = Screen::new(20, 5, 0);
        let mut marks = |t: &str| s.process(t.as_bytes()).marks;
        let fin = |c| vec![ShellMark::Finished(Some(c))];
        assert_eq!(marks("\x1b]633;D;0\x07"), fin(0));
        assert_eq!(marks("\x1b]633;D;-0\x07"), fin(0));
        assert_eq!(marks("\x1b]633;D;-1\x07"), fin(-1));
        assert_eq!(marks("\x1b]633;D;007\x07"), fin(7));
        assert_eq!(marks("\x1b]633;D;2147483648\x07"), fin(i32::MAX));
        assert_eq!(
            marks("\x1b]633;D;99999999999999999999999\x07"),
            fin(i32::MAX)
        );
        assert_eq!(marks("\x1b]633;D;-2147483649\x07"), fin(i32::MIN));
        for bad in ["+7", "+1", "", "-", " 7", "7 ", "1e3", "x"] {
            assert!(
                marks(&format!("\x1b]633;D;{bad}\x07")).is_empty(),
                "{bad:?}"
            );
        }
        assert!(marks("\x1b]633;D;8;extra\x07").is_empty());
    }

    #[test]
    fn capture_with_scrollback() {
        let mut s = Screen::new(20, 3, 100);
        for i in 0..6 {
            feed(&mut s, &format!("line{i}\r\n"));
        }
        let c = s.capture(0);
        assert_eq!(c.text, "line4\nline5");
        assert_eq!(c.cursor, (2, 0));
        assert_eq!(s.capture(2).text, "line2\nline3\nline4\nline5");
        assert_eq!(
            s.capture(100).text,
            "line0\nline1\nline2\nline3\nline4\nline5"
        );
        // Capturing leaves the live view in place.
        feed(&mut s, "x");
        assert_eq!(s.capture(0).text, "line4\nline5\nx");
    }

    #[test]
    fn replay_reproduces_screen_and_history() {
        let mut s = Screen::new(10, 3, 100);
        feed(&mut s, "\x1b[31mred\x1b[m\r\n");
        for i in 0..4 {
            feed(&mut s, &format!("l{i}\r\n"));
        }
        feed(&mut s, "0123456789abc");
        let mut copy = Screen::new(10, 3, 100);
        copy.process(s.replay().as_bytes());
        assert_eq!(copy.capture(100).text, s.capture(100).text);
        assert_eq!(copy.capture(0).cursor, s.capture(0).cursor);
        assert!(s.replay().contains("\x1b[31m"));
    }

    /// The replay drawn on a fresh screen of the same size has the same
    /// rows (text and SGR), cursor and screen.
    fn assert_replays(s: &Screen) {
        let (rows, cols) = s.size_rc();
        let mut copy = Screen::new(cols, rows, 1000);
        copy.process(s.replay().as_bytes());
        let all = |s: &Screen| s.parser.screen().all_rows(true).collect::<Vec<_>>();
        assert_eq!(all(&copy), all(s));
        assert_eq!(
            copy.parser.screen().cursor_position(),
            s.parser.screen().cursor_position()
        );
        assert_eq!(
            copy.parser.screen().alternate_screen(),
            s.parser.screen().alternate_screen()
        );
    }

    #[test]
    fn replay_of_alternate_screen_keeps_the_main_screen() {
        let mut s = Screen::new(10, 3, 100);
        feed(&mut s, "\x1b[32mone\x1b[m\r\ntwo\r\nthree\r\nfour\r\n$ vim");
        feed(&mut s, "\x1b[?1049h\x1b[Hvim");
        let mut copy = Screen::new(10, 3, 100);
        copy.process(s.replay().as_bytes());
        assert_eq!(copy.capture(0).text, "vim");
        assert!(copy.parser.screen().alternate_screen());
        // Leaving the alternate screen shows the same main screen and history.
        for t in [&mut s, &mut copy] {
            feed(t, "\x1b[?1049l");
        }
        assert_eq!(copy.capture(100).text, "one\ntwo\nthree\nfour\n$ vim");
        assert_replays(&s);
        let all = |s: &Screen| s.parser.screen().all_rows(true).collect::<Vec<_>>();
        assert_eq!(all(&copy), all(&s));
        assert_eq!(copy.capture(0).cursor, s.capture(0).cursor);
    }

    #[test]
    fn main_screen_follows_resizes_under_the_alternate_screen() {
        let mut s = Screen::new(10, 3, 100);
        feed(&mut s, "a\r\nb\r\nc\r\nd\x1b[?1049h");
        // A switch split across chunks still counts once it is whole.
        feed(&mut s, "x\x1b[?1049l\x1b[?10");
        feed(&mut s, "49hvim");
        assert!(s.main.is_none(), "split switch is missed");
        feed(&mut s, "\x1b[?1049l\x1b[?47hvim");
        s.resize(12, 4);
        assert_eq!(s.main.as_ref().map(|m| m.size().1.get()), Some(12));
        assert_replays(&s);
        feed(&mut s, "\x1b[?47l");
        assert!(s.main.is_none());
        assert_replays(&s);
    }

    /// Cursor column after `text` on a 20-column screen and the first
    /// cell's contents, recorded from @xterm/headless 6.1 with
    /// addon-unicode-graphemes (`15-graphemes`), as the app renders.
    const XTERM_WIDTHS: &[(&str, u16, &str)] = &[
        ("a\u{4e2d}\u{6587}b", 6, "a"),
        ("e\u{301}x", 2, "e\u{301}"),
        ("\u{1f600}x", 3, "\u{1f600}"),
        (
            "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}x",
            3,
            "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}",
        ),
        // A cell holds 22 bytes, so a longer cluster loses its tail but
        // keeps its width.
        (
            "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}\u{200d}\u{1f466}x",
            3,
            "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}",
        ),
        ("\u{1f44d}\u{1f3fd}x", 3, "\u{1f44d}\u{1f3fd}"),
        (
            "\u{1f44d}\u{1f3fd}\u{1f3fd}x",
            3,
            "\u{1f44d}\u{1f3fd}\u{1f3fd}",
        ),
        ("\u{1f1ef}\u{1f1f5}x", 3, "\u{1f1ef}\u{1f1f5}"),
        ("\u{1f1ef}\u{1f1f5}\u{1f1fa}x", 4, "\u{1f1ef}\u{1f1f5}"),
        ("\u{1f1ef}x", 2, "\u{1f1ef}"),
        ("\u{2764}\u{fe0f}x", 3, "\u{2764}\u{fe0f}"),
        ("\u{263a}x", 2, "\u{263a}"),
        ("e\u{301}\u{302}x", 2, "e\u{301}\u{302}"),
        ("a\u{200d}b", 2, "a\u{200d}"),
        ("\u{1f468}\u{200d}x", 3, "\u{1f468}\u{200d}"),
        ("\u{ac00}x", 3, "\u{ac00}"),
    ];

    #[test]
    fn grapheme_widths_match_xterm() {
        for (text, col, first) in XTERM_WIDTHS {
            let mut s = Screen::new(20, 3, 0);
            feed(&mut s, text);
            let screen = s.parser.screen();
            assert_eq!(screen.cursor_position(), (0, *col), "{text:?}");
            let cell = screen.cell(0, 0).map(vt100::Cell::contents);
            assert_eq!(cell, Some(*first), "{text:?}");
            assert_replays(&s);
        }
    }

    #[test]
    fn replay_keeps_wide_and_combined_characters() {
        let mut s = Screen::new(9, 3, 100);
        // Wide characters, emoji clusters and combining marks, wrapping at
        // the right edge (a wide character that doesn't fit moves down).
        for line in [
            "\u{4e2d}\u{6587}\u{5b57}\u{7b26}\u{4e32}",
            "ab\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}cd\u{1f1ef}\u{1f1f5}e",
            "\x1b[1;31m\u{1f44d}\u{1f3fd}\x1b[m e\u{301}\u{302} \u{2764}\u{fe0f}!",
            "x\u{1f600}\u{1f600}\u{1f600}\u{1f600}\u{1f600}",
        ] {
            feed(&mut s, line);
            feed(&mut s, "\r\n");
        }
        feed(&mut s, "\u{1f600}\u{1f600}");
        assert!(s.parser.screen().scrollback_len() > 0);
        assert_replays(&s);
        let text = s.capture(100).text;
        assert!(text.contains("\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467}cd\u{1f1ef}\u{1f1f5}"));
        assert!(text.contains("e\u{301}\u{302}"));
    }

    #[test]
    fn a_wide_character_that_does_not_fit_wraps_the_row() {
        // As xterm: the last column stays empty and the row counts as
        // wrapped, so a replay re-wraps it the same way.
        let mut s = Screen::new(5, 3, 0);
        feed(&mut s, "abcd\u{4e2d}");
        let screen = s.parser.screen();
        assert!(screen.row_wrapped(0));
        assert_eq!(
            screen.cell(1, 0).map(vt100::Cell::contents),
            Some("\u{4e2d}")
        );
        assert_replays(&s);
    }

    #[test]
    fn lines_cover_history_and_screen() {
        let mut s = Screen::new(20, 3, 100);
        for i in 0..4 {
            feed(&mut s, &format!("\x1b[31mline{i}\x1b[m  \r\n"));
        }
        // 2 history lines, then line2, line3 and an empty row.
        let lines = |a: Option<i64>, b: Option<i64>| s.lines(a, b, false);
        let all = ["line0", "line1", "line2", "line3", ""]
            .map(String::from)
            .to_vec();
        assert_eq!(lines(None, None), all);
        assert_eq!(lines(Some(1), Some(2)), ["line1", "line2"]);
        assert_eq!(lines(Some(-3), Some(-2)), ["line2", "line3"]);
        assert_eq!(lines(Some(-99), Some(99)), all);
        assert!(lines(Some(3), Some(1)).is_empty());
        assert_eq!(s.total_lines(), 5);
        assert_eq!(s.lines(Some(0), Some(0), true), ["\x1b[31mline0\x1b[m"]);
        assert_eq!(Screen::new(20, 3, 0).total_lines(), 3);
    }
}
