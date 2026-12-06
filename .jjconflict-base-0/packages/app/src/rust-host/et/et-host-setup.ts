// Adding an et:// host: read the SSH host key for the trust prompt, and manage this device's
// SSH client key. Uses expo-crypto, so it stays out of the connect path.

import { CryptoDigestAlgorithm, digest, getRandomBytes } from "expo-crypto";
import type { EtAddress } from "./et-address";
import {
  type EtClientKey,
  type ImportKeyError,
  type SecretStore,
  checkHostKey,
  forgetHostKey,
  generateClientKey,
  importClientKey,
  loadClientKey,
  pinHostKey,
} from "./et-credentials";
import { EtConnectError, describeEtError } from "./et-errors";
import { nativeSecretStore } from "./et-runtime";
import { nativeByteStream, requireEtNative } from "./native";
import { type ProbedHostKey, probeSshHostKey } from "./ssh-host-key-probe";
import { formatSha256Fingerprint } from "./ssh-keys";

const PROBE_TIMEOUT_MS = 10_000;

export interface EtHostKeyProbe extends ProbedHostKey {
  fingerprint: string;
  /** How the presented key compares to the one pinned for this host. */
  pin: "unpinned" | "match" | "mismatch";
}

export async function sha256Fingerprint(blob: Uint8Array): Promise<string> {
  const out = await digest(CryptoDigestAlgorithm.SHA256, blob.slice().buffer);
  return formatSha256Fingerprint(new Uint8Array(out));
}

export async function probeEtHostKey(
  address: EtAddress,
  store: SecretStore = nativeSecretStore(),
): Promise<EtHostKeyProbe> {
  const native = requireEtNative();
  let key: ProbedHostKey;
  try {
    const id = await native.openTcp(address.host, address.sshPort, PROBE_TIMEOUT_MS);
    key = await probeSshHostKey(nativeByteStream(native, id), { randomBytes: getRandomBytes });
  } catch (error) {
    throw new EtConnectError(describeEtError(error));
  }
  return {
    ...key,
    fingerprint: await sha256Fingerprint(key.blob),
    pin: await checkHostKey(store, address, key.blob),
  };
}

export function trustEtHostKey(address: EtAddress, blob: Uint8Array): Promise<void> {
  return pinHostKey(nativeSecretStore(), address, blob);
}

export function forgetEtHostKey(address: EtAddress): Promise<void> {
  return forgetHostKey(nativeSecretStore(), address);
}

export function loadEtClientKey(): Promise<EtClientKey | null> {
  return loadClientKey(nativeSecretStore());
}

export function generateEtClientKey(comment: string): Promise<EtClientKey> {
  const native = requireEtNative();
  const check = getRandomBytes(4);
  return generateClientKey(nativeSecretStore(native), {
    generate: () => native.generateEd25519(),
    comment,
    checkInt: new DataView(check.buffer, check.byteOffset, 4).getUint32(0),
  });
}

export function importEtClientKey(input: {
  privateKey: string;
  passphrase: string | null;
}): Promise<{ ok: true; key: EtClientKey } | { ok: false; error: ImportKeyError }> {
  return importClientKey(nativeSecretStore(), input);
}
