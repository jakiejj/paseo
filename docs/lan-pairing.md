# Passwordless pairing for Paseo RS

## LAN on iPhone and Mac

Use the RS builds on both devices. Keep the Mac app open with the daemon listening on IPv4 loopback. Put the iPhone on Wi-Fi on the same IPv4 subnet as the Mac. The Mac can use Ethernet. Allow local network access on both devices. Guest networks that isolate clients or block Bonjour can prevent pairing.

1. On the Mac, choose **LAN & Trusted Devices… → Pair iPhone**. This enables LAN access and opens a two-minute window for one successful pairing.
2. On iPhone, choose **Add host → Direct → Find nearby Macs** and select your Mac.
3. Compare all eight characters on both screens. Deny an unexpected request or a mismatch. Allow the matching device on the Mac and confirm on the phone.

Approval grants full daemon access, including files, terminals, agents and connected hosts. Treat it like granting someone access to your development machine. If you cancel after Mac approval, revoke the entry on the Mac.

LAN access starts disabled. Once enabled, it resumes when the Mac app starts. Paired phones can reconnect outside the pairing window. Use **Disable LAN** to disconnect everyone while keeping trust. Use **Revoke iPhone** with the pairing time to invalidate one credential and disconnect its sessions. For a lost phone, revoke its credential even if you disabled LAN.

### Trust and availability

Bonjour advertises a stable Mac label and certificate fingerprint on a changing port. Anyone nearby can read or imitate that advertisement. The first approval compares a code derived independently from each end of the same TLS session. The phone pins the certificate fingerprint on reconnect and keeps its individual daemon token in device-only Keychain storage. A replacement certificate requires fresh pairing.

The Mac gateway accepts same-subnet peers on physical en interfaces. It checks a token digest before forwarding a connection to loopback. The daemon authenticates the WebSocket with the same token. Keep the daemon on loopback. Enabling LAN exposes a separate TLS gateway while the app is open.

For device QA, pair two phones, deny an unexpected request, restart the Mac app and change its DHCP address. Confirm reconnect without a prompt. Revoke one phone while both are connected. Confirm the other stays connected. Check that a changed certificate fails before any credential leaves the phone.

## Proposed VPN support

VPN access is a separate opt-in. Enabling LAN alone must leave tunnel peers blocked.

- On the Mac, choose a tunnel address and a fixed port. Bind only to the selected address and suspend the listener if that address disappears. Never fall back to a wildcard listener. Keep tunnel access disabled until explicitly enabled.
- On iPhone, add a route to an existing paired Mac using its private DNS name or tunnel address and port. Support Tailscale MagicDNS, WireGuard addresses and corporate split DNS. Require neither multicast nor subnet scanning. The user manages the VPN outside Paseo.
- Reuse the pinned identity and device credential across routes. Resolve the name again on each dial. Verify the pin before sending credentials. For a first pairing over VPN, require the same time-limited Mac approval and compare the code through a trusted channel. Tunnel membership alone grants no access.
- Keep a healthy session. On disconnect, prefer a reachable LAN route, then try the saved VPN route with bounded retries and jitter. Maintain one host and one active session. Stop on identity mismatch or revoked credentials and show the reason. Never silently replace a pin.
- Disabling a route closes sessions using it. Revoking a device closes every route and invalidates the shared credential.

Before shipping, test a cellular iPhone with the tunnel active, a tunnel without multicast, Wi-Fi handoff, a changed tunnel address, overlapping private networks, split DNS failure, a wrong certificate and revocation during reconnect. Verify that tunnel shutdown leaves no public listener.
