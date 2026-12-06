// The `paseo-et` pairing link the daemon prints for `paseo-rs pair --et` (version 1). It carries an
// et:// address and the host's SSH Ed25519 public key, so the phone pins the key without a prompt.
// Mirrors `parse_et_uri` in rust/crates/daemon/src/pair.rs; keep the two in step.

import { base64Decode } from "@/rust-host/et/bytes";
import { type EtAddress, parseEtAddress } from "@/rust-host/et/et-address";

export const ET_PAIRING_PREFIX = "paseo-et://pair?";
export const ET_PAIRING_VERSION = "1";

export interface EtPairing {
  /** The et:// address to dial, normalized by the et:// parser. */
  address: string;
  /** SSH host key blob (wire format) decoded from the `ssh-ed25519` line. */
  hostKeyBlob: Uint8Array;
  /** The canonical `ssh-ed25519 <base64>` line, for display and the pin. */
  hostKeyLine: string;
}

export type EtPairingParseResult = { ok: true; pairing: EtPairing } | { ok: false; error: string };

const PARAMETERS = ["v", "address", "host_key"] as const;

export function isEtPairingLink(text: string): boolean {
  return text.trim().startsWith(ET_PAIRING_PREFIX);
}

function decodeComponent(value: string): string | null {
  try {
    return decodeURIComponent(value);
  } catch {
    return null;
  }
}

export function parseEtPairingLink(input: string): EtPairingParseResult {
  const text = input.trim();
  if (!isEtPairingLink(text)) return { ok: false, error: "Not a paseo-et pairing link" };
  const values = new Map<string, string>();
  for (const part of text.slice(ET_PAIRING_PREFIX.length).split("&")) {
    const eq = part.indexOf("=");
    if (eq < 0) return { ok: false, error: "Malformed pairing parameter" };
    const name = part.slice(0, eq);
    const value = decodeComponent(part.slice(eq + 1));
    if (value === null) return { ok: false, error: `Bad encoding in ${name}` };
    if (!(PARAMETERS as readonly string[]).includes(name)) {
      return { ok: false, error: `Unknown pairing parameter ${name}` };
    }
    if (values.has(name)) return { ok: false, error: `Pairing parameter ${name} is repeated` };
    values.set(name, value);
  }
  if (values.get("v") !== ET_PAIRING_VERSION) {
    return { ok: false, error: "Unsupported pairing version" };
  }
  const address = values.get("address");
  if (!address) return { ok: false, error: "Pairing has no address" };
  const parsed = parseEtAddress(address);
  if (!parsed.ok) return { ok: false, error: parsed.error };
  if (parsed.address.user === null) return { ok: false, error: "Pairing address has no user" };
  if (!isName(parsed.address)) {
    return { ok: false, error: "Pairing address must use a host name, not an IP address" };
  }
  const hostKey = values.get("host_key");
  if (!hostKey) return { ok: false, error: "Pairing has no host key" };
  const key = parseHostKeyLine(hostKey);
  if (!key.ok) return key;
  return { ok: true, pairing: { address, hostKeyBlob: key.blob, hostKeyLine: key.line } };
}

function isName(address: EtAddress): boolean {
  return !/^[\d.]+$/.test(address.host) && !address.host.includes(":");
}

function parseHostKeyLine(
  line: string,
): { ok: true; blob: Uint8Array; line: string } | { ok: false; error: string } {
  const fields = line.split(" ");
  if (fields.length !== 2) {
    return { ok: false, error: "Pairing host key must be `ssh-ed25519 <base64>` with no comment" };
  }
  const [kind, body] = fields;
  if (kind !== "ssh-ed25519") return { ok: false, error: "Pairing host key is not ssh-ed25519" };
  let blob: Uint8Array;
  try {
    blob = base64Decode(body);
  } catch {
    return { ok: false, error: "Pairing host key is not valid base64" };
  }
  // string "ssh-ed25519" (4 + 11 bytes), then string key of 32 bytes (4 + 32).
  const prefix = [0, 0, 0, 11, ...new TextEncoder().encode("ssh-ed25519"), 0, 0, 0, 32];
  const matches = prefix.every((byte, i) => blob[i] === byte);
  if (blob.length !== prefix.length + 32 || !matches) {
    return { ok: false, error: "Pairing host key is not an Ed25519 key" };
  }
  return { ok: true, blob, line: `ssh-ed25519 ${body}` };
}
