use std::io::Write;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use paseo_core::client::{Client, ClientEvent};
use serde_json::json;
use tokio::io::AsyncReadExt;

pub const DETACH_KEY: u8 = 0x1d;

#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Detached,
    Closed(String),
}

#[derive(Default)]
struct InputDecoder {
    pending: Vec<u8>,
}

impl InputDecoder {
    fn feed(&mut self, bytes: &[u8]) -> (String, bool) {
        let (bytes, detach) = match bytes.iter().position(|b| *b == DETACH_KEY) {
            Some(i) => (&bytes[..i], true),
            None => (bytes, false),
        };
        self.pending.extend_from_slice(bytes);
        let mut out = String::new();
        loop {
            match std::str::from_utf8(&self.pending) {
                Ok(s) => {
                    out.push_str(s);
                    self.pending.clear();
                    break;
                }
                Err(e) => {
                    let good = e.valid_up_to();
                    out.push_str(&String::from_utf8_lossy(&self.pending[..good]));
                    match e.error_len() {
                        None if !detach => {
                            self.pending.drain(..good);
                            break;
                        }
                        None => {
                            out.push(char::REPLACEMENT_CHARACTER);
                            self.pending.clear();
                            break;
                        }
                        Some(n) => {
                            out.push(char::REPLACEMENT_CHARACTER);
                            self.pending.drain(..good + n);
                        }
                    }
                }
            }
        }
        (out, detach)
    }
}

const CPR_QUERY: &[u8] = b"\x1b[6n";

fn count_cpr_queries(out: &[u8]) -> usize {
    out.windows(CPR_QUERY.len())
        .filter(|w| *w == CPR_QUERY)
        .count()
}

fn strip_replies(input: &[u8], cpr_pending: &AtomicUsize) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        let len = match &input[i..] {
            [0x1b, b'[', rest @ ..] => csi_reply_len(rest, cpr_pending),
            [0x1b, b']', b'1', b'0'..=b'2', b';', rest @ ..] => osc_len(rest),
            _ => None,
        };
        match len {
            Some(n) => i += n,
            None => {
                out.push(input[i]);
                i += 1;
            }
        }
    }
    out
}

fn csi_reply_len(rest: &[u8], cpr_pending: &AtomicUsize) -> Option<usize> {
    let prefix = rest.first().copied().filter(|b| matches!(b, b'?' | b'>'));
    let start = usize::from(prefix.is_some());
    let params_len = rest[start..]
        .iter()
        .take_while(|b| b.is_ascii_digit() || **b == b';')
        .count();
    let params = &rest[start..start + params_len];
    let fin = *rest.get(start + params_len)?;
    let reply = match (prefix, fin) {
        (Some(b'?'), b'c' | b'R' | b'u') | (Some(b'>'), b'c') => true,
        (None, b'n') => params == b"0",
        (None, b'R') => {
            params.contains(&b';')
                && cpr_pending
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok()
        }
        _ => false,
    };
    reply.then_some(2 + start + params_len + 1)
}

fn osc_len(rest: &[u8]) -> Option<usize> {
    let head = 5;
    for (i, b) in rest.iter().enumerate() {
        match b {
            0x07 => return Some(head + i + 1),
            0x1b => return (rest.get(i + 1) == Some(&b'\\')).then_some(head + i + 2),
            _ => {}
        }
    }
    None
}

pub const RESET_LOCAL: &[u8] = b"\x1b[?1049l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?2004l\x1b[?1l\x1b>\x1b[?25h\x1b[<999u\x1b[m";

struct ResetLocal;

impl Drop for ResetLocal {
    fn drop(&mut self) {
        let _ = write_out(RESET_LOCAL);
    }
}

#[cfg(unix)]
struct RawMode(rustix::termios::Termios);

#[cfg(unix)]
impl RawMode {
    fn enter() -> Option<Self> {
        use rustix::termios::{OptionalActions, tcgetattr, tcsetattr};
        let stdin = rustix::stdio::stdin();
        let saved = tcgetattr(stdin).ok()?;
        let mut raw = saved.clone();
        raw.make_raw();
        tcsetattr(stdin, OptionalActions::Now, &raw).ok()?;
        Some(Self(saved))
    }
}

#[cfg(unix)]
impl Drop for RawMode {
    fn drop(&mut self) {
        use rustix::termios::{OptionalActions, tcsetattr};
        let _ = tcsetattr(rustix::stdio::stdin(), OptionalActions::Now, &self.0);
    }
}

#[cfg(unix)]
fn local_size() -> Option<(u16, u16)> {
    let ws = rustix::termios::tcgetwinsize(rustix::stdio::stdout()).ok()?;
    (ws.ws_col > 0 && ws.ws_row > 0).then_some((ws.ws_col, ws.ws_row))
}

#[cfg(not(unix))]
fn local_size() -> Option<(u16, u16)> {
    None
}

fn resize_params(id: &str, pane: &str, cols: u16, rows: u16) -> serde_json::Value {
    json!({ "id": id, "cols": cols, "rows": rows, "client": pane })
}

async fn resize(client: &Client, host: &Option<String>, id: &str, pane: &str) {
    if let Some((cols, rows)) = local_size() {
        let _ = client
            .call(
                "terminal.resize",
                resize_params(id, pane, cols, rows),
                host.clone(),
            )
            .await;
    }
}

pub fn write_out(bytes: &[u8]) -> std::io::Result<()> {
    let mut o = std::io::stdout().lock();
    o.write_all(bytes)?;
    o.flush()
}

pub async fn attach(client: &Client, host: Option<String>, id: &str) -> anyhow::Result<End> {
    use std::io::IsTerminal;
    let mut sub = client
        .subscribe("terminal.output", json!({ "id": id }), None, host.clone())
        .await?;
    let tty = std::io::stdin().is_terminal();
    let _reset = std::io::stdout().is_terminal().then_some(ResetLocal);
    let pane = paseo_core::ids::new_id("attach");
    if tty {
        eprint!("[attached to {id}; detach with Ctrl-]]\r\n");
        resize(client, &host, id, &pane).await;
    }
    #[cfg(unix)]
    let _raw = if tty { RawMode::enter() } else { None };
    if let Some(replay) = sub
        .first
        .snapshot
        .as_ref()
        .and_then(|s| s["replay"].as_str())
    {
        write_out(b"\x1b[H\x1b[2J")?;
        write_out(replay.as_bytes())?;
    }

    let (in_tx, mut in_rx) = tokio::sync::mpsc::channel::<Option<String>>(64);
    let cpr_pending = Arc::new(AtomicUsize::new(0));
    let cpr_in = cpr_pending.clone();
    tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        let mut dec = InputDecoder::default();
        let mut buf = [0u8; 4096];
        loop {
            let n = match stdin.read(&mut buf).await {
                Ok(0) | Err(_) => 0,
                Ok(n) => n,
            };
            if n == 0 {
                let _ = in_tx.send(None).await;
                return;
            }
            let (text, detach) = if tty {
                dec.feed(&strip_replies(&buf[..n], &cpr_in))
            } else {
                dec.feed(&buf[..n])
            };
            if !text.is_empty() && in_tx.send(Some(text)).await.is_err() {
                return;
            }
            if detach {
                let _ = in_tx.send(None).await;
                return;
            }
        }
    });

    #[cfg(unix)]
    let mut winch = if tty {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change()).ok()
    } else {
        None
    };
    #[cfg(unix)]
    let winch_recv = async |w: &mut Option<tokio::signal::unix::Signal>| match w {
        Some(s) => s.recv().await,
        None => std::future::pending().await,
    };
    #[cfg(not(unix))]
    let mut winch: Option<()> = None;
    #[cfg(not(unix))]
    let winch_recv = async |_: &mut Option<()>| std::future::pending::<Option<()>>().await;

    let end = loop {
        tokio::select! {
            ev = sub.events.recv() => match ev {
                Some(ClientEvent::Bytes(b)) => {
                    if tty {
                        cpr_pending.fetch_add(count_cpr_queries(&b), Ordering::SeqCst);
                    }
                    write_out(&b)?
                }
                Some(ClientEvent::Msg(m)) => {
                    if let Some(e) = &m.closed {
                        break End::Closed(format!("terminal closed: {}: {}", e.code, e.message));
                    }
                    if m.resync == Some(true) {
                        break End::Closed("fell behind the terminal's output; attach again".into());
                    }
                }
                None => break End::Closed("connection to the daemon closed".into()),
            },
            input = in_rx.recv() => match input {
                Some(Some(data)) => {
                    let r = client
                        .call("terminal.input", json!({ "id": id, "data": data }), host.clone())
                        .await;
                    if let Err(e) = r {
                        break End::Closed(format!("terminal.input failed: {}: {}", e.code, e.message));
                    }
                }
                Some(None) | None => break End::Detached,
            },
            _ = winch_recv(&mut winch) => resize(client, &host, id, &pane).await,
        }
    };
    let _ = client.unsubscribe(sub.id).await;
    Ok(end)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decoder_holds_split_utf8_and_stops_at_detach() {
        let mut d = InputDecoder::default();
        let e = "é".as_bytes();
        assert_eq!(d.feed(&[b'a', e[0]]), ("a".to_string(), false));
        assert_eq!(d.feed(&[e[1], b'\r']), ("é\r".to_string(), false));
        assert_eq!(d.feed(b"ls\x1dignored"), ("ls".to_string(), true));
        let mut d = InputDecoder::default();
        assert_eq!(d.feed(&[0xff, b'x']), ("\u{fffd}x".to_string(), false));
        assert_eq!(d.feed(&[e[0], DETACH_KEY]), ("\u{fffd}".to_string(), true));
        assert_eq!(d.feed(&[DETACH_KEY]), (String::new(), true));
    }

    #[test]
    fn local_terminal_answers_are_dropped() {
        let cpr = AtomicUsize::new(0);
        let strip =
            |s: &str| String::from_utf8_lossy(&strip_replies(s.as_bytes(), &cpr)).into_owned();
        assert_eq!(
            strip("a\x1b[?62;4;22cb\x1b[>0;276;0c\x1b[0n\x1b[?2;3R\x1b[?0u"),
            "ab"
        );
        assert_eq!(
            strip("\x1b]11;rgb:0b0b/0b0b/0b0b\x07x\x1b]10;rgb:e6e6/e6e6/e6e6\x1b\\"),
            "x"
        );
        let keys = "\x1b\x1b[A\x1b[97;5u\x1b[1;2R\x1b[1n\x1b]11;?";
        assert_eq!(strip(keys), keys);
        cpr.store(count_cpr_queries(b"\x1b[6n..\x1b[6n"), Ordering::SeqCst);
        assert_eq!(strip("\x1b[2;3R\x1b[1;1R\x1b[1;2R"), "\x1b[1;2R");
    }

    #[test]
    fn reset_undoes_what_a_program_may_leave_on() {
        let reset = String::from_utf8_lossy(RESET_LOCAL);
        for mode in ["1049", "1000", "1002", "1003", "1006", "2004", "1"] {
            assert!(reset.contains(&format!("\x1b[?{mode}l")), "{mode}");
        }
        assert!(reset.contains("\x1b>") && reset.contains("\x1b[?25h"));
        assert!(reset.contains("\x1b[<999u") && reset.ends_with("\x1b[m"));
    }

    #[test]
    fn resize_sends_the_attach_client_id() {
        let p = resize_params("trm_1", "attach_ab", 80, 24);
        assert_eq!(
            p,
            json!({ "id": "trm_1", "cols": 80, "rows": 24, "client": "attach_ab" })
        );
    }
}
