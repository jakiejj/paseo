//! Connected clients as the Devices view shows them: who is connected, from where, and with
//! which identity. Client-claimed strings are display text only, so they are cleaned here.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use paseo_protocol::Hello;
use schemars::JsonSchema;
use serde::Serialize;
use tokio_util::sync::CancellationToken;

use crate::Permission;
use crate::access::session_scope::{LiveScope, SessionScope};
use crate::registry::{Empty, MethodOpts, Registry};
use crate::{ApiError, ApiResult};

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

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// One connected client, as `daemon.clients.list` lists it. Display strings are cleaned.
#[derive(Debug, Clone, Serialize, JsonSchema, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ClientSession {
    /// This connection, for the life of the daemon.
    pub session_id: String,
    /// The principal the connection authenticated as (its token name).
    pub principal_id: String,
    /// The account the connection acts for; absent for agents and peers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// The token the connection authenticated with (`access.credential.revoke` takes it);
    /// absent on the local socket.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credential_id: Option<String>,
    /// `client:<principal>:<client id>` when the client sent an id.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub device_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    /// When the connection completed its hello, unix milliseconds.
    pub connected_at_ms: i64,
    /// `local` for the local socket, `direct` for a network connection.
    pub transport: String,
    /// The address the daemon observed the client from; absent on the local socket.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_ip: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ip_source: Option<String>,
}

#[derive(Debug, Clone)]
struct Live {
    session: ClientSession,
    /// Fires when `access.session.evict` closes this connection.
    evict: CancellationToken,
    scope: LiveScope,
}

/// Who a connection authenticated as, for [`ClientRegistry::register_as`].
#[derive(Debug, Clone, Copy, Default)]
pub struct Identity<'a> {
    /// The token name.
    pub principal: &'a str,
    pub account_id: Option<&'a str>,
    /// The token id.
    pub credential_id: Option<&'a str>,
}

/// The connections open now, by session id. A connection is registered once its hello is in and
/// leaves when its [`ConnectionGuard`] drops.
pub struct ClientRegistry {
    next: AtomicU64,
    live: Mutex<BTreeMap<u64, Live>>,
    /// One message per change to the list, numbered; `daemon.clients` subscribers read these.
    changes: tokio::sync::broadcast::Sender<u64>,
    changed: AtomicU64,
}

impl Default for ClientRegistry {
    fn default() -> Self {
        Self {
            next: AtomicU64::new(0),
            live: Mutex::new(BTreeMap::new()),
            changes: tokio::sync::broadcast::channel(64).0,
            changed: AtomicU64::new(0),
        }
    }
}

/// Keeps one connection listed; dropping it removes the connection.
pub struct ConnectionGuard {
    registry: Arc<ClientRegistry>,
    id: u64,
    evict: CancellationToken,
    pub(crate) scope: LiveScope,
}

impl ConnectionGuard {
    /// Cancelled when the connection is evicted; the server then closes it with 4401.
    pub fn evicted(&self) -> CancellationToken {
        self.evict.clone()
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        if let Ok(mut live) = self.registry.live.lock() {
            live.remove(&self.id);
        }
        self.registry.announce();
    }
}

impl ClientRegistry {
    /// List a connection that completed its hello. `peer` is the address the socket reports.
    /// A session id for a connection about to say hello; the welcome names it.
    pub fn allocate(&self) -> u64 {
        self.next.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// List a connection that completed its hello. `peer` is the address the socket reports.
    pub fn register(
        self: &Arc<Self>,
        principal: &str,
        hello: &Hello,
        peer: &str,
    ) -> ConnectionGuard {
        let identity = Identity {
            principal,
            ..Default::default()
        };
        self.register_as(self.allocate(), identity, hello, peer)
    }

    /// List a connection under the id it was allocated (see [`Self::allocate`]).
    pub fn register_as(
        self: &Arc<Self>,
        id: u64,
        identity: Identity<'_>,
        hello: &Hello,
        peer: &str,
    ) -> ConnectionGuard {
        let principal = identity.principal;
        let info = hello.client_info.clone().unwrap_or_default();
        let clean = |v: Option<&str>| v.map(sanitize_display).filter(|s| !s.is_empty());
        let local = peer == "local socket";
        let session = ClientSession {
            session_id: id.to_string(),
            principal_id: principal.to_string(),
            account_id: identity.account_id.map(String::from),
            credential_id: identity.credential_id.map(String::from),
            device_key: hello
                .client_id
                .as_deref()
                .map(|cid| format!("client:{principal}:{cid}")),
            name: clean(info.name.as_deref()).or_else(|| clean(hello.client.as_deref())),
            client_type: clean(hello.client_type.as_deref()),
            app_kind: clean(info.app_kind.as_deref()),
            platform: clean(info.platform.as_deref()),
            os_name: clean(info.os_name.as_deref()),
            os_version: clean(info.os_version.as_deref()),
            device_model: clean(info.device_model.as_deref()),
            browser_name: clean(info.browser_name.as_deref()),
            app_version: clean(hello.app_version.as_deref()),
            connected_at_ms: now_ms(),
            transport: if local { "local" } else { "direct" }.into(),
            remote_ip: if local { None } else { observed_ip(peer) },
            ip_source: (!local && observed_ip(peer).is_some()).then(|| "direct".into()),
        };
        let evict = CancellationToken::new();
        let scope = tokio::sync::watch::channel(None).0;
        if let Ok(mut live) = self.live.lock() {
            live.insert(
                id,
                Live {
                    session,
                    evict: evict.clone(),
                    scope: scope.clone(),
                },
            );
        }
        self.announce();
        ConnectionGuard {
            registry: self.clone(),
            id,
            evict,
            scope,
        }
    }

    /// Check and replace under one lock so racing managers cannot widen a scope.
    pub(crate) fn set_scope(
        &self,
        id: &str,
        next: Option<SessionScope>,
        authorize: impl FnOnce(&ClientSession) -> ApiResult<()>,
    ) -> ApiResult<bool> {
        let live = crate::lock(&self.live);
        let Some(target) = live.values().find(|l| l.session.session_id == id) else {
            return Ok(false);
        };
        authorize(&target.session)?;
        let old = target.scope.borrow().clone();
        let next = next.filter(|s| s != &SessionScope::default());
        if let Some(old) = old.as_ref()
            && !next.as_ref().is_some_and(|s| s.narrows(old))
        {
            return Err(ApiError::forbidden("Cannot widen a session scope"));
        }
        if old.as_deref() != next.as_ref() {
            target.scope.send_replace(next.map(Arc::new));
        }
        Ok(true)
    }

    /// Close every connection `select` picks with 4401 (`access.session.evict`). Nothing is
    /// revoked, so the device can connect again. Returns how many were evicted.
    pub fn evict(&self, select: impl Fn(&ClientSession) -> bool) -> usize {
        let Ok(live) = self.live.lock() else {
            return 0;
        };
        let mut evicted = 0;
        for l in live.values() {
            if select(&l.session) && !l.evict.is_cancelled() {
                l.evict.cancel();
                evicted += 1;
            }
        }
        evicted
    }

    /// Tell live subscribers the list changed.
    fn announce(&self) {
        let seq = self.changed.fetch_add(1, Ordering::SeqCst) + 1;
        let _ = self.changes.send(seq);
    }

    /// The connections open now, oldest first.
    pub fn list(&self) -> Vec<ClientSession> {
        self.live
            .lock()
            .map(|live| live.values().map(|l| l.session.clone()).collect())
            .unwrap_or_default()
    }
}

#[derive(Serialize, JsonSchema)]
pub struct ClientsList {
    pub sessions: Vec<ClientSession>,
}

/// `daemon.clients`: the connections, live. Each subscriber gets the list, then the whole list
/// again after every change, so a reader never has to merge deltas.
pub fn register_topic(reg: &mut Registry) {
    reg.topic::<Empty, _, _>(
        "daemon.clients",
        MethodOpts::client("Connected clients, live: the list, then the list after each change")
            .permission(Permission::AccessManage),
        |req| async move {
            let registry = req
                .ctx
                .services
                .get::<ClientRegistry>()
                .ok_or_else(|| ApiError::unavailable("no client registry on this daemon"))?;
            let rx = registry.changes.subscribe();
            let snapshot = serde_json::to_value(ClientsList {
                sessions: registry.list(),
            })
            .map_err(|e| ApiError::internal(e.to_string()))?;
            let watcher = registry.clone();
            let events = crate::changes::broadcast_events(rx, move |seq: u64| {
                let sessions = watcher.list();
                Some(crate::registry::SubEvent::Delta {
                    seq,
                    delta: serde_json::json!({ "sessions": sessions }),
                })
            });
            Ok(crate::registry::Subscription {
                snapshot: Some(snapshot),
                seq: 0,
                binary: false,
                watch: None,
                events,
            })
        },
    );
}

/// `daemon.clients.list`: the connections the Devices view shows.
pub fn register_list(reg: &mut Registry) {
    register_topic(reg);
    reg.method(
        "daemon.clients.list",
        MethodOpts::client(
            "Connected clients: identity, device, and the address each connected from",
        )
        .permission(Permission::AccessManage),
        |req, _: Empty| async move {
            let sessions = req
                .ctx
                .services
                .get::<ClientRegistry>()
                .map(|r| r.list())
                .unwrap_or_default();
            ApiResult::<ClientsList>::Ok(ClientsList { sessions })
        },
    );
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

#[cfg(test)]
mod registry_tests {
    use super::*;
    use paseo_protocol::ClientInfo;

    fn hello(client_id: &str, name: &str) -> Hello {
        Hello {
            protocol: 1,
            client_id: Some(client_id.into()),
            client_type: Some("mobile".into()),
            app_version: Some("0.19.0\n".into()),
            client_info: Some(ClientInfo {
                name: Some(name.into()),
                app_kind: Some("mobile".into()),
                platform: Some("ios".into()),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_connection_lists_with_its_identity_cleaned_and_its_address_normalized() {
        let reg = Arc::new(ClientRegistry::default());
        let _phone = reg.register(
            "owner",
            &hello("cid_phone", "Mo\u{7}'s iPhone"),
            "[::ffff:100.84.12.9]:6767",
        );
        let sessions = reg.list();
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.principal_id, "owner");
        assert_eq!(s.device_key.as_deref(), Some("client:owner:cid_phone"));
        assert_eq!(s.name.as_deref(), Some("Mo's iPhone"));
        assert_eq!(s.app_version.as_deref(), Some("0.19.0"));
        assert_eq!(s.transport, "direct");
        assert_eq!(s.remote_ip.as_deref(), Some("100.84.12.9"));
        assert_eq!(s.ip_source.as_deref(), Some("direct"));
    }

    #[test]
    fn the_local_socket_has_no_address_and_a_dropped_connection_leaves() {
        let reg = Arc::new(ClientRegistry::default());
        let local = reg.register("owner", &hello("cid_cli", "cli"), "local socket");
        assert_eq!(reg.list()[0].transport, "local");
        assert_eq!(reg.list()[0].remote_ip, None);
        drop(local);
        assert!(reg.list().is_empty());
    }
}
