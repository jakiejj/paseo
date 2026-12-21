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
        None => valid_host(host),
    };
    if !ok {
        anyhow::bail!("address {a:?} has a bad host");
    }
    Ok((host.to_string(), port))
}

/// A DNS-style host name or IPv4 literal: no brackets, no port, no userinfo.
fn valid_host(host: &str) -> bool {
    !host.is_empty()
        && !host.contains(':')
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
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

/// The direct-connection URI for `address` carrying invitation `invite`
/// (`?invite=`, as the TS daemon's direct invite link). The app redeems it on
/// first connect and saves the token it chose in its place.
pub fn invite_uri(address: &str, invite: &str) -> anyhow::Result<String> {
    let (host, port) = split_address(address)?;
    Ok(format!("tcp://{host}:{port}?invite={}", encode(invite)))
}

/// An invited direct link, raw (`tcp://host:port?invite=…`) or in the app's
/// `#connect=` fragment: `(host:port, invitation)`. `ssl=true` is refused,
/// since the daemon serves plain `ws://`.
pub fn parse_invite_link(link: &str) -> anyhow::Result<(String, String)> {
    let link = link.trim();
    let uri = match link.split_once("#connect=") {
        Some((_, enc)) => decode(enc).ok_or_else(|| anyhow::anyhow!("bad #connect= encoding"))?,
        None => link.to_string(),
    };
    let rest = uri
        .strip_prefix("tcp://")
        .ok_or_else(|| anyhow::anyhow!("expected a tcp:// link from `paseo pair --invite`"))?;
    let (authority, query) = rest.split_once('?').unwrap_or((rest, ""));
    if authority.contains('@') || authority.contains('/') {
        anyhow::bail!("the link's address {authority:?} is not host:port");
    }
    let (host, port) = split_address(authority)?;
    let mut invite = None;
    for kv in query.split('&').filter(|kv| !kv.is_empty()) {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        let v = decode(v).ok_or_else(|| anyhow::anyhow!("bad encoding in {k}"))?;
        match k {
            "invite" => invite = Some(v),
            "ssl" if v == "true" => anyhow::bail!("TLS links are not supported"),
            _ => {}
        }
    }
    let invite = invite.filter(|i| !i.is_empty()).ok_or_else(|| {
        anyhow::anyhow!("the link has no invite= (use a link from `paseo pair --invite`)")
    })?;
    Ok((format!("{host}:{port}"), invite))
}

/// `uri` as a link that opens the app: `<APP_BASE_URL>/#connect=<uri, encoded>`.
pub fn app_link(uri: &str) -> String {
    format!("{APP_BASE_URL}/#connect={}", encode(uri))
}

/// The `paseo-et` pairing payload, version 1. The QR holds this URI and the
/// printed link is the same string, so either opens the app's Add host ET
/// flow. `address` is an `et://user@host[:port]` address for the phone to dial;
/// `host_key` is the server's SSH Ed25519 host public key, `ssh-ed25519 <base64>`,
/// which the phone pins without asking. The payload holds no secret.
///
/// `paseo-et://pair?v=1&address=<encoded et://...>&host_key=<encoded line>`
pub const ET_PREFIX: &str = "paseo-et://pair?";
pub const ET_VERSION: &str = "1";
/// The sshd host key that ET authenticates against (the daemon's own `etserver`
/// is not an SSH server, so it has no key of its own).
pub const SSHD_ED25519_PUB: &str = "/etc/ssh/ssh_host_ed25519_key.pub";

/// A decoded `paseo-et` payload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EtPairing {
    pub address: String,
    pub host_key: String,
}

/// `user@host[:port]` as an `et://` address. The user is required (a phone has
/// no `$USER`), and the host must be a name: a raw IP is rejected because the
/// SSH host key is pinned to the name the phone dials.
pub fn et_address(user: &str, host_port: &str) -> anyhow::Result<String> {
    let valid_user = !user.is_empty()
        && user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'));
    if !valid_user {
        anyhow::bail!("user {user:?} is not a valid login name");
    }
    let (host, port) = match host_port.rsplit_once(':') {
        Some((h, p)) => {
            let ok = p.parse::<u16>().is_ok_and(|p| p > 0);
            if !ok {
                anyhow::bail!("address {host_port:?} has a bad port");
            }
            (h, format!(":{p}"))
        }
        None => (host_port, String::new()),
    };
    if !valid_host(host) || host.parse::<std::net::IpAddr>().is_ok() {
        anyhow::bail!(
            "{host_port}: use the host's public name, not an IP address, so the SSH host key matches"
        );
    }
    Ok(format!("et://{user}@{host}{port}"))
}

/// The SSH Ed25519 host public key from an OpenSSH `.pub` file (`ssh-ed25519
/// <base64> [comment]`), as `ssh-ed25519 <base64>` with the comment dropped.
pub fn read_host_key(path: &std::path::Path) -> anyhow::Result<String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| anyhow::anyhow!("read {}: {e}", path.display()))?;
    host_key_line(&text)
}

/// Validate and normalize one OpenSSH Ed25519 public key line.
pub fn host_key_line(text: &str) -> anyhow::Result<String> {
    use base64::Engine;
    let fields: Vec<&str> = text.split_whitespace().collect();
    let [kind, body, ..] = fields.as_slice() else {
        anyhow::bail!("host key is not an OpenSSH public key line");
    };
    if *kind != "ssh-ed25519" {
        anyhow::bail!("host key is {kind}, not ssh-ed25519");
    }
    let blob = base64::engine::general_purpose::STANDARD
        .decode(body)
        .map_err(|_| anyhow::anyhow!("host key is not valid base64"))?;
    // string "ssh-ed25519" (4 + 11) then string key (4 + 32).
    let mut want = vec![0, 0, 0, 11];
    want.extend_from_slice(b"ssh-ed25519");
    want.extend_from_slice(&[0, 0, 0, 32]);
    if blob.len() != want.len() + 32 || !blob.starts_with(&want) {
        anyhow::bail!("host key blob is not an Ed25519 key");
    }
    Ok(format!("ssh-ed25519 {body}"))
}

/// The `paseo-et` URI for an `et://` address and a host key line.
pub fn et_uri(address: &str, host_key: &str) -> anyhow::Result<String> {
    let host_key = host_key_line(host_key)?;
    Ok(format!(
        "{ET_PREFIX}v={ET_VERSION}&address={}&host_key={}",
        encode(address),
        encode(&host_key)
    ))
}

/// Strictly parse a `paseo-et` URI. Anything but version 1 with exactly the
/// `address` and `host_key` parameters, each once, is rejected.
pub fn parse_et_uri(text: &str) -> anyhow::Result<EtPairing> {
    let query = text
        .trim()
        .strip_prefix(ET_PREFIX)
        .ok_or_else(|| anyhow::anyhow!("not a paseo-et pairing link"))?;
    let (mut version, mut address, mut host_key) = (None, None, None);
    for kv in query.split('&') {
        let (k, v) = kv
            .split_once('=')
            .ok_or_else(|| anyhow::anyhow!("malformed pairing parameter"))?;
        let v = decode(v).ok_or_else(|| anyhow::anyhow!("bad encoding in {k}"))?;
        let slot = match k {
            "v" => &mut version,
            "address" => &mut address,
            "host_key" => &mut host_key,
            other => anyhow::bail!("unknown pairing parameter {other:?}"),
        };
        if slot.replace(v).is_some() {
            anyhow::bail!("pairing parameter {k:?} is repeated");
        }
    }
    if version.as_deref() != Some(ET_VERSION) {
        anyhow::bail!("unsupported paseo-et pairing version");
    }
    let address = address.ok_or_else(|| anyhow::anyhow!("pairing has no address"))?;
    let host_key = host_key.ok_or_else(|| anyhow::anyhow!("pairing has no host key"))?;
    let rest = address
        .strip_prefix("et://")
        .ok_or_else(|| anyhow::anyhow!("pairing address is not an et:// address"))?;
    let (user, hostport) = rest
        .split_once('@')
        .ok_or_else(|| anyhow::anyhow!("pairing address has no user"))?;
    et_address(user, hostport).map_err(|e| anyhow::anyhow!("pairing address: {e}"))?;
    if host_key.split(' ').count() != 2 {
        anyhow::bail!("pairing host key must be `ssh-ed25519 <base64>` with no comment");
    }
    let host_key = host_key_line(&host_key)?;
    Ok(EtPairing {
        address: format!("et://{rest}"),
        host_key,
    })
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

/// `decodeURIComponent`.
pub(crate) fn decode(s: &str) -> Option<String> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn invite_links_round_trip() -> anyhow::Result<()> {
        let u = invite_uri("192.168.1.5:7767", "paseo_inv_ab12")?;
        assert_eq!(u, "tcp://192.168.1.5:7767?invite=paseo_inv_ab12");
        let want = ("192.168.1.5:7767".to_string(), "paseo_inv_ab12".to_string());
        assert_eq!(parse_invite_link(&u)?, want);
        assert_eq!(parse_invite_link(&app_link(&u))?, want);
        let v6 = invite_uri("[fd00::1]:9000", "paseo_inv_x")?;
        assert_eq!(parse_invite_link(&v6)?.0, "[fd00::1]:9000");
        assert!(parse_invite_link("tcp://h:1?password=psk_x").is_err());
        assert!(parse_invite_link("tcp://h:1?invite=").is_err());
        assert!(parse_invite_link("tcp://h:1?invite=a&ssl=true").is_err());
        assert!(parse_invite_link("https://example.com").is_err());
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
    /// A well-formed `ssh-ed25519` public key line for a fixed test key.
    fn ed25519_line(seed: u8) -> String {
        use base64::Engine;
        let mut blob = vec![0, 0, 0, 11];
        blob.extend_from_slice(b"ssh-ed25519");
        blob.extend_from_slice(&[0, 0, 0, 32]);
        blob.extend_from_slice(&[seed; 32]);
        format!(
            "ssh-ed25519 {}",
            base64::engine::general_purpose::STANDARD.encode(blob)
        )
    }

    #[test]
    fn et_payload_round_trips() -> anyhow::Result<()> {
        let addr = et_address("jakie", "bakery.entercontinuum.ai")?;
        assert_eq!(addr, "et://jakie@bakery.entercontinuum.ai");
        let key = ed25519_line(7);
        let u = et_uri(&addr, &format!("{key} root@bakery"))?;
        assert!(u.starts_with("paseo-et://pair?v=1&address="), "{u}");
        assert_eq!(
            parse_et_uri(&u)?,
            EtPairing {
                address: addr,
                host_key: key,
            }
        );
        let with_port = et_address("jakie", "bakery.entercontinuum.ai:2022")?;
        assert_eq!(with_port, "et://jakie@bakery.entercontinuum.ai:2022");
        Ok(())
    }

    #[test]
    fn et_payload_is_strict() -> anyhow::Result<()> {
        let key = ed25519_line(7);
        let ok = format!(
            "paseo-et://pair?v=1&address={}&host_key={}",
            encode("et://jakie@bakery.entercontinuum.ai"),
            encode(&key)
        );
        assert!(parse_et_uri(&ok).is_ok());
        let bad = [
            ok.replace("v=1", "v=2"),
            ok.replace("v=1&", ""),
            ok.replace("&host_key=", "&extra=1&host_key="),
            format!("{ok}&address=x"),
            ok.replace("paseo-et://pair?", "paseo://pair?"),
            ok.split("&host_key=")
                .next()
                .unwrap_or_default()
                .to_string(),
            format!(
                "paseo-et://pair?v=1&address={}",
                encode("et://jakie@bakery.entercontinuum.ai")
            ),
            format!(
                "paseo-et://pair?v=1&address={}&host_key=",
                encode("et://jakie@bakery.entercontinuum.ai")
            ),
            format!(
                "paseo-et://pair?v=1&address={}&host_key={}",
                encode("et://bakery.entercontinuum.ai"),
                encode(&key)
            ),
            format!(
                "paseo-et://pair?v=1&address={}&host_key={}",
                encode("et://jakie@203.0.113.9"),
                encode(&key)
            ),
            format!(
                "paseo-et://pair?v=1&address={}&host_key={}",
                encode("et://jakie@bakery.entercontinuum.ai"),
                encode(&format!("{key} comment"))
            ),
            format!(
                "paseo-et://pair?v=1&address={}&host_key={}",
                encode("et://jakie@bakery.entercontinuum.ai"),
                encode("ssh-rsa AAAAB3NzaC1yc2E=")
            ),
            format!(
                "paseo-et://pair?v=1&address={}&host_key={}",
                encode("et://jakie@bakery.entercontinuum.ai"),
                encode("ssh-ed25519 !!!notbase64")
            ),
            format!(
                "paseo-et://pair?v=1&address={}&host_key={}",
                encode("et://jakie@bakery.entercontinuum.ai"),
                encode("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA==")
            ),
            "https://app.paseo.sh/#connect=x".to_string(),
        ];
        for text in bad {
            assert!(parse_et_uri(&text).is_err(), "accepted {text}");
        }
        assert!(et_address("jakie", "203.0.113.9").is_err());
        assert!(et_address("jakie", "[2001:db8::1]").is_err());
        assert!(et_address("", "bakery.entercontinuum.ai").is_err());
        assert!(et_address("jakie", "bakery:0").is_err());
        Ok(())
    }

    #[test]
    fn host_key_file_drops_its_comment() -> anyhow::Result<()> {
        let key = ed25519_line(3);
        assert_eq!(host_key_line(&format!("{key} root@box\n"))?, key);
        assert!(host_key_line("").is_err());
        Ok(())
    }
}
