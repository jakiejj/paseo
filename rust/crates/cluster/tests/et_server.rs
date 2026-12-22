//! The embedded ET server against the `et-tunnel` client it serves.
#![cfg(all(feature = "et", unix))]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::thread;
use std::time::{Duration, Instant};

use et_tunnel::{Config, Error, Tunnel};
use paseo_cluster::et_server::{EtServer, Limits};

/// A loopback echo server standing in for the daemon's listener.
fn echo() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind echo");
    let port = listener.local_addr().expect("addr").port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { return };
            thread::spawn(move || {
                let mut buf = [0u8; 4096];
                while let Ok(n) = s.read(&mut buf) {
                    if n == 0 || s.write_all(&buf[..n]).is_err() {
                        return;
                    }
                }
            });
        }
    });
    port
}

fn bind(addr: &str, port: u16) -> EtServer {
    // A just-dropped server's listener closes within its poll interval.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        match EtServer::bind(addr, vec![port], Limits::default()) {
            Ok(s) => return s,
            Err(e) if Instant::now() < deadline => {
                let _ = e;
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => panic!("bind {addr}: {e}"),
        }
    }
}

fn config(server: &EtServer, port: u16) -> Config {
    config_for(server, port, None)
}

fn config_for(server: &EtServer, port: u16, account: Option<&str>) -> Config {
    let c = server
        .create_session_for(account.map(str::to_owned))
        .expect("session");
    let mut key = [0u8; 32];
    key.copy_from_slice(c.passkey.as_bytes());
    Config {
        endpoint: SocketAddr::from(([127, 0, 0, 1], server.port())),
        id: c.id,
        key,
        target: "127.0.0.1".into(),
        port,
        budget: Duration::from_secs(5),
    }
}

fn roundtrip(t: &Tunnel, msg: &[u8]) {
    t.write(msg).expect("write");
    let mut got = Vec::new();
    let mut buf = [0u8; 1024];
    while got.len() < msg.len() {
        let n = t.read(&mut buf).expect("read");
        assert!(n > 0, "unexpected EOF");
        got.extend_from_slice(&buf[..n]);
    }
    assert_eq!(got, msg);
}

#[test]
fn echoes_and_recovers_after_a_path_change() {
    let port = echo();
    let server = bind("127.0.0.1:0", port);
    let t = Tunnel::open(config(&server, port)).expect("open");
    roundtrip(&t, b"hello");
    assert_eq!(server.session_count(), 1);
    // The client drops its transport and resumes the same session.
    t.path_changed();
    roundtrip(&t, b"after recovery");
    let big: Vec<u8> = (0..200_000u32).map(|i| i as u8).collect();
    roundtrip(&t, &big);
    t.path_changed();
    roundtrip(&t, b"again");
    assert_eq!(server.recoveries(), 2);
    drop(t);
    let deadline = Instant::now() + Duration::from_secs(3);
    while server.session_count() > 0 && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(20));
    }
    assert_eq!(server.session_count(), 0, "TerminalClose ends the session");
}

#[test]
fn graceful_shutdown_gives_the_client_eof_at_once() {
    let port = echo();
    let server = bind("127.0.0.1:0", port);
    let t = Tunnel::open(config(&server, port)).expect("open");
    roundtrip(&t, b"x");
    let started = Instant::now();
    server.shutdown(Duration::from_secs(1));
    let mut buf = [0u8; 16];
    assert_eq!(t.read(&mut buf), Ok(0));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(server.create_session().is_err());
}

#[test]
fn ending_an_account_ends_its_sessions_and_credentials() {
    let port = echo();
    let server = bind("127.0.0.1:0", port);
    let theirs = Tunnel::open(config_for(&server, port, Some("acc_op"))).expect("open");
    let other = Tunnel::open(config_for(&server, port, Some("owner"))).expect("open");
    roundtrip(&theirs, b"x");
    roundtrip(&other, b"y");
    let unused = config_for(&server, port, Some("acc_op"));
    assert_eq!(server.end_account("acc_op"), 1);
    let mut buf = [0u8; 16];
    assert_eq!(
        theirs.read(&mut buf),
        Ok(0),
        "the revoked account's stream ends"
    );
    roundtrip(&other, b"still here");
    assert!(
        matches!(Tunnel::open(unused), Err(Error::Auth)),
        "its unused credential is gone"
    );
    // Granted again, it may open a new one.
    let again = Tunnel::open(config_for(&server, port, Some("acc_op"))).expect("open");
    roundtrip(&again, b"z");
}

#[test]
fn a_restarted_server_does_not_know_the_session() {
    let port = echo();
    let server = bind("127.0.0.1:0", port);
    let addr = format!("127.0.0.1:{}", server.port());
    let t = Tunnel::open(config(&server, port)).expect("open");
    roundtrip(&t, b"x");
    // Dropped, not shut down: the process died. A new one takes the port.
    drop(server);
    let _restarted = bind(&addr, port);
    let mut buf = [0u8; 16];
    let r = t.read(&mut buf);
    assert!(
        matches!(r, Err(Error::Auth | Error::SessionLost)),
        "got {r:?}"
    );
}

#[test]
fn a_wrong_key_is_rejected() {
    let port = echo();
    let server = bind("127.0.0.1:0", port);
    let mut c = config(&server, port);
    c.key[0] ^= 1;
    assert!(matches!(Tunnel::open(c), Err(Error::Auth)));
    assert_eq!(server.session_count(), 0);
}

#[test]
fn credentials_are_single_use() {
    let port = echo();
    let server = bind("127.0.0.1:0", port);
    let c = config(&server, port);
    let again = Config {
        endpoint: c.endpoint,
        id: c.id.clone(),
        key: c.key,
        target: c.target.clone(),
        port,
        budget: c.budget,
    };
    let _t = Tunnel::open(c).expect("open");
    // The id is now a live session: a second open is a ReturningClient,
    // which a fresh client refuses.
    assert!(Tunnel::open(again).is_err());
}

#[test]
fn only_this_daemons_listeners_are_reachable() {
    let port = echo();
    let other = echo();
    let server = bind("127.0.0.1:0", port);
    let mut c = config(&server, port);
    c.port = other;
    assert!(matches!(Tunnel::open(c), Err(Error::Refused)));
    let mut c = config(&server, port);
    c.target = "10.0.0.1".into();
    assert!(matches!(Tunnel::open(c), Err(Error::Refused)));
    assert_eq!(server.session_count(), 0);
}
