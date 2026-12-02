import { execFileSync } from "node:child_process";
import { createHash, generateKeyPairSync } from "node:crypto";
import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterAll, describe, expect, it } from "vitest";
import { base64Decode, base64Encode } from "./bytes";
import {
  ed25519PublicKeyBlob,
  encodeEd25519PrivateKey,
  formatPublicKeyLine,
  formatSha256Fingerprint,
  parseOpenSshPrivateKey,
  sshKeyType,
} from "./ssh-keys";

const dir = mkdtempSync(join(tmpdir(), "paseo-et-keys-"));
afterAll(() => rmSync(dir, { recursive: true, force: true }));

function hasSshKeygen(): boolean {
  try {
    execFileSync("ssh-keygen", ["-?"], { stdio: "ignore" });
    return true;
  } catch (error) {
    return (error as { status?: number }).status !== undefined;
  }
}

function nodeEd25519(): { seed: Uint8Array; publicKey: Uint8Array } {
  const { privateKey, publicKey } = generateKeyPairSync("ed25519");
  const priv = privateKey.export({ format: "jwk" });
  const pub = publicKey.export({ format: "jwk" });
  const fromUrl = (s: string) => base64Decode(s.replace(/-/g, "+").replace(/_/g, "/"));
  return { seed: fromUrl(priv.d ?? ""), publicKey: fromUrl(pub.x ?? "") };
}

describe("base64", () => {
  it("round-trips every length", () => {
    for (let n = 0; n < 20; n++) {
      const bytes = Uint8Array.from({ length: n }, (_, i) => (i * 37 + n) & 0xff);
      expect(base64Encode(bytes)).toBe(Buffer.from(bytes).toString("base64"));
      expect(Array.from(base64Decode(base64Encode(bytes)))).toEqual(Array.from(bytes));
      expect(Array.from(base64Decode(base64Encode(bytes, false)))).toEqual(Array.from(bytes));
    }
  });
});

describe.runIf(hasSshKeygen())("OpenSSH ed25519 keys", () => {
  it("writes a private key ssh-keygen reads, with the same public key and fingerprint", () => {
    const { seed, publicKey } = nodeEd25519();
    const pem = encodeEd25519PrivateKey({
      seed,
      publicKey,
      comment: "paseo-phone",
      checkInt: 0x1234abcd,
    });
    const path = join(dir, "generated");
    writeFileSync(path, pem, { mode: 0o600 });
    const blob = ed25519PublicKeyBlob(publicKey);
    const line = formatPublicKeyLine(blob, "paseo-phone");
    expect(execFileSync("ssh-keygen", ["-y", "-f", path]).toString().trim()).toBe(line);
    const fingerprint = formatSha256Fingerprint(createHash("sha256").update(blob).digest());
    expect(execFileSync("ssh-keygen", ["-l", "-f", path]).toString()).toContain(fingerprint);
    const parsed = parseOpenSshPrivateKey(pem);
    expect(parsed).toMatchObject({
      ok: true,
      key: { keyType: "ssh-ed25519", encrypted: false, comment: "paseo-phone" },
    });
  });

  it("reads the public half of ssh-keygen keys, encrypted or not", () => {
    for (const [type, passphrase] of [
      ["ed25519", ""],
      ["ecdsa", ""],
      ["rsa", "secret"],
    ] as const) {
      const path = join(dir, `kg-${type}`);
      execFileSync("ssh-keygen", ["-q", "-t", type, "-N", passphrase, "-C", "c1", "-f", path]);
      const parsed = parseOpenSshPrivateKey(readFileSync(path, "utf8"));
      if (!parsed.ok) throw new Error(parsed.error);
      const pubLine = readFileSync(`${path}.pub`, "utf8").trim().split(" ");
      expect(base64Encode(parsed.key.publicKeyBlob)).toBe(pubLine[1]);
      expect(parsed.key.keyType).toBe(pubLine[0]);
      expect(parsed.key.encrypted).toBe(passphrase !== "");
      expect(parsed.key.comment).toBe(passphrase === "" ? "c1" : null);
    }
  });
});

describe("parseOpenSshPrivateKey", () => {
  it("rejects other formats", () => {
    expect(
      parseOpenSshPrivateKey(
        "-----BEGIN RSA PRIVATE KEY-----\nAAAA\n-----END RSA PRIVATE KEY-----",
      ),
    ).toEqual({
      ok: false,
      error: "not_openssh",
    });
    expect(
      parseOpenSshPrivateKey(
        "-----BEGIN OPENSSH PRIVATE KEY-----\nAAAA\n-----END OPENSSH PRIVATE KEY-----",
      ),
    ).toEqual({ ok: false, error: "malformed" });
  });

  it("names key types", () => {
    expect(sshKeyType(ed25519PublicKeyBlob(new Uint8Array(32)))).toBe("ssh-ed25519");
    expect(sshKeyType(new Uint8Array([0, 0]))).toBeNull();
  });
});
