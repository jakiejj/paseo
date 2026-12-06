//! Connected clients as the Devices view shows them: who is connected, from where, and with
//! which identity. Client-claimed strings are display text only, so they are cleaned here.

use std::net::IpAddr;

/// Cleans a client-claimed display string: control characters and bidi overrides are dropped,
/// line and tab breaks become spaces, runs of spaces collapse, and the ends are trimmed.
pub fn sanitize_display(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '\t' | '\n' | '\r' => out.push(' '),
            '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{061C}' => {}
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.split(' ')
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The address a client was observed from, as text. IPv4-mapped IPv6 (`::ffff:a.b.c.d`) reads
/// as the IPv4 address it carries. `None` when the peer address is not an IP address.
pub fn observed_ip(peer: &str) -> Option<String> {
    let host = match peer.rsplit_once(':') {
        Some((host, port)) if port.parse::<u16>().is_ok() => {
            host.trim_start_matches('[').trim_end_matches(']')
        }
        _ => peer,
    };
    let ip: IpAddr = host.parse().ok()?;
    let ip = match ip {
        IpAddr::V6(v6) => v6
            .to_ipv4_mapped()
            .map(IpAddr::V4)
            .unwrap_or(IpAddr::V6(v6)),
        v4 => v4,
    };
    Some(ip.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_strings_drop_control_and_bidi_characters() {
        assert_eq!(
            sanitize_display("  Evil\u{202E}\u{7}\n\tDevice\u{2066}Name\u{200F}  "),
            "Evil DeviceName"
        );
        assert_eq!(sanitize_display("macOS\u{1B}[31m"), "macOS[31m");
        assert_eq!(sanitize_display("15.3\u{202A}.1"), "15.3.1");
        assert_eq!(sanitize_display("MacBook\t\tPro"), "MacBook Pro");
        assert_eq!(sanitize_display("Chrome\u{7F}"), "Chrome");
    }

    #[test]
    fn observed_addresses_are_normalized() {
        assert_eq!(observed_ip("127.0.0.1:57696").as_deref(), Some("127.0.0.1"));
        assert_eq!(
            observed_ip("[::ffff:100.84.12.9]:6767").as_deref(),
            Some("100.84.12.9")
        );
        assert_eq!(
            observed_ip("[2001:db8::42]:6767").as_deref(),
            Some("2001:db8::42")
        );
        assert_eq!(observed_ip("local socket"), None);
    }
}
