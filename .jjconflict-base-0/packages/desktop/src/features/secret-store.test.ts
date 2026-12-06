import { mkdtemp, readFile, rm } from "node:fs/promises";
import { tmpdir } from "node:os";
import path from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import { createSecretStore, type SecretCipher } from "./secret-store";

// Reversible stand-in for safeStorage: enough to prove plaintext never reaches the file.
const xor = (bytes: Buffer) => Buffer.from(bytes.map((byte) => byte ^ 0x5a));
const xorCipher: SecretCipher = {
  isAvailable: () => true,
  encrypt: (plain) => xor(Buffer.from(plain, "utf8")),
  decrypt: (cipher) => xor(cipher).toString("utf8"),
};

describe("desktop secret store", () => {
  let dir: string;
  let filePath: string;

  beforeEach(async () => {
    dir = await mkdtemp(path.join(tmpdir(), "paseo-secrets-"));
    filePath = path.join(dir, "secrets.json");
  });

  afterEach(async () => {
    await rm(dir, { recursive: true, force: true });
  });

  it("keeps only ciphertext on disk and reads it back after a restart", async () => {
    const first = createSecretStore({ filePath, cipher: xorCipher });
    await first.set("@paseo:cluster-token:c_1", "psk_secret");
    expect(await readFile(filePath, "utf8")).not.toContain("psk_secret");

    const second = createSecretStore({ filePath, cipher: xorCipher });
    expect(await second.get("@paseo:cluster-token:c_1")).toBe("psk_secret");
    expect(await second.get("missing")).toBeNull();

    await second.delete("@paseo:cluster-token:c_1");
    expect(await second.get("@paseo:cluster-token:c_1")).toBeNull();
  });

  it("refuses to write when OS encryption is unavailable", async () => {
    const store = createSecretStore({
      filePath,
      cipher: { ...xorCipher, isAvailable: () => false },
    });
    await expect(store.set("k", "v")).rejects.toThrow(/unavailable/);
    expect(await store.get("k")).toBeNull();
  });

  it("applies concurrent writes in call order", async () => {
    const store = createSecretStore({ filePath, cipher: xorCipher });
    await Promise.all([store.set("a", "1"), store.set("b", "2"), store.set("a", "3")]);
    expect(await store.get("a")).toBe("3");
    expect(await store.get("b")).toBe("2");
  });
});
