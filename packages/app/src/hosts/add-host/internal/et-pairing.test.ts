import { describe, expect, it } from "vitest";
import { base64Encode } from "@/rust-host/et/bytes";
import { isEtPairingLink, parseEtPairingLink } from "./et-pairing";

const KEY_BODY = base64Encode(
  new Uint8Array([
    0,
    0,
    0,
    11,
    ...new TextEncoder().encode("ssh-ed25519"),
    0,
    0,
    0,
    32,
    ...Array.from({ length: 32 }, () => 7),
  ]),
);
const ADDRESS = "et://jakie@bakery.entercontinuum.ai";

function link(params: Record<string, string>): string {
  return `paseo-et://pair?${Object.entries(params)
    .map(([k, v]) => `${k}=${encodeURIComponent(v)}`)
    .join("&")}`;
}

const VALID = { v: "1", address: ADDRESS, host_key: `ssh-ed25519 ${KEY_BODY}` };

describe("parseEtPairingLink", () => {
  it("reads address and pins the host key blob", () => {
    const result = parseEtPairingLink(link(VALID));
    expect(result.ok).toBe(true);
    if (!result.ok) return;
    expect(result.pairing.address).toBe(ADDRESS);
    expect(result.pairing.hostKeyLine).toBe(`ssh-ed25519 ${KEY_BODY}`);
    expect(result.pairing.hostKeyBlob.length).toBe(51);
    expect(isEtPairingLink(link(VALID))).toBe(true);
  });

  it("rejects a wrong or missing version and unknown or repeated parameters", () => {
    for (const params of [
      { ...VALID, v: "2" },
      { address: ADDRESS, host_key: VALID.host_key },
      { ...VALID, extra: "1" },
    ]) {
      expect(parseEtPairingLink(link(params)).ok).toBe(false);
    }
    const repeated = `${link(VALID)}&address=${encodeURIComponent(ADDRESS)}`;
    expect(parseEtPairingLink(repeated).ok).toBe(false);
  });

  it("rejects a missing, malformed or non-Ed25519 host key", () => {
    const bad = [
      { ...VALID, host_key: "" },
      { ...VALID, host_key: undefined },
      { ...VALID, host_key: `ssh-ed25519 ${KEY_BODY} root@bakery` },
      { ...VALID, host_key: "ssh-rsa AAAAB3NzaC1yc2E=" },
      { ...VALID, host_key: "ssh-ed25519 !!!" },
      { ...VALID, host_key: "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIA==" },
    ];
    for (const params of bad) {
      const entries = Object.fromEntries(
        Object.entries(params).filter(([, v]) => v !== undefined),
      ) as Record<string, string>;
      if (params.host_key === undefined) delete entries.host_key;
      const result = parseEtPairingLink(link(entries));
      expect(result.ok, JSON.stringify(params)).toBe(false);
    }
  });

  it("rejects an address without a user, with an IP, or with a path", () => {
    for (const address of [
      "et://bakery.entercontinuum.ai",
      "et://jakie@203.0.113.9",
      "et://jakie@[2001:db8::1]",
      "et://jakie@bakery.entercontinuum.ai/ws/x",
      "https://bakery.entercontinuum.ai",
    ]) {
      expect(parseEtPairingLink(link({ ...VALID, address })).ok, address).toBe(false);
    }
  });

  it("does not treat other links as pairing codes", () => {
    expect(isEtPairingLink("tcp://host:1?password=x")).toBe(false);
    expect(parseEtPairingLink("tcp://host:1").ok).toBe(false);
  });
});
