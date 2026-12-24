//! Pinned TLS for LAN connections. Discovery supplies addresses, never trust.
//! Both paired devices and cluster members speak the same OPEN protocol.
use crate::Cluster;
use anyhow::{Context, Result, bail, ensure};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};
use paseo_core::{Caller, Ctx, client::Client, fsutil};
use paseo_lan::{ACCEPTED, accepted, fingerprint, matches_peer, open_request};
use std::{
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpSocket, TcpStream},
    time::timeout,
};
use tokio_rustls::{
    TlsAcceptor, TlsConnector,
    rustls::{
        self,
        client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
        crypto::ring::default_provider,
        pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime, pem::PemObject},
    },
};

const SERVICE: &str = "_paseo-peer._tcp.local.";
const WAIT: Duration = Duration::from_secs(8);
// Pin the complete leaf before transmitting a bearer token. rustls still
// verifies proof of key possession over the TLS 1.3 handshake.
#[derive(Debug)]
struct Pinned(String);
impl ServerCertVerifier for Pinned {
    fn verify_server_cert(
        &self,
        leaf: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if !matches_peer(leaf, &self.0) {
            return Err(rustls::Error::General("LAN certificate changed".into()));
        }
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.3 required".into()))
    }
    fn verify_tls13_signature(
        &self,
        msg: &[u8],
        cert: &CertificateDer<'_>,
        sig: &rustls::DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            msg,
            cert,
            sig,
            &default_provider().signature_verification_algorithms,
        )
    }
    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

fn local_for(remote: Ipv4Addr) -> Option<Ipv4Addr> {
    if remote.is_loopback() {
        return Some(Ipv4Addr::LOCALHOST);
    }
    if !remote.is_private() {
        return None;
    }
    if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .find_map(|iface| {
            let if_addrs::IfAddr::V4(v) = iface.addr else {
                return None;
            };
            let name = iface.name.to_ascii_lowercase();
            let physical = if cfg!(target_os = "macos") {
                name.starts_with("en")
            } else if cfg!(target_os = "windows") {
                name.starts_with("ethernet") || name.starts_with("wi-fi")
            } else {
                name.starts_with("en") || name.starts_with("eth") || name.starts_with("wl")
            };
            let mask = u32::from(v.netmask);
            (physical && mask != 0 && ((u32::from(v.ip) ^ u32::from(remote)) & mask) == 0)
                .then_some(v.ip)
        })
}

struct Discovery(ServiceDaemon);
impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.0.shutdown();
    }
}
fn advertise(hash: &str, port: u16) -> Result<Discovery> {
    let daemon = Discovery(ServiceDaemon::new()?);
    let label = format!("peer-{}", &hash[..32]);
    let info = ServiceInfo::new(SERVICE, &label, &format!("{label}.local."), "", port, None)?
        .enable_addr_auto();
    daemon.0.register(info)?;
    Ok(daemon)
}
async fn discover(hash: &str) -> Result<SocketAddrV4> {
    let daemon = Discovery(ServiceDaemon::new()?);
    let events = daemon.0.browse(SERVICE)?;
    let name = format!("peer-{}.{}", &hash[..32], SERVICE);
    while let Ok(event) = events.recv_async().await {
        if let ServiceEvent::ServiceResolved(info) = event
            && info.get_fullname().eq_ignore_ascii_case(&name)
        {
            for ip in info.get_addresses_v4() {
                if !ip.is_loopback() && local_for(ip).is_some() {
                    return Ok(SocketAddrV4::new(ip, info.get_port()));
                }
            }
        }
    }
    bail!("LAN discovery stopped")
}

/// macOS answers "No route to host" for LAN traffic of a program without the
/// Local Network privilege (Apple TN3179).
fn lan_error(e: std::io::Error) -> anyhow::Error {
    let blocked = cfg!(target_os = "macos") && e.kind() == std::io::ErrorKind::HostUnreachable;
    let e = anyhow::Error::new(e);
    if blocked {
        e.context(
            "macOS may be blocking Paseo's local network access; check System Settings > \
             Privacy & Security > Local Network, then restart the daemon",
        )
    } else {
        e
    }
}

async fn multicast_probe() -> std::io::Result<()> {
    let socket = tokio::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).await?;
    // The mDNS group on the discard port: it reaches the LAN check, and no responder.
    socket
        .send_to(&[0], (Ipv4Addr::new(224, 0, 0, 251), 9))
        .await?;
    Ok(())
}

pub(crate) async fn connect(
    address: &str,
    token: &str,
    ping: Duration,
    idle: Duration,
) -> Result<Client> {
    let addr = address
        .strip_prefix("lan://")
        .context("expected LAN address")?;
    let (endpoint, hash) = addr
        .rsplit_once('/')
        .map_or((None, addr), |(e, h)| (Some(e), h));
    ensure!(
        hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()),
        "expected the receiver's SHA-256 certificate fingerprint"
    );
    let remote = match endpoint {
        Some(e) => e.parse::<SocketAddrV4>().context("expected IPv4:port")?,
        None => match timeout(WAIT, discover(hash)).await {
            Ok(found) => found?,
            // The mDNS library drops send errors, so ask the network directly.
            Err(_) => match multicast_probe().await {
                Err(e) => return Err(lan_error(e)),
                Ok(()) => bail!("peer did not answer LAN discovery"),
            },
        },
    };
    let local = local_for(*remote.ip()).context("peer is not on a directly attached LAN")?;
    let socket = TcpSocket::new_v4()?;
    socket.bind((local, 0).into())?;
    let tcp = timeout(WAIT, socket.connect(remote.into()))
        .await?
        .map_err(lan_error)?;
    tcp.set_nodelay(true)?;
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pinned(hash.to_ascii_lowercase())))
        .with_no_client_auth();
    let mut tls = timeout(
        WAIT,
        TlsConnector::from(Arc::new(config)).connect(ServerName::try_from("paseo.local")?, tcp),
    )
    .await??;
    tls.write_all(
        open_request(token)
            .context("invalid LAN credential")?
            .as_bytes(),
    )
    .await?;
    let mut result = [0; ACCEPTED.len()];
    timeout(WAIT, tls.read_exact(&mut result)).await??;
    ensure!(accepted(&result), "LAN admission refused");
    Client::connect_stream("ws://localhost/ws", token, tls, ping, idle).await
}

fn identity(dir: &Path) -> Result<(TlsAcceptor, String)> {
    fsutil::private_dir(dir)?;
    let cert = dir.join("cert.pem");
    let key = dir.join("key.pem");
    if !cert.exists() && !key.exists() {
        let generated = rcgen::generate_simple_self_signed(vec!["paseo.local".into()])?;
        fsutil::write_private(&key, generated.signing_key.serialize_pem().as_bytes())?;
        fsutil::write_private(&cert, generated.cert.pem().as_bytes())?;
    }
    let leaf = CertificateDer::from_pem_file(cert)?;
    let hash = fingerprint(&leaf);
    let config = rustls::ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_no_client_auth()
        .with_single_cert(vec![leaf], PrivateKeyDer::from_pem_file(key)?)?;
    Ok((TlsAcceptor::from(Arc::new(config)), hash))
}

// The desktop pairing menu owns the allowlist and can disable phone
// access independently of the cluster listener.
struct Device {
    name: String,
    digest: String,
}
impl Device {
    async fn enabled(&self, ctx: &Ctx) -> Result<bool> {
        let settings: serde_json::Value = serde_json::from_slice(
            &tokio::fs::read(ctx.config.home.join("lan/devices.json")).await?,
        )?;
        Ok(settings["enabled"] == true
            && settings["devices"].as_array().is_some_and(|devices| {
                devices
                    .iter()
                    .any(|d| d["name"] == self.name && d["hash"] == self.digest)
            }))
    }
    async fn until_disabled(device: Option<Self>, ctx: &Ctx) {
        let Some(device) = device else {
            return std::future::pending().await;
        };
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if !matches!(device.enabled(ctx).await, Ok(true)) {
                return;
            }
        }
    }
}

async fn admit(
    ctx: &Ctx,
    acceptor: TlsAcceptor,
    tcp: TcpStream,
    target: SocketAddr,
) -> Result<(
    tokio_rustls::server::TlsStream<TcpStream>,
    TcpStream,
    Option<Device>,
)> {
    let mut tls = acceptor.accept(tcp).await?;
    let mut line = Vec::new();
    loop {
        ensure!(line.len() < 160, "invalid LAN handshake");
        let byte = tls.read_u8().await?;
        if byte == b'\n' {
            break;
        }
        line.push(byte);
    }
    let token = std::str::from_utf8(&line)?
        .strip_prefix("OPEN ")
        .context("expected OPEN")?;
    let device = match ctx.auth.verify(token).await? {
        Some(Caller::Peer { host }) => {
            let cluster = ctx
                .services
                .get::<Cluster>()
                .context("cluster unavailable")?;
            ensure!(
                cluster.log.state().is_live_member(&host) && host != cluster.me(),
                "inactive peer"
            );
            None
        }
        Some(Caller::Client { name, .. }) if name.starts_with("lan-iphone-") => {
            let device = Device {
                name,
                digest: paseo_core::auth::hash(token),
            };
            ensure!(device.enabled(ctx).await?, "unpaired device");
            Some(device)
        }
        _ => bail!("unknown LAN credential"),
    };
    let stream = TcpStream::connect(target).await?;
    tls.write_all(ACCEPTED).await?;
    Ok((tls, stream, device))
}

pub(crate) async fn start(ctx: Ctx, port: u16) -> Result<()> {
    let target: SocketAddr = ctx.config.server.listen.primary().parse()?;
    ensure!(
        target.ip().is_loopback() && target.port() != 0,
        "LAN requires a loopback daemon"
    );
    let dir = ctx.config.home.join("lan");
    let (acceptor, hash) = identity(&dir)?;
    let listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await?;
    let port = listener.local_addr()?.port();
    let discovery = advertise(&hash, port)
        .map_err(|e| tracing::warn!(%e,"LAN discovery unavailable"))
        .ok();
    fsutil::write_private(
        &dir.join("peer-address"),
        format!("lan://{hash}\n").as_bytes(),
    )?;
    fsutil::write_private(&dir.join("peer-port"), port.to_string().as_bytes())?;
    tracing::info!(port, "LAN peer listener ready");
    tokio::spawn(async move {
        let _discovery = discovery;
        let limit = Arc::new(tokio::sync::Semaphore::new(32));
        loop {
            let (tcp, addr) = tokio::select! {
                _ = ctx.cancel.cancelled() => break,
                result = listener.accept() => match result {
                    Ok(pair) => pair,
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(200)).await;
                        continue
                    }
                }
            };
            let SocketAddr::V4(v4) = addr else { continue };
            if local_for(*v4.ip()).map(std::net::IpAddr::V4)
                != tcp.local_addr().ok().map(|a| a.ip())
            {
                continue;
            }
            let Ok(permit) = limit.clone().try_acquire_owned() else {
                continue;
            };
            let ctx = ctx.clone();
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let Ok(Ok((mut tls, mut stream, device))) =
                    timeout(WAIT, admit(&ctx, acceptor, tcp, target)).await
                else {
                    return;
                };
                tokio::select! {
                    _ = ctx.cancel.cancelled() => {},
                    _ = Device::until_disabled(device,&ctx) => {},
                    _ = tokio::io::copy_bidirectional(&mut tls,&mut stream) => {}
                }
            });
        }
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreachable_lan_names_the_macos_permission() {
        let blocked = lan_error(std::io::ErrorKind::HostUnreachable.into());
        assert_eq!(
            format!("{blocked:#}").contains("Local Network"),
            cfg!(target_os = "macos")
        );
        let refused = lan_error(std::io::ErrorKind::ConnectionRefused.into());
        assert!(!format!("{refused:#}").contains("Local Network"));
    }
}
