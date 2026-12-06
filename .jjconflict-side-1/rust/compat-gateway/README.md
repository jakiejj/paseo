# Paseo RS compatibility bridge

The bridge serves the original Paseo app from a loopback RS daemon. It covers workspace
and agent lists, existing agent details, text history, completed text updates, plain text
prompts, and ordinary tool approvals. Prompts queue behind an active turn. Terminal
streaming, agent creation, files, and provider question forms need separate translation.

## Pair an original phone app

Build the workspace dependencies with `npm run build:server`. Set a private directory
for the bridge identity and start the bridge on Bakery:

```bash
export PASEO_RS_BRIDGE_RELAY_HOME="$HOME/.local/state/paseo-rs-bridge"
node --import tsx rust/compat-gateway/main.ts 17771 ws://127.0.0.1:7767/ws
```

In a second shell, set the same relay home. Point `paseo-rs` at the Rust CLI for the
target daemon and set `PASEO_RS_HOME` to that daemon's home.

```bash
paseo-rs token issue --name "original phone" --json |
  node --import tsx rust/compat-gateway/pair.ts
```

Open the printed link with the original Paseo app and confirm **Add host**. If the
messaging app blocks custom links, paste it into Paseo's pairing-link field. Treat the
link as a password. Paseo saves the credential for reconnects over its encrypted relay.
Reuse the bridge identity directory across restarts to keep paired phones connected.
Revoke the dedicated RS token to disconnect the phone and invalidate the link.

## Direct connections

Without a relay home, the bridge serves only Direct connections on loopback. Use SSH
forwarding if needed. Enter the forwarded host and port in the original app, with an RS
client token as **Password**. Leave SSL off inside the SSH tunnel.
