import { readDirectInviteLink } from "@/utils/daemon-endpoints";
import { isEtPairingLink } from "./et-pairing";

/** The pairing link in a scanned QR code, or null when the code is something else. */
export function pairingLinkFromScan(data: string): string | null {
  const raw = data.trim();
  // Beside upstream's links: ET pairing codes, `#connect=` only from the app's own origin, and the
  // `tcp://...?password=` code `paseo pair` prints.
  if (
    isEtPairingLink(raw) ||
    raw.includes("#offer=") ||
    isAppConnectLink(raw) ||
    raw.toLowerCase().startsWith("relay://") ||
    isPasswordTcpLink(raw) ||
    readDirectInviteLink(raw).status === "valid"
  ) {
    return raw;
  }
  return null;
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

// The direct code `paseo pair` prints carries its password in the query.
function isPasswordTcpLink(raw: string): boolean {
  if (!raw.toLowerCase().startsWith("tcp://")) return false;
  const query = raw.indexOf("?");
  return query >= 0 && new URLSearchParams(raw.slice(query + 1)).has("password");
}
