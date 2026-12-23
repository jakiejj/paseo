import { existsSync, readFileSync, rmSync } from "node:fs";
import { parseConnectionOfferFromUrl } from "@getpaseo/protocol/connection-offer";
import type { WebSocketFactory } from "@getpaseo/client/internal/daemon-client-transport-types";
import { expect, it } from "vitest";
import { WebSocket } from "ws";
import { DaemonClient } from "../../../../../rust/app-adapter/src/daemon-client";
import { createRelayTransportFactory } from "./relay-transport";

// This app's transport and client against a real Rust daemon, through relay.paseo.sh. Set
// PASEO_RELAY_OFFER_FILE to an unused path here and for the daemon half, which writes the offer:
// `cargo test -p paseo-daemon --lib relay::tests::live_relay_serves_the_app -- --ignored`.
const offerFile = process.env.PASEO_RELAY_OFFER_FILE;

it.runIf(offerFile)(
  "pairs with a Rust daemon through the relay, then signs in with the token alone",
  { timeout: 240_000 },
  async () => {
    const path = offerFile ?? "";
    await expect.poll(() => existsSync(path), { timeout: 180_000, interval: 100 }).toBe(true);
    try {
      const offer = parseConnectionOfferFromUrl(readFileSync(path, "utf8"));
      if (!offer?.invite) throw new Error("The offer has no invitation");
      expect(offer).toMatchObject({ runtime: "rs", minimumSecurityMode: "protected" });

      const client = (credential: { invite?: string; password?: string }, key?: string) =>
        new DaemonClient({
          url: "ws://127.0.0.1/ws",
          clientId: "relay-live-test",
          clientType: "browser",
          reconnect: { enabled: false },
          transportFactory: createRelayTransportFactory({
            route: { endpoint: offer.relay.endpoint, useTls: true, serverId: offer.serverId },
            daemonPublicKeyB64: key ?? offer.daemonPublicKeyB64,
            webSocketFactory: ((url: string) => new WebSocket(url)) as unknown as WebSocketFactory,
          }),
          ...credential,
        });

      const pairing = client({ invite: offer.invite });
      await pairing.connect();
      expect(await pairing.getRelayStatus()).toMatchObject({ enabled: true, state: "connected" });
      const token = pairing.inviteToken;
      await pairing.close();
      expect(token).toMatch(/^psk_/);

      const paired = client({ password: token });
      await paired.connect();
      for (let call = 0; call < 5; call++) {
        const at = performance.now();
        await paired.getRelayStatus();
        console.log(`call ${call + 1}: ${Math.round(performance.now() - at)} ms`);
      }
      await paired.close();

      await expect(client({ password: "psk_wrong" }).connect()).rejects.toThrow();
      await expect(client({ invite: offer.invite }).connect()).rejects.toThrow();
      const otherKey = Buffer.alloc(32, 9).toString("base64");
      await expect(client({ password: token }, otherKey).connect()).rejects.toThrow();
    } finally {
      rmSync(path, { force: true });
    }
  },
);
