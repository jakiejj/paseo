// Fetch an SSH server's host key for trust-on-first-use. The ET SDK only takes an expected host
// key, so before the first connection the app runs the start of an SSH handshake itself (RFC 4253
// §7) and reads K_S from the server's key-exchange reply. The signature is not checked here: the
// SDK's libssh2 checks it on the real connection, against the key pinned from this probe.
//
// Offer host-key algorithms in libssh2's preference order (vendored libssh2 hostkey.c): the
// server picks the first client algorithm it supports, so this order makes it present the same
// key libssh2 will see. Any other order can pin a key the real connection never gets.

import type { ByteStream } from "./byte-stream";
import { BufferedReader } from "./byte-stream";
import { SshReader, concatBytes, fromUtf8, sshString, sshUint32, utf8 } from "./bytes";
import { sshKeyType } from "./ssh-keys";

export const LIBSSH2_HOST_KEY_ORDER: readonly string[] = [
  "ssh-ed25519-cert-v01@openssh.com",
  "ecdsa-sha2-nistp256-cert-v01@openssh.com",
  "ecdsa-sha2-nistp384-cert-v01@openssh.com",
  "ecdsa-sha2-nistp521-cert-v01@openssh.com",
  "rsa-sha2-512-cert-v01@openssh.com",
  "rsa-sha2-256-cert-v01@openssh.com",
  "ssh-ed25519",
  "ecdsa-sha2-nistp256",
  "ecdsa-sha2-nistp384",
  "ecdsa-sha2-nistp521",
  "rsa-sha2-512",
  "rsa-sha2-256",
  "ssh-rsa",
];

// Both families answer KEX init (30) with a reply (31) that starts with K_S.
const CURVE25519_KEX = ["curve25519-sha256", "curve25519-sha256@libssh.org"];
const DH_KEX = ["diffie-hellman-group14-sha256", "diffie-hellman-group16-sha512"];
const CIPHERS = [
  "aes128-ctr",
  "aes192-ctr",
  "aes256-ctr",
  "aes128-gcm@openssh.com",
  "aes256-gcm@openssh.com",
  "chacha20-poly1305@openssh.com",
];
const MACS = [
  "hmac-sha2-256-etm@openssh.com",
  "hmac-sha2-512-etm@openssh.com",
  "hmac-sha2-256",
  "hmac-sha2-512",
  "hmac-sha1",
];

const MSG_DISCONNECT = 1;
const MSG_IGNORE = 2;
const MSG_UNIMPLEMENTED = 3;
const MSG_DEBUG = 4;
const MSG_KEXINIT = 20;
const MSG_KEX_INIT = 30;
const MSG_KEX_REPLY = 31;

const MAX_PACKET = 256 * 1024;

export interface ProbedHostKey {
  /** The K_S public key blob. */
  blob: Uint8Array;
  /** Key type from the blob, e.g. `ssh-ed25519`. */
  keyType: string;
  /** The host-key algorithm the server chose. */
  algorithm: string;
}

export class SshProbeError extends Error {
  constructor(message: string) {
    super(message);
    this.name = "SshProbeError";
  }
}

export interface ProbeOptions {
  randomBytes: (length: number) => Uint8Array;
  /** Host-key algorithms to offer; defaults to libssh2's order. */
  hostKeyAlgorithms?: readonly string[];
}

function nameList(names: readonly string[]): Uint8Array {
  return sshString(names.join(","));
}

export function buildKexInit(
  randomBytes: (n: number) => Uint8Array,
  hostKeyAlgorithms: readonly string[],
): Uint8Array {
  return concatBytes([
    new Uint8Array([MSG_KEXINIT]),
    randomBytes(16),
    nameList([...CURVE25519_KEX, ...DH_KEX]),
    nameList(hostKeyAlgorithms),
    nameList(CIPHERS),
    nameList(CIPHERS),
    nameList(MACS),
    nameList(MACS),
    nameList(["none"]),
    nameList(["none"]),
    nameList([]),
    nameList([]),
    new Uint8Array([0]),
    sshUint32(0),
  ]);
}

/** One unencrypted binary packet (RFC 4253 §6): padding of at least 4 to a multiple of 8. */
export function encodePacket(
  payload: Uint8Array,
  randomBytes: (n: number) => Uint8Array,
): Uint8Array {
  let padding = 8 - ((5 + payload.length) % 8);
  if (padding < 4) padding += 8;
  return concatBytes([
    sshUint32(1 + payload.length + padding),
    new Uint8Array([padding]),
    payload,
    randomBytes(padding),
  ]);
}

async function readPacket(reader: BufferedReader): Promise<Uint8Array> {
  const length = new SshReader(await reader.exact(4)).uint32();
  if (length < 5 || length > MAX_PACKET) throw new SshProbeError("Bad SSH packet length");
  const body = await reader.exact(length);
  const padding = body[0];
  if (padding + 1 > body.length) throw new SshProbeError("Bad SSH packet padding");
  return body.subarray(1, body.length - padding);
}

async function readServerVersion(reader: BufferedReader): Promise<string> {
  // Servers may send other lines before the version line (RFC 4253 §4.2).
  for (let i = 0; i < 64; i++) {
    const line = fromUtf8(await reader.until(utf8("\n"), 8192)).replace(/\r?\n$/, "");
    if (line.startsWith("SSH-")) {
      if (!line.startsWith("SSH-2.0-") && !line.startsWith("SSH-1.99-")) {
        throw new SshProbeError(`Unsupported SSH version: ${line}`);
      }
      return line;
    }
  }
  throw new SshProbeError("No SSH version line");
}

function chooseAlgorithm(client: readonly string[], server: readonly string[]): string | null {
  return client.find((name) => server.includes(name)) ?? null;
}

function kexInitPayload(algorithm: string, randomBytes: (n: number) => Uint8Array): Uint8Array {
  if (CURVE25519_KEX.includes(algorithm)) {
    return concatBytes([new Uint8Array([MSG_KEX_INIT]), sshString(randomBytes(32))]);
  }
  // A DH public value e with 1 < e < p - 1: 256 random bytes under a clear top bit sit well
  // inside both groups' range. mpint, positive, so no leading zero is needed.
  const e = randomBytes(256);
  e[0] = (e[0] & 0x3f) | 0x01;
  return concatBytes([new Uint8Array([MSG_KEX_INIT]), sshString(e)]);
}

/** Run the handshake far enough to read the host key, then close the stream. */
export async function probeSshHostKey(
  stream: ByteStream,
  options: ProbeOptions,
): Promise<ProbedHostKey> {
  const hostKeyAlgorithms = options.hostKeyAlgorithms ?? LIBSSH2_HOST_KEY_ORDER;
  const reader = new BufferedReader(stream);
  try {
    await stream.write(utf8("SSH-2.0-paseo_probe\r\n"));
    await readServerVersion(reader);
    await stream.write(
      encodePacket(buildKexInit(options.randomBytes, hostKeyAlgorithms), options.randomBytes),
    );

    let serverHostKeyAlgorithms: string[] | null = null;
    for (;;) {
      const payload = await readPacket(reader);
      const type = payload[0];
      if (type === MSG_IGNORE || type === MSG_DEBUG || type === MSG_UNIMPLEMENTED) continue;
      if (type === MSG_DISCONNECT) {
        const r = new SshReader(payload.subarray(1));
        r.uint32();
        throw new SshProbeError(`Server disconnected: ${r.text()}`);
      }
      if (type === MSG_KEXINIT && serverHostKeyAlgorithms === null) {
        const r = new SshReader(payload.subarray(17));
        const kex = r.nameList();
        serverHostKeyAlgorithms = r.nameList();
        const kexAlgorithm = chooseAlgorithm([...CURVE25519_KEX, ...DH_KEX], kex);
        if (!kexAlgorithm) throw new SshProbeError("No common SSH key exchange");
        if (!chooseAlgorithm(hostKeyAlgorithms, serverHostKeyAlgorithms)) {
          throw new SshProbeError("No common SSH host key type");
        }
        await stream.write(
          encodePacket(kexInitPayload(kexAlgorithm, options.randomBytes), options.randomBytes),
        );
        continue;
      }
      if (type === MSG_KEX_REPLY && serverHostKeyAlgorithms !== null) {
        const blob = new SshReader(payload.subarray(1)).string().slice();
        const keyType = sshKeyType(blob);
        if (!keyType) throw new SshProbeError("Malformed SSH host key");
        const algorithm = chooseAlgorithm(hostKeyAlgorithms, serverHostKeyAlgorithms) ?? keyType;
        return { blob, keyType, algorithm };
      }
      throw new SshProbeError(`Unexpected SSH message ${type}`);
    }
  } finally {
    stream.close();
  }
}
