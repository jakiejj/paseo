// Wires the ET pieces to the native module: secret storage, host-key probing and pinning, token
// issue over SSH, and the transport factory the daemon client uses for `et` connections.

import type { DaemonTransportFactory } from "@getpaseo/client/internal/daemon-client-transport-types";
import { CryptoDigestAlgorithm, digest, getRandomBytes } from "expo-crypto";
import { Platform } from "react-native";
import { base64Encode } from "./bytes";
import { type EtAddress, formatEtAddress, parseEtAddress } from "./et-address";
import {
  type EtClientKey,
  type SecretStore,
  deleteToken,
  getPinnedHostKey,
  getToken,
  loadClientKey,
  setToken,
} from "./et-credentials";
import { EtConnectError, describeEtError } from "./et-errors";
import { createEtTransportFactory } from "./et-transport";
import { type PaseoEtTunnelNative, nativeByteStream, requireEtNative } from "./native";
import { type ProbedHostKey, probeSshHostKey } from "./ssh-host-key-probe";
import { formatSha256Fingerprint } from "./ssh-keys";
import { deviceTokenName, parseTokenIssueOutput, tokenIssueCommand } from "./token-issue";

const TUNNEL_TIMEOUT_MS = 20_000;
const PROBE_TIMEOUT_MS = 10_000;
const EXEC_TIMEOUT_MS = 30_000;

export function nativeSecretStore(native: PaseoEtTunnelNative = requireEtNative()): SecretStore {
  return {
    get: (key) => native.secretGet(key),
    set: (key, value) => native.secretSet(key, value),
    delete: (key) => native.secretDelete(key),
  };
}

export function randomBytes(length: number): Uint8Array {
  return getRandomBytes(length);
}

export async function sha256Fingerprint(blob: Uint8Array): Promise<string> {
  const out = await digest(CryptoDigestAlgorithm.SHA256, blob.slice().buffer);
  return formatSha256Fingerprint(new Uint8Array(out));
}

export function parseRequiredEtAddress(text: string): EtAddress {
  const parsed = parseEtAddress(text);
  if (!parsed.ok) throw new EtConnectError(parsed.error);
  if (parsed.address.user === null) throw new EtConnectError("Add the SSH user: et://user@host");
  return parsed.address;
}

/** Read the host key the SSH server presents, for the trust prompt. */
export async function probeEtHostKey(address: EtAddress): Promise<ProbedHostKey & { fingerprint: string }> {
  const native = requireEtNative();
  try {
    const id = await native.openTcp(address.host, address.sshPort, PROBE_TIMEOUT_MS);
    const key = await probeSshHostKey(nativeByteStream(native, id), { randomBytes });
    return { ...key, fingerprint: await sha256Fingerprint(key.blob) };
  } catch (error) {
    throw new EtConnectError(describeEtError(error));
  }
}

interface EtSecrets {
  user: string;
  key: EtClientKey;
  hostKeyB64: string;
}

async function loadSecrets(store: SecretStore, address: EtAddress): Promise<EtSecrets> {
  const key = await loadClientKey(store);
  if (!key) throw new EtConnectError("No SSH key on this device. Add one in the et:// host form");
  const pinned = await getPinnedHostKey(store, address);
  if (!pinned) throw new EtConnectError("The host's SSH key is not trusted yet. Add the host again");
  if (address.user === null) throw new EtConnectError("Add the SSH user: et://user@host");
  return { user: address.user, key, hostKeyB64: base64Encode(pinned) };
}

/** Run `paseo token issue` on the host over SSH and store the token for this address. */
export async function issueEtToken(address: EtAddress, store: SecretStore = nativeSecretStore()): Promise<string> {
  const native = requireEtNative();
  const secrets = await loadSecrets(store, address);
  let result: { exitStatus: number; stdout: string };
  try {
    result = await native.sshExec({
      host: address.host,
      sshPort: address.sshPort,
      user: secrets.user,
      privateKey: secrets.key.privateKey,
      passphrase: secrets.key.passphrase,
      hostKeyB64: secrets.hostKeyB64,
      command: tokenIssueCommand(deviceTokenName(`paseo-${Platform.OS}`)),
      timeoutMs: EXEC_TIMEOUT_MS,
    });
  } catch (error) {
    throw new EtConnectError(describeEtError(error));
  }
  const token = parseTokenIssueOutput(result.stdout);
  if (!token) {
    throw new EtConnectError(
      result.exitStatus === 127
        ? "The host has no `paseo` command on PATH"
        : `paseo token issue failed (exit ${result.exitStatus})`,
    );
  }
  await setToken(store, address, token);
  return token;
}

/** The transport for an `et` host connection. Throws when this build cannot open tunnels. */
export function createEtClientTransportFactory(addressText: string): DaemonTransportFactory {
  const native = requireEtNative();
  const address = parseRequiredEtAddress(addressText);
  const store = nativeSecretStore(native);
  return createEtTransportFactory({
    openStream: async () => {
      const secrets = await loadSecrets(store, address);
      try {
        const id = await native.openTunnel({
          host: address.host,
          sshPort: address.sshPort,
          etPort: address.etPort,
          user: secrets.user,
          privateKey: secrets.key.privateKey,
          passphrase: secrets.key.passphrase,
          hostKeyB64: secrets.hostKeyB64,
          targetPort: address.daemonPort,
          timeoutMs: TUNNEL_TIMEOUT_MS,
        });
        return nativeByteStream(native, id);
      } catch (error) {
        throw new EtConnectError(describeEtError(error));
      }
    },
    loadToken: () => getToken(store, address),
    issueToken: () => issueEtToken(address, store),
    forgetToken: () => deleteToken(store, address),
  });
}

/** WebSocket URL for an `et` connection: the daemon's loopback listener on the far host. */
export function etConnectionUrl(addressText: string): string {
  const address = parseRequiredEtAddress(addressText);
  return `ws://127.0.0.1:${address.daemonPort}/ws`;
}

export { formatEtAddress };
