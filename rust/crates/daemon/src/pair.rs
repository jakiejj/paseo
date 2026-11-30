//! `paseo pair`: a client token plus the app's direct-connection link.
//!
//! The QR code holds the raw URI `tcp://<host>:<port>?password=<token>`, the
//! grammar of `parseConnectionUri` in `packages/protocol/src/daemon-endpoints.ts`.
//! The printed link is that URI in a `#connect=` fragment of the app's web
//! address, which the app's `parseDirectConnectionLink` also accepts. The
//! daemon serves plain `ws://`, so the URI never carries `ssl=true`.

/// Where the printed link opens the app; the TypeScript daemon's default.
pub const APP_BASE_URL: &str = "https://app.paseo.sh";

/// Is `host` (no port) loopback or unspecified, i.e. useless from a phone?
pub fn is_local_only(host: &str) -> bool {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    if h.eq_ignore_ascii_case("localhost") || h.ends_with(".localhost") {
        return true;
    }
    h.parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback() || ip.is_unspecified())
}

/// Split `host:port` or `[v6]:port`. The host keeps its brackets.
pub fn split_address(address: &str) -> anyhow::Result<(String, u16)> {
    let a = address.trim();
    let (host, port) = a
        .rsplit_once(':')
        .ok_or_else(|| anyhow::anyhow!("address {a:?} needs a port (host:port)"))?;
    let port: u16 = port
        .parse()
        .ok()
        .filter(|p| *p > 0)
        .ok_or_else(|| anyhow::anyhow!("address {a:?} has a bad port"))?;
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']'));
    let ok = match bare {
        Some(v6) => v6.parse::<std::net::Ipv6Addr>().is_ok(),
        None => {
            !host.is_empty()
                && !host.contains(':')
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        }
    };
    if !ok {
        anyhow::bail!("address {a:?} has a bad host");
    }
    Ok((host.to_string(), port))
}

/// Percent-encode everything but RFC 3986 unreserved characters.
fn encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The direct-connection URI for `address` with `token` as its password; the
/// QR code's content. IPv6 hosts keep their brackets.
pub fn uri(address: &str, token: &str) -> anyhow::Result<String> {
    let (host, port) = split_address(address)?;
    Ok(format!("tcp://{host}:{port}?password={}", encode(token)))
}

/// `uri` as a link that opens the app: `<APP_BASE_URL>/#connect=<uri, encoded>`.
pub fn app_link(uri: &str) -> String {
    format!("{APP_BASE_URL}/#connect={}", encode(uri))
}

/// `text` as a QR code drawn with Unicode half blocks, two modules per line.
pub fn qr(text: &str) -> anyhow::Result<String> {
    use qrcode::render::unicode::Dense1x2;
    let code = qrcode::QrCode::new(text.as_bytes())?;
    Ok(code
        .render::<Dense1x2>()
        .dark_color(Dense1x2::Light)
        .light_color(Dense1x2::Dark)
        .quiet_zone(true)
        .build())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `decodeURIComponent`.
    fn decode(s: &str) -> Option<String> {
        let mut bytes = Vec::new();
        let mut it = s.bytes();
        while let Some(b) = it.next() {
            if b == b'%' {
                let hex = [it.next()?, it.next()?];
                bytes.push(u8::from_str_radix(std::str::from_utf8(&hex).ok()?, 16).ok()?);
            } else {
                bytes.push(b);
            }
        }
        String::from_utf8(bytes).ok()
    }

    /// The rules of the app's `parseDirectConnectionLink`: an optional
    /// `#connect=` fragment holding the encoded URI, then `parseConnectionUri`:
    /// scheme `tcp:`, a host, an explicit port, no userinfo, `password` from
    /// the query, `ssl` unset.
    fn parse_like_the_app(link: &str) -> Option<(String, u16, String, bool)> {
        let uri = match link.split_once("#connect=") {
            Some((_, enc)) => decode(enc)?,
            None => link.to_string(),
        };
        let rest = uri.strip_prefix("tcp://")?;
        let (authority, query) = rest.split_once('?').unwrap_or((rest, ""));
        if authority.contains('@') || authority.contains('/') {
            return None;
        }
        let (host, port) = split_address(authority).ok()?;
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_string();
        let mut password = None;
        let mut ssl = false;
        for kv in query.split('&') {
            let (k, v) = kv.split_once('=')?;
            let v = decode(v)?;
            match k {
                "password" => password = Some(v),
                "ssl" => ssl = v == "true",
                _ => {}
            }
        }
        Some((host, port, password?, ssl))
    }

    #[test]
    fn uri_and_link_parse_as_the_app_expects() -> anyhow::Result<()> {
        let token = "psk_AbC-123_xyz";
        let u = uri("workstation.tail1234.ts.net:7767", token)?;
        assert_eq!(
            u,
            "tcp://workstation.tail1234.ts.net:7767?password=psk_AbC-123_xyz"
        );
        let want = Some((
            "workstation.tail1234.ts.net".into(),
            7767,
            token.into(),
            false,
        ));
        assert_eq!(parse_like_the_app(&u), want);
        let l = app_link(&u);
        assert_eq!(
            l,
            "https://app.paseo.sh/#connect=tcp%3A%2F%2Fworkstation.tail1234.ts.net%3A7767%3Fpassword%3Dpsk_AbC-123_xyz"
        );
        assert_eq!(parse_like_the_app(&l), want);

        let u = uri("[fd00::1]:9000", "a b&c")?;
        assert_eq!(u, "tcp://[fd00::1]:9000?password=a%20b%26c");
        let want = Some(("fd00::1".into(), 9000, "a b&c".into(), false));
        assert_eq!(parse_like_the_app(&u), want);
        let l = app_link(&u);
        assert_eq!(
            l,
            "https://app.paseo.sh/#connect=tcp%3A%2F%2F%5Bfd00%3A%3A1%5D%3A9000%3Fpassword%3Da%2520b%2526c"
        );
        assert_eq!(parse_like_the_app(&l), want);

        assert!(uri("no-port", token).is_err());
        assert!(uri("host:0", token).is_err());
        assert!(uri("user@host:1", token).is_err());
        assert!(uri("[nope]:1", token).is_err());
        Ok(())
    }

    #[test]
    fn local_only_hosts() {
        for h in [
            "127.0.0.1",
            "localhost",
            "[::1]",
            "0.0.0.0",
            "[::]",
            "a.localhost",
        ] {
            assert!(is_local_only(h), "{h}");
        }
        for h in ["192.168.1.5", "box.tail.ts.net", "[fd00::1]"] {
            assert!(!is_local_only(h), "{h}");
        }
    }

    #[test]
    fn qr_renders() -> anyhow::Result<()> {
        let q = qr("tcp://h:1?password=psk_x")?;
        assert!(q.lines().count() > 10);
        assert!(q.contains('█') || q.contains('▀') || q.contains('▄'));
        Ok(())
    }
}
