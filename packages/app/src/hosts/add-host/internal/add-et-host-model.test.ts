import { describe, expect, it, vi } from "vitest";
import type { EtClientKey } from "@/rust-host/et/et-credentials";
import { type AddEtHostDeps, type EtHostKeyInfo, openAddEtHostForm } from "./add-et-host-model";

const KEY: EtClientKey = {
  privateKey: "pem",
  passphrase: null,
  info: {
    publicKeyBlob: new Uint8Array([1]),
    keyType: "ssh-ed25519",
    encrypted: false,
    comment: "",
  },
  publicKeyLine: "ssh-ed25519 AAAA phone",
};

function probe(pin: EtHostKeyInfo["pin"]): EtHostKeyInfo {
  return { blob: new Uint8Array([7, 7]), keyType: "ssh-ed25519", fingerprint: "SHA256:abc", pin };
}

function deps(overrides: Partial<AddEtHostDeps> = {}): AddEtHostDeps {
  return {
    loadKey: async () => KEY,
    generateKey: async () => KEY,
    importKey: async () => ({ ok: true, key: KEY }),
    probeHostKey: async () => probe("unpinned"),
    trustHostKey: async () => {},
    connect: async () => ({ serverId: "srv_1" }),
    ...overrides,
  };
}

const flush = () => new Promise((resolve) => setTimeout(resolve, 0));

describe("add et host form", () => {
  it("validates the address and requires a key", async () => {
    const form = openAddEtHostForm(deps({ loadKey: async () => null }), () => {});
    await flush();
    expect(form.getState().key).toEqual({ status: "missing" });

    await form.submit();
    expect(form.getState().error).toEqual({ kind: "addressRequired" });

    form.setAddress("ssh://host");
    await form.submit();
    expect(form.getState().error?.kind).toBe("invalidAddress");

    form.setAddress("et://host");
    await form.submit();
    expect(form.getState().error).toEqual({ kind: "userRequired" });

    form.setAddress("et://me@host");
    await form.submit();
    expect(form.getState().error).toEqual({ kind: "keyRequired" });

    await form.generateKey();
    expect(form.getState().key).toEqual({ status: "ready", publicKeyLine: KEY.publicKeyLine });
  });

  it("starts with an address another form handed over", async () => {
    const form = openAddEtHostForm(deps(), () => {}, "et://jakie@bakery.entercontinuum.ai");
    expect(form.inputs().address).toBe("et://jakie@bakery.entercontinuum.ai");
    expect(openAddEtHostForm(deps(), () => {}).inputs().address).toBe("");
  });

  it("asks before trusting a new host key, then pins it and connects", async () => {
    const trustHostKey = vi.fn(async () => {});
    const connect = vi.fn(async () => ({ serverId: "srv_1" }));
    const saved = vi.fn();
    const form = openAddEtHostForm(deps({ trustHostKey, connect }), saved);
    await flush();
    form.setAddress(" et://me@host:2022 ");
    await form.submit();
    expect(form.getState().phase).toEqual({
      kind: "confirm",
      keyType: "ssh-ed25519",
      fingerprint: "SHA256:abc",
      mismatch: false,
    });
    expect(form.getState().busy).toBe(true);
    expect(connect).not.toHaveBeenCalled();

    await form.trustHostKey();
    expect(trustHostKey).toHaveBeenCalledWith(
      expect.objectContaining({ host: "host", user: "me" }),
      new Uint8Array([7, 7]),
    );
    expect(connect).toHaveBeenCalledWith("et://me@host:2022");
    expect(saved).toHaveBeenCalledWith({ serverId: "srv_1" });
    expect(form.getState().phase).toEqual({ kind: "edit" });
  });

  it("flags a changed host key and does nothing when rejected", async () => {
    const trustHostKey = vi.fn(async () => {});
    const form = openAddEtHostForm(
      deps({ probeHostKey: async () => probe("mismatch"), trustHostKey }),
      () => {},
    );
    await flush();
    form.setAddress("et://me@host");
    await form.submit();
    expect(form.getState().phase).toMatchObject({ kind: "confirm", mismatch: true });
    form.rejectHostKey();
    expect(form.getState().phase).toEqual({ kind: "edit" });
    await form.trustHostKey();
    expect(trustHostKey).not.toHaveBeenCalled();
  });

  it("connects without a prompt when the pinned key matches and reports failures", async () => {
    const form = openAddEtHostForm(
      deps({
        probeHostKey: async () => probe("match"),
        connect: async () => {
          throw new Error("SSH login failed");
        },
      }),
      () => {},
    );
    await flush();
    form.setAddress("et://me@host");
    await form.submit();
    expect(form.getState().phase).toEqual({ kind: "edit" });
    expect(form.getState().error).toEqual({ kind: "connectFailed", detail: "SSH login failed" });
  });

  it("imports a key and keeps the panel open on an import error", async () => {
    const importKey = vi
      .fn<AddEtHostDeps["importKey"]>()
      .mockResolvedValueOnce({ ok: false, error: "passphrase_required" })
      .mockResolvedValueOnce({ ok: true, key: KEY });
    const form = openAddEtHostForm(deps({ loadKey: async () => null, importKey }), () => {});
    await flush();
    form.openImport();
    form.setImportText("-----BEGIN OPENSSH PRIVATE KEY-----");
    await form.submitImport();
    expect(form.getState()).toMatchObject({ importOpen: true, importError: "passphrase_required" });

    form.setImportPassphrase("secret");
    await form.submitImport();
    expect(importKey).toHaveBeenLastCalledWith({
      privateKey: "-----BEGIN OPENSSH PRIVATE KEY-----",
      passphrase: "secret",
    });
    expect(form.getState()).toMatchObject({
      importOpen: false,
      importError: null,
      key: { status: "ready" },
    });
  });
});

describe("add et host form from a paseo-et pairing", () => {
  const pairing = {
    address: "et://jakie@bakery.entercontinuum.ai",
    hostKeyBlob: new Uint8Array([7, 7]),
    hostKeyLine: "ssh-ed25519 AAAA",
  };

  it("prefills the address, generates a key when none exists, and pins the QR key without a prompt", async () => {
    const generateKey = vi.fn(async () => KEY);
    const trustHostKey = vi.fn(async () => {});
    const connect = vi.fn(async () => ({ serverId: "srv_9" }));
    const onSaved = vi.fn();
    const form = openAddEtHostForm(
      deps({
        loadKey: async () => null,
        generateKey,
        probeHostKey: async () => probe("unpinned"),
        trustHostKey,
        connect,
      }),
      onSaved,
      "",
      pairing,
    );
    await flush();
    expect(form.inputs().address).toBe(pairing.address);
    expect(generateKey).toHaveBeenCalledTimes(1);
    expect(form.getState().key).toEqual({ status: "ready", publicKeyLine: KEY.publicKeyLine });

    await form.submit();
    expect(trustHostKey).toHaveBeenCalledWith(
      expect.objectContaining({ host: "bakery.entercontinuum.ai" }),
      probe("unpinned").blob,
    );
    expect(connect).toHaveBeenCalledWith(pairing.address);
    expect(form.getState().phase).toEqual({ kind: "edit" });
    expect(onSaved).toHaveBeenCalledWith({ serverId: "srv_9" });
  });

  it("refuses a host key that differs from the QR code, and connects nothing", async () => {
    const connect = vi.fn(async () => ({ serverId: "srv_x" }));
    const trustHostKey = vi.fn(async () => {});
    const form = openAddEtHostForm(
      deps({
        probeHostKey: async () => ({ ...probe("unpinned"), blob: new Uint8Array([9, 9]) }),
        trustHostKey,
        connect,
      }),
      () => {},
      "",
      pairing,
    );
    await flush();
    await form.submit();
    expect(form.getState().error).toEqual({ kind: "hostKeyMismatch" });
    expect(form.getState().phase).toEqual({ kind: "edit" });
    expect(trustHostKey).not.toHaveBeenCalled();
    expect(connect).not.toHaveBeenCalled();
  });
});
