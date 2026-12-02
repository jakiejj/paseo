// What the app keeps for et:// hosts, all in the platform secret store (Keychain / Android
// Keystore via the native module): one SSH client key for every ET host, the host keys pinned on
// first use, and the client token each daemon issued to this device.

import { base64Decode, base64Encode, bytesEqual } from "./bytes";
import type { EtAddress } from "./et-address";
import { etHostKeyPinKey, formatEtAddress } from "./et-address";
import {
  type ParsedPrivateKey,
  encodeEd25519PrivateKey,
  formatPublicKeyLine,
  parseOpenSshPrivateKey,
} from "./ssh-keys";

export interface SecretStore {
  get(key: string): Promise<string | null>;
  set(key: string, value: string): Promise<void>;
  delete(key: string): Promise<void>;
}

const CLIENT_KEY = "et.client-key";
const CLIENT_KEY_PASSPHRASE = "et.client-key.passphrase";
const HOST_KEY_PREFIX = "et.host-key.";
const TOKEN_PREFIX = "et.token.";

export interface EtClientKey {
  privateKey: string;
  passphrase: string | null;
  info: ParsedPrivateKey;
  /** authorized_keys line to add on each host. */
  publicKeyLine: string;
}

export type ImportKeyError = "not_openssh" | "malformed" | "multiple_keys" | "passphrase_required";

export async function loadClientKey(store: SecretStore): Promise<EtClientKey | null> {
  const privateKey = await store.get(CLIENT_KEY);
  if (!privateKey) return null;
  const parsed = parseOpenSshPrivateKey(privateKey);
  if (!parsed.ok) return null;
  const passphrase = await store.get(CLIENT_KEY_PASSPHRASE);
  return {
    privateKey,
    passphrase: passphrase || null,
    info: parsed.key,
    publicKeyLine: formatPublicKeyLine(parsed.key.publicKeyBlob, parsed.key.comment ?? undefined),
  };
}

/** Store an OpenSSH private key the user pasted. Encrypted keys need their passphrase. */
export async function importClientKey(
  store: SecretStore,
  input: { privateKey: string; passphrase: string | null },
): Promise<{ ok: true; key: EtClientKey } | { ok: false; error: ImportKeyError }> {
  const text = `${input.privateKey.trim()}\n`;
  const parsed = parseOpenSshPrivateKey(text);
  if (!parsed.ok) return parsed;
  const passphrase = input.passphrase || null;
  if (parsed.key.encrypted && !passphrase) return { ok: false, error: "passphrase_required" };
  await store.set(CLIENT_KEY, text);
  if (passphrase) await store.set(CLIENT_KEY_PASSPHRASE, passphrase);
  else await store.delete(CLIENT_KEY_PASSPHRASE);
  const key = await loadClientKey(store);
  if (!key) return { ok: false, error: "malformed" };
  return { ok: true, key };
}

/** Make and store a fresh ed25519 key; replaces any existing one. */
export async function generateClientKey(
  store: SecretStore,
  input: {
    generate: () => { seed: Uint8Array; publicKey: Uint8Array };
    comment: string;
    checkInt: number;
  },
): Promise<EtClientKey> {
  const { seed, publicKey } = input.generate();
  const privateKey = encodeEd25519PrivateKey({
    seed,
    publicKey,
    comment: input.comment,
    checkInt: input.checkInt,
  });
  seed.fill(0);
  const result = await importClientKey(store, { privateKey, passphrase: null });
  if (!result.ok) throw new Error(`Generated key did not parse: ${result.error}`);
  return result.key;
}

export async function deleteClientKey(store: SecretStore): Promise<void> {
  await store.delete(CLIENT_KEY);
  await store.delete(CLIENT_KEY_PASSPHRASE);
}

export async function getPinnedHostKey(
  store: SecretStore,
  address: EtAddress,
): Promise<Uint8Array | null> {
  const value = await store.get(HOST_KEY_PREFIX + etHostKeyPinKey(address).toLowerCase());
  if (!value) return null;
  try {
    return base64Decode(value);
  } catch {
    return null;
  }
}

export async function pinHostKey(
  store: SecretStore,
  address: EtAddress,
  blob: Uint8Array,
): Promise<void> {
  await store.set(HOST_KEY_PREFIX + etHostKeyPinKey(address).toLowerCase(), base64Encode(blob));
}

export async function forgetHostKey(store: SecretStore, address: EtAddress): Promise<void> {
  await store.delete(HOST_KEY_PREFIX + etHostKeyPinKey(address).toLowerCase());
}

export type HostKeyCheck = "unpinned" | "match" | "mismatch";

export async function checkHostKey(
  store: SecretStore,
  address: EtAddress,
  blob: Uint8Array,
): Promise<HostKeyCheck> {
  const pinned = await getPinnedHostKey(store, address);
  if (!pinned) return "unpinned";
  return bytesEqual(pinned, blob) ? "match" : "mismatch";
}

function tokenKey(address: EtAddress): string {
  return TOKEN_PREFIX + formatEtAddress(address).toLowerCase();
}

export function getToken(store: SecretStore, address: EtAddress): Promise<string | null> {
  return store.get(tokenKey(address));
}

export function setToken(store: SecretStore, address: EtAddress, token: string): Promise<void> {
  return store.set(tokenKey(address), token);
}

export function deleteToken(store: SecretStore, address: EtAddress): Promise<void> {
  return store.delete(tokenKey(address));
}

export function memorySecretStore(): SecretStore & { values: Map<string, string> } {
  const values = new Map<string, string>();
  return {
    values,
    get: async (key) => values.get(key) ?? null,
    set: async (key, value) => {
      values.set(key, value);
    },
    delete: async (key) => {
      values.delete(key);
    },
  };
}
