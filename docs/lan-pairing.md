# Passwordless pairing for Paseo RS

## LAN on iPhone and Mac

Use the RS builds on both devices. Keep the Mac app open with the daemon listening on IPv4 loopback. Put the iPhone on Wi-Fi on the same IPv4 subnet as the Mac. The Mac can use Ethernet. Allow local network access on both devices. Guest networks that isolate clients or block Bonjour can prevent pairing.

1. On the Mac, choose **LAN & Trusted Devices… → Pair iPhone**, then who the iPhone is for: **Owner** (your own, the default), **Operator** or **Viewer**. This enables LAN access and opens a two-minute window for one successful pairing.
2. On iPhone, choose **Add host → Direct → Find nearby Macs** and select your Mac.
3. Compare all eight characters on both screens. Deny an unexpected request or a mismatch. Allow the matching device on the Mac and confirm on the phone.

An Owner iPhone then asks whether to use it away from home too. **Turn on** enables the Mac's relay and gives the phone a second route through it. **Not now** leaves the relay as it was; add the route later under **Remote access** in the host's Daemon settings, where **Add** also turns the relay on. An agent can ask for the relay with `relay_enabled_request`; it goes on only after you approve the card in that agent's chat.

Owner grants full daemon access, including files, terminals, agents and connected hosts. Treat it like granting someone access to your development machine. Operator and Viewer create an account for another person with those presets ([invitations](rs-accounts.md#invitations)). If you cancel after Mac approval, revoke the entry on the Mac.

LAN access starts disabled. Once enabled, it resumes when the Mac app starts. Paired phones can reconnect outside the pairing window. Use **Disable LAN** to disconnect phones while keeping trust. Use **Revoke iPhone** with the pairing time to invalidate one credential and disconnect its sessions. For a lost phone, revoke its credential even if you disabled LAN.

### Building the iPhone client

The RS device build compiles `paseo-lan` for arm64 iOS and the simulator before CocoaPods runs. Install both Rust targets with `rustup target add aarch64-apple-ios aarch64-apple-ios-sim`. For a manual simulator build, run `bash packages/app/modules/paseo-et-tunnel/scripts/build-lan.sh` before installing pods. Rebuild the framework after changing the crate. A pod installation without it uses the original Swift and TypeScript path.

The daemon and iPhone share certificate fingerprinting and the LAN login protocol. The phone keeps Bonjour and Wi-Fi routing in Network.framework. Its WebSocket handshake still needs the device token because the daemon authenticates it independently of the LAN listener.

### Trust and availability

Bonjour advertises a stable Mac label and certificate fingerprint on a changing port. Anyone nearby can read or imitate that advertisement. The first approval compares a code derived independently from each end of the same TLS session. The phone pins the certificate fingerprint on reconnect and keeps its individual daemon token in device-only Keychain storage. A replacement certificate requires fresh pairing.

The Mac gateway accepts same-subnet peers on physical en interfaces. It checks a token digest before forwarding a connection to loopback. The daemon authenticates the WebSocket with the same token. Keep the daemon on loopback. Enabling LAN exposes a separate TLS gateway while the app is open.

For device QA, pair two phones, deny an unexpected request, restart the Mac app and change its DHCP address. Confirm reconnect without a prompt. Revoke one phone while both are connected. Confirm the other stays connected. Check that a changed certificate fails before any credential leaves the phone.

## Direct LAN links between existing cluster members

Keep the daemon on IPv4 loopback. Set `lan_port = 0` under `[cluster]` in the receiving daemon’s config and restart it. Zero chooses a free port. Allow Local Network access. Read `lan/peer-address` from that daemon’s home through a trusted channel. On the other member run `paseo cluster link lan://<fingerprint>` using the complete address. Check for one hop with `paseo hosts`.

The dialer saves the link and looks up the receiver with Bonjour on reconnect. Paseo ranks reachable paths by total smoothed ping time, preferring fewer hops on a tie. A path through another cluster member can win even while the LAN link is up. Each host reports that total to the app as `cost_ms`. The app adds its own ping to the entry host, then ranks and shows the sum. A host too old to report it, or with an unmeasured link on the path, has no time shown and ranks last. Discovery supplies the address. The saved fingerprint identifies the receiver, and the existing cluster credential identifies the caller. If multicast is blocked, configure a fixed LAN port and use `lan://<private-IPv4>:<port>/<fingerprint>`. No SSH forward is required.

macOS grants Local Network access to a program by its code signature and its executable's UUID ([Apple TN3179](https://developer.apple.com/documentation/technotes/tn3179-understanding-local-network-privacy)). It exempts `ssh`, `nc` and other tools run from Terminal, so they can reach a peer while the daemon gets "No route to host". macOS caches the UUID of the installed daemon and can miss a new one after an update, so Mac packaging gives every build the same UUID (`packages/desktop/scripts/stable-uuid-rs.js`). If the daemon is still blocked, restart it: that made macOS read the UUID again.

For a LAN-only route on both hosts, enable both listeners and set the other member’s host ID to its pinned address under `[cluster.lan_peers]` on each. This overrides old dial addresses and excludes multi-hop routes to that member. Remove the setting to allow those routes again.

The Rust listener also accepts paired iPhones using the Mac’s LAN certificate and device list. Updated phones try it first and can still use the desktop gateway when it is unavailable. First-time approval stays in the Mac app. Disabling phone access leaves cluster links running. Remove `lan_port` and restart the daemon to stop the shared listener.

## Proposed VPN support

VPN access is a separate opt-in. Enabling LAN alone must leave tunnel peers blocked.

- On the Mac, choose a tunnel address and a fixed port. Bind only to the selected address and suspend the listener if that address disappears. Never fall back to a wildcard listener. Keep tunnel access disabled until explicitly enabled.
- On iPhone, add a route to an existing paired Mac using its private DNS name or tunnel address and port. Support Tailscale MagicDNS, WireGuard addresses and corporate split DNS. Require neither multicast nor subnet scanning. The user manages the VPN outside Paseo.
- Reuse the pinned identity and device credential across routes. Resolve the name again on each dial. Verify the pin before sending credentials. For a first pairing over VPN, require the same time-limited Mac approval and compare the code through a trusted channel. Tunnel membership alone grants no access.
- Keep a healthy session. On disconnect, prefer a reachable LAN route, then try the saved VPN route with bounded retries and jitter. Maintain one host and one active session. Stop on identity mismatch or revoked credentials and show the reason. Never silently replace a pin.
- Disabling a route closes sessions using it. Revoking a device closes every route and invalidates the shared credential.

Before shipping, test a cellular iPhone with the tunnel active, a tunnel without multicast, Wi-Fi handoff, a changed tunnel address, overlapping private networks, split DNS failure, a wrong certificate and revocation during reconnect. Verify that tunnel shutdown leaves no public listener.
