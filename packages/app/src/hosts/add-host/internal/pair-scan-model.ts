import type { DaemonHelloRejection } from "@getpaseo/client/internal/daemon-client";
import { parseConnectionOfferFromUrl } from "@getpaseo/protocol/connection-offer";
import type { ConnectionLinkImport, PasswordRequiredPairing } from "@/runtime/host-runtime";
import { parseRelayConnectionUri } from "@/utils/daemon-endpoints";
import { type EtPairing, isEtPairingLink, parseEtPairingLink } from "./et-pairing";
import { getConnectionHelloRejection } from "@/utils/test-daemon-connection";

/**
 * One visit to the QR scan screen. The camera reports every frame that shows
 * a code, so an attempt that ends (Cancel on the host confirmation, a closed
 * password prompt, or an error) stops scanning until the user taps scan again.
 * Without that, the code still in front of the camera starts a new attempt on
 * the next frame.
 */
export type PairScanState =
  | { status: "scanning" }
  | { status: "pairing" }
  | { status: "passwordRequired"; passwordRequired: PasswordRequiredPairing }
  | {
      status: "stopped";
      error: string | null;
      helloRejection?: DaemonHelloRejection | null;
      hostName?: string;
    }
  | { status: "connected" };

export interface PairScanModel {
  getState: () => PairScanState;
  subscribe: (listener: () => void) => () => void;
  /** Data from a QR code the camera saw. Only a scanning session starts an attempt. */
  scan: (data: string) => void;
  /** The user asked to scan again after an attempt ended. */
  scanAgain: () => void;
  /** The user closed the password prompt, which ends the attempt. */
  closePassword: () => void;
  close: () => void;
}

export interface PairScanDependencies {
  importConnectionLink: (link: string) => Promise<ConnectionLinkImport>;
  onConnected: (serverId: string) => void;
  /** A `paseo-et` code: the caller opens the Add host ET flow with it. The scan ends there. */
  onEtPairing: (pairing: EtPairing) => void;
}

export function openPairScan(deps: PairScanDependencies): PairScanModel {
  let state: PairScanState = { status: "scanning" };
  let closed = false;
  const listeners = new Set<() => void>();

  function publish(next: PairScanState): void {
    if (closed) return;
    state = next;
    for (const listener of listeners) {
      listener();
    }
  }

  async function pair(link: string): Promise<void> {
    publish({ status: "pairing" });
    if (isEtPairingLink(link)) {
      const parsed = parseEtPairingLink(link);
      if (!parsed.ok) {
        publish({ status: "stopped", error: parsed.error });
        return;
      }
      deps.onEtPairing(parsed.pairing);
      return;
    }
    try {
      const outcome = await deps.importConnectionLink(link);
      if (closed) return;
      if (outcome.status === "connected") {
        publish({ status: "connected" });
        deps.onConnected(outcome.serverId);
        return;
      }
      if (outcome.status === "password_required") {
        const { link: passwordLink, pairing } = outcome;
        publish({ status: "passwordRequired", passwordRequired: { link: passwordLink, pairing } });
        return;
      }
      publish({ status: "stopped", error: null });
    } catch (error) {
      const helloRejection = getConnectionHelloRejection(error);
      publish({
        status: "stopped",
        error: error instanceof Error ? error.message : String(error),
        helloRejection,
        hostName: hostNameFromLink(link),
      });
    }
  }

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
    scan(data) {
      if (state.status !== "scanning") return;
      const link = pairingLinkFromScan(data);
      if (!link) return;
      void pair(link);
    },
    scanAgain() {
      if (state.status !== "stopped") return;
      publish({ status: "scanning" });
    },
    closePassword() {
      if (state.status !== "passwordRequired") return;
      publish({ status: "stopped", error: null });
    },
    close() {
      closed = true;
      listeners.clear();
    },
  };
}

function pairingLinkFromScan(data: string): string | null {
  const raw = data.trim();
  if (
    isEtPairingLink(raw) ||
    raw.includes("#offer=") ||
    isAppConnectLink(raw) ||
    raw.startsWith("relay://") ||
    raw.startsWith("tcp://")
  ) {
    return raw;
  }
  return null;
}

function hostNameFromLink(link: string): string {
  try {
    if (link.startsWith("relay://") || link.includes("#connect=")) {
      return parseRelayConnectionUri(link).offer.serverId;
    }
    return parseConnectionOfferFromUrl(link)?.serverId ?? "host";
  } catch {
    return "host";
  }
}

/**
 * A `#connect=` link that opens this app: the hosted web app or the `paseo:` scheme the
 * app registers. A code with any other page in front of `#connect=` is not ours, even
 * when the host in it looks right.
 */
function isAppConnectLink(raw: string): boolean {
  const index = raw.indexOf("#connect=");
  if (index < 0) return false;
  const page = raw.slice(0, index).toLowerCase();
  return (
    page === APP_WEB_ORIGIN || page.startsWith(`${APP_WEB_ORIGIN}/`) || page.startsWith("paseo:")
  );
}

const APP_WEB_ORIGIN = "https://app.paseo.sh";
