// Bakery legacy bridge only. A direct peer connects on 17771. Each admitted
// relay peer gets a dedicated local connection to RS on 6866. The relay
// control socket stays up even with zero users and must not reset the clock.
import { subscribe } from "node:diagnostics_channel";
import { execFileSync } from "node:child_process";
import { isMainThread } from "node:worker_threads";

export const fortnight = 14 * 24 * 60 * 60 * 1000;
export function observe(listenPort, upstreamPort, delay, expire) {
  const peers = new Set();
  let timer;
  function arm() {
    clearTimeout(timer);
    if (peers.size) return;
    timer = setTimeout(() => {
      if (peers.size) return;
      try {
        expire();
      } catch {
        console.error("Bridge expiry failed. Keeping emergency access enabled.");
        arm();
      }
    }, delay);
    timer.unref();
  }
  function track(socket) {
    if (socket.destroyed || peers.has(socket)) return;
    peers.add(socket);
    clearTimeout(timer);
    socket.once("close", () => {
      peers.delete(socket);
      if (!peers.size) {
        console.info("Bridge client disconnected. Restarting inactivity window.");
        arm();
      }
    });
  }
  subscribe("net.server.socket", ({ socket }) => {
    if (socket.localPort === listenPort) track(socket);
  });
  subscribe("net.client.socket", ({ socket }) => {
    socket.once("connect", () => {
      if (socket.remotePort === upstreamPort && socket.remoteAddress === "127.0.0.1") track(socket);
    });
  });
  arm();
}

if (isMainThread && process.argv[1]?.endsWith("/rust/compat-gateway/main.ts")) {
  if (process.argv[2] !== "17771" || process.argv[3] !== "ws://127.0.0.1:6866/ws") {
    console.error("Bridge endpoints changed. Automatic expiry suspended.");
  } else {
    observe(17771, 6866, fortnight, () => {
      execFileSync("/usr/bin/systemctl", ["--user", "disable", "paseo-rs-bridge.service"], {
        timeout: 15000,
      });
      console.info("Disabled emergency bridge after 14 idle days.");
      process.kill(process.pid, "SIGTERM");
    });
    console.info("Bridge idle expiry armed for 14 days.");
  }
}
