//! Join codes and member addresses.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};

/// What `cluster.invite` hands out: base64url of this JSON. `secret` is a
/// one-time invite (not a token), kept hashed on the inviting host, valid for
/// 24h and accepted only by its `POST /cluster/accept`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct JoinCode {
    pub cluster: String,
    pub address: String,
    pub secret: String,
}

impl JoinCode {
    pub fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).unwrap_or_default())
    }

    pub fn decode(code: &str) -> Option<Self> {
        let bytes = URL_SAFE_NO_PAD
            .decode(code.trim().trim_end_matches('='))
            .ok()?;
        serde_json::from_slice(&bytes).ok()
    }
}

/// Normalize a member address to the WebSocket URL a link dials:
/// `host:port`, `ws://host:port` and `ws://host:port/ws` all become the last.
/// The address a host advertises when it cannot be dialed (behind NAT, say):
/// `[cluster] address = "none"` or `--self-address none`. Members then never
/// dial it; it dials them, and they use that connection both ways.
pub const NO_ADDRESS: &str = "none";

/// The address to advertise: `given` (as [`ws_url`], or nothing for
/// [`NO_ADDRESS`]), else `default`.
pub fn advertised(given: Option<&str>, default: Option<String>) -> Option<String> {
    match given.map(str::trim) {
        Some(a) if a.eq_ignore_ascii_case(NO_ADDRESS) => None,
        Some(a) => Some(ws_url(a)),
        None => default,
    }
}

/// Whether `address` names this host's own listener: the same port, on this host. Loopback and
/// wildcard hosts all count as this host. Members recorded at such an address dial themselves.
pub fn is_listen_address(address: &str, listen: &str) -> bool {
    fn split(a: &str) -> Option<(String, u16)> {
        let rest = a.trim().trim_end_matches('/');
        let rest = rest
            .strip_prefix("ws://")
            .or_else(|| rest.strip_prefix("wss://"))
            .unwrap_or(rest);
        let rest = rest.split('/').next()?;
        let (host, port) = rest.rsplit_once(':')?;
        let host = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        Some((host, port.parse().ok()?))
    }
    fn is_this_host(host: &str) -> bool {
        matches!(host, "127.0.0.1" | "localhost" | "::1" | "0.0.0.0" | "::")
    }
    let (Some((a_host, a_port)), Some((l_host, l_port))) = (split(address), split(listen)) else {
        return false;
    };
    a_port == l_port && (a_host == l_host || (is_this_host(&a_host) && is_this_host(&l_host)))
}

pub fn ws_url(address: &str) -> String {
    // `et://` addresses are dialed as they are (see [`crate::et`]).
    if address.starts_with("lan://") {
        return address.to_owned();
    }
    if crate::et::is_et(address) {
        return crate::et::normalize(address);
    }
    let a = address.trim().trim_end_matches('/');
    let base = if a.starts_with("ws://") || a.starts_with("wss://") {
        a.to_string()
    } else {
        format!("ws://{a}")
    };
    if base.ends_with("/ws") {
        base
    } else {
        format!("{base}/ws")
    }
}

/// The inviting member's join endpoint for its WebSocket address:
/// `ws://h:p/ws` becomes `http://h:p/cluster/accept` (`wss` → `https`).
pub fn accept_url(address: &str) -> String {
    http_url(address, crate::api::ACCEPT_PATH)
}

/// A member's `POST /cluster/removed` endpoint, like [`accept_url`].
pub fn removed_url(address: &str) -> String {
    http_url(address, crate::api::REMOVED_PATH)
}

fn http_url(address: &str, path: &str) -> String {
    let ws = ws_url(address);
    let base = ws.strip_suffix("/ws").unwrap_or(&ws);
    let base = match base.split_once("://") {
        Some(("wss", rest)) => format!("https://{rest}"),
        Some((_, rest)) => format!("http://{rest}"),
        None => format!("http://{base}"),
    };
    format!("{base}{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn code_roundtrip() {
        let c = JoinCode {
            cluster: "cls_1".into(),
            address: "ws://h:1/ws".into(),
            secret: "psk_x".into(),
        };
        assert_eq!(JoinCode::decode(&c.encode()), Some(c));
        assert_eq!(JoinCode::decode("not a code"), None);
    }

    #[test]
    fn addresses() {
        assert_eq!(ws_url("127.0.0.1:7767"), "ws://127.0.0.1:7767/ws");
        assert_eq!(ws_url("ws://h:1/"), "ws://h:1/ws");
        assert_eq!(ws_url("wss://h/ws"), "wss://h/ws");
        assert_eq!(accept_url("h:1"), "http://h:1/cluster/accept");
        assert_eq!(accept_url("wss://h/ws"), "https://h/cluster/accept");
        assert_eq!(ws_url("et://u@h:2022/"), "et://u@h");
    }

    #[test]
    fn a_member_address_on_this_hosts_own_listener_is_refused() {
        // bakery's listener is 127.0.0.1:7767: a member recorded there dials bakery itself.
        assert!(is_listen_address(
            "ws://127.0.0.1:7767/ws",
            "127.0.0.1:7767"
        ));
        assert!(is_listen_address(
            "127.0.0.1:7767",
            "ws://127.0.0.1:7767/ws"
        ));
        assert!(is_listen_address("ws://localhost:7767/ws", "0.0.0.0:7767"));
        // Another port on this host is a tunnel, not the listener.
        assert!(!is_listen_address(
            "ws://127.0.0.1:7768/ws",
            "127.0.0.1:7767"
        ));
        // Another host with the same port is a different machine.
        assert!(!is_listen_address(
            "ws://10.0.0.142:7767/ws",
            "127.0.0.1:7767"
        ));
    }
}
