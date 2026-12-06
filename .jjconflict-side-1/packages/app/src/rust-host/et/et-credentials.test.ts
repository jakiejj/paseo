import { generateKeyPairSync } from "node:crypto";
import { describe, expect, it } from "vitest";
import { base64Decode } from "./bytes";
import { parseEtAddress, type EtAddress } from "./et-address";
import {
  checkHostKey,
  deleteToken,
  forgetHostKey,
  generateClientKey,
  getToken,
  importClientKey,
  loadClientKey,
  memorySecretStore,
  pinHostKey,
  setToken,
} from "./et-credentials";

function address(text: string): EtAddress {
  const parsed = parseEtAddress(text);
  if (!parsed.ok) throw new Error(parsed.error);
  return parsed.address;
}

function nodeEd25519() {
  const { privateKey, publicKey } = generateKeyPairSync("ed25519");
  const fromUrl = (s: string | undefined) =>
    base64Decode((s ?? "").replace(/-/g, "+").replace(/_/g, "/"));
  return {
    seed: fromUrl(privateKey.export({ format: "jwk" }).d),
    publicKey: fromUrl(publicKey.export({ format: "jwk" }).x),
  };
}

describe("ET credentials", () => {
  it("generates, reloads and replaces the client key", async () => {
    const store = memorySecretStore();
    expect(await loadClientKey(store)).toBeNull();
    const key = await generateClientKey(store, {
      generate: nodeEd25519,
      comment: "paseo@phone",
      checkInt: 7,
    });
    expect(key.publicKeyLine).toMatch(/^ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI\S+ paseo@phone$/);
    expect((await loadClientKey(store))?.publicKeyLine).toBe(key.publicKeyLine);

    const bad = await importClientKey(store, { privateKey: "nope", passphrase: null });
    expect(bad).toEqual({ ok: false, error: "not_openssh" });
    expect((await loadClientKey(store))?.publicKeyLine).toBe(key.publicKeyLine);
  });

  it("pins host keys per host and SSH port", async () => {
    const store = memorySecretStore();
    const a = address("et://me@Box.lan");
    const blob = new Uint8Array([1, 2, 3]);
    expect(await checkHostKey(store, a, blob)).toBe("unpinned");
    await pinHostKey(store, a, blob);
    expect(await checkHostKey(store, address("et://other@box.lan:2100"), blob)).toBe("match");
    expect(await checkHostKey(store, a, new Uint8Array([9]))).toBe("mismatch");
    expect(await checkHostKey(store, address("et://me@box.lan?ssh=2222"), blob)).toBe("unpinned");
    await forgetHostKey(store, a);
    expect(await checkHostKey(store, a, blob)).toBe("unpinned");
  });

  it("keeps tokens per canonical address", async () => {
    const store = memorySecretStore();
    await setToken(store, address("et://me@h:2022"), "t1");
    expect(await getToken(store, address("et://me@h"))).toBe("t1");
    expect(await getToken(store, address("et://you@h"))).toBeNull();
    await deleteToken(store, address("et://me@h"));
    expect(await getToken(store, address("et://me@h"))).toBeNull();
  });
});
