// SSH key formats for the ET client key and pinned host keys: the OpenSSH private key container
// (PROTOCOL.key, "openssh-key-v1"), public key lines, and SHA256 fingerprints. Key generation and
// signing stay native (see paseo-et-tunnel); this file only encodes and inspects.

import {
  SshReader,
  base64Decode,
  base64Encode,
  concatBytes,
  fromUtf8,
  sshString,
  sshUint32,
  utf8,
} from "./bytes";

const AUTH_MAGIC = utf8("openssh-key-v1\0");
const PEM_BEGIN = "-----BEGIN OPENSSH PRIVATE KEY-----";
const PEM_END = "-----END OPENSSH PRIVATE KEY-----";

export function ed25519PublicKeyBlob(publicKey: Uint8Array): Uint8Array {
  if (publicKey.length !== 32) throw new Error("ed25519 public key must be 32 bytes");
  return concatBytes([sshString("ssh-ed25519"), sshString(publicKey)]);
}

/** The key type named at the start of an SSH public key blob, e.g. `ssh-ed25519`. */
export function sshKeyType(blob: Uint8Array): string | null {
  try {
    const type = new SshReader(blob).text();
    return /^[\x21-\x7e]{1,64}$/.test(type) ? type : null;
  } catch {
    return null;
  }
}

/** `type AAAA… comment`, the authorized_keys line. */
export function formatPublicKeyLine(blob: Uint8Array, comment?: string): string {
  const type = sshKeyType(blob) ?? "unknown";
  const line = `${type} ${base64Encode(blob)}`;
  return comment ? `${line} ${comment}` : line;
}

/** `SHA256:<base64, no padding>` from the SHA-256 digest of a key blob, as `ssh-keygen -l`. */
export function formatSha256Fingerprint(digest: Uint8Array): string {
  return `SHA256:${base64Encode(digest, false)}`;
}

function wrapPem(body: Uint8Array): string {
  const b64 = base64Encode(body);
  const lines: string[] = [];
  for (let i = 0; i < b64.length; i += 70) lines.push(b64.slice(i, i + 70));
  return `${PEM_BEGIN}\n${lines.join("\n")}\n${PEM_END}\n`;
}

/**
 * An unencrypted OpenSSH private key file for an ed25519 key. `checkInt` fills the two equal
 * check words (any value works for an unencrypted key; pass random bits to match ssh-keygen).
 */
export function encodeEd25519PrivateKey(input: {
  seed: Uint8Array;
  publicKey: Uint8Array;
  comment: string;
  checkInt: number;
}): string {
  if (input.seed.length !== 32) throw new Error("ed25519 seed must be 32 bytes");
  const blob = ed25519PublicKeyBlob(input.publicKey);
  const unpadded = concatBytes([
    sshUint32(input.checkInt),
    sshUint32(input.checkInt),
    sshString("ssh-ed25519"),
    sshString(input.publicKey),
    sshString(concatBytes([input.seed, input.publicKey])),
    sshString(input.comment),
  ]);
  const padLength = (8 - (unpadded.length % 8)) % 8;
  const padding = new Uint8Array(padLength);
  for (let i = 0; i < padLength; i++) padding[i] = i + 1;
  const body = concatBytes([
    AUTH_MAGIC,
    sshString("none"),
    sshString("none"),
    sshString(new Uint8Array(0)),
    sshUint32(1),
    sshString(blob),
    sshString(concatBytes([unpadded, padding])),
  ]);
  return wrapPem(body);
}

export interface ParsedPrivateKey {
  /** Public key blob, read from the cleartext header. */
  publicKeyBlob: Uint8Array;
  keyType: string;
  /** True when the private section is encrypted and needs a passphrase. */
  encrypted: boolean;
  /** Comment, only readable when not encrypted. */
  comment: string | null;
}

export type ParsePrivateKeyResult =
  | { ok: true; key: ParsedPrivateKey }
  | { ok: false; error: "not_openssh" | "malformed" | "multiple_keys" };

/**
 * Read the public half of an OpenSSH private key file. Only the OpenSSH container is accepted
 * (what `ssh-keygen` writes since 7.8); a PKCS#1/PKCS#8 PEM must be converted with
 * `ssh-keygen -p -f key` first.
 */
export function parseOpenSshPrivateKey(text: string): ParsePrivateKeyResult {
  const trimmed = text.trim();
  const begin = trimmed.indexOf(PEM_BEGIN);
  const end = trimmed.indexOf(PEM_END);
  if (begin < 0 || end < begin) return { ok: false, error: "not_openssh" };
  let body: Uint8Array;
  try {
    body = base64Decode(trimmed.slice(begin + PEM_BEGIN.length, end));
  } catch {
    return { ok: false, error: "malformed" };
  }
  try {
    const reader = new SshReader(body);
    const magic = reader.raw(AUTH_MAGIC.length);
    if (fromUtf8(magic) !== fromUtf8(AUTH_MAGIC)) return { ok: false, error: "malformed" };
    const cipher = reader.text();
    reader.text(); // kdf name
    reader.string(); // kdf options
    const count = reader.uint32();
    if (count !== 1) return { ok: false, error: "multiple_keys" };
    const publicKeyBlob = reader.string();
    const keyType = sshKeyType(publicKeyBlob);
    if (!keyType) return { ok: false, error: "malformed" };
    const privateSection = reader.string();
    const encrypted = cipher !== "none";
    let comment: string | null = null;
    if (!encrypted) {
      const priv = new SshReader(privateSection);
      const check1 = priv.uint32();
      const check2 = priv.uint32();
      if (check1 !== check2) return { ok: false, error: "malformed" };
      comment = readPrivateKeyComment(priv, keyType);
    }
    return { ok: true, key: { publicKeyBlob: publicKeyBlob.slice(), keyType, encrypted, comment } };
  } catch {
    return { ok: false, error: "malformed" };
  }
}

// Field counts after the type string, per PROTOCOL.key / sshkey.c private serialization.
const PRIVATE_FIELD_COUNTS: Record<string, number> = {
  "ssh-ed25519": 2,
  "ssh-rsa": 6,
  "ecdsa-sha2-nistp256": 3,
  "ecdsa-sha2-nistp384": 3,
  "ecdsa-sha2-nistp521": 3,
};

function readPrivateKeyComment(reader: SshReader, keyType: string): string | null {
  const fields = PRIVATE_FIELD_COUNTS[keyType];
  if (fields === undefined) return null;
  reader.text();
  for (let i = 0; i < fields; i++) reader.string();
  return reader.text();
}
