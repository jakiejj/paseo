import { describe, expect, it } from "vitest";
import {
  etHostKeyPinKey,
  etWebSocketUrl,
  formatEtAddress,
  isEtAddress,
  normalizeEtAddress,
  parseEtAddress,
  type EtAddress,
} from "./et-address";
import {
  deviceTokenName,
  isValidTokenName,
  parseTokenIssueOutput,
  tokenIssueCommand,
} from "./token-issue";

function parse(input: string): EtAddress {
  const result = parseEtAddress(input);
  if (!result.ok) throw new Error(result.error);
  return result.address;
}

// Cases from rust/crates/cluster/src/et.rs so the two parsers stay in step.
describe("parseEtAddress", () => {
  it("parses addresses like the Rust parser", () => {
    const a = parse("et://alice@box.lan");
    expect(a).toEqual({
      user: "alice",
      host: "box.lan",
      etPort: 2022,
      sshPort: 22,
      daemonPort: 7767,
    });
    expect(formatEtAddress(a)).toBe("et://alice@box.lan");
    expect(etWebSocketUrl(a)).toBe("ws://127.0.0.1:7767/ws");

    const b = parse(" ET://box:2023/ws?ssh=2222&port=9000 ");
    expect([b.user, b.etPort, b.sshPort, b.daemonPort]).toEqual([null, 2023, 2222, 9000]);
    expect(formatEtAddress(b)).toBe("et://box:2023?ssh=2222&port=9000");

    const c = parse("et://u@[fe80::1]:2100");
    expect([c.host, c.etPort]).toEqual(["fe80::1", 2100]);
    expect(formatEtAddress(c)).toBe("et://u@[fe80::1]:2100");
    expect(parse("et://10.0.0.2/").host).toBe("10.0.0.2");
    for (const s of ["et://a@h", "et://h:1?ssh=2", "et://[::1]?port=3"]) {
      expect(formatEtAddress(parse(s))).toBe(s);
    }
  });

  it("rejects bad addresses", () => {
    for (const bad of [
      "ws://h:1",
      "et://",
      "et://@h",
      "et://h:0",
      "et://h:x",
      "et://h:70000",
      "et://fe80::1",
      "et://[::1",
      "et://h/other",
      "et://h?bogus=1",
      "et://h?ssh=0",
      "et://a b@h",
      "et://h h",
    ]) {
      expect(parseEtAddress(bad).ok, bad).toBe(false);
    }
  });

  it("normalizes and keys pins", () => {
    expect(isEtAddress(" Et://x")).toBe(true);
    expect(normalizeEtAddress("et://me@h:2022?ssh=22&port=7767")).toBe("et://me@h");
    expect(normalizeEtAddress("nope")).toBeNull();
    expect(etHostKeyPinKey(parse("et://h"))).toBe("h");
    expect(etHostKeyPinKey(parse("et://h?ssh=2222"))).toBe("[h]:2222");
  });
});

describe("token issue", () => {
  it("builds the same command as the CLI", () => {
    expect(tokenIssueCommand("phone-1")).toBe(
      `sh -lc 'PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH" exec paseo token issue --json --name phone-1'`,
    );
    for (const bad of ["", "a b", "x'y", "$(id)", "a;b"]) {
      expect(() => tokenIssueCommand(bad)).toThrow();
    }
  });

  it("parses the output after shell noise", () => {
    expect(parseTokenIssueOutput('motd\n{\n  "token": "x"\n}\n')).toBe("x");
    expect(parseTokenIssueOutput('motd\n{"token":"pt_abc","info":{"name":"a}"}}\n')).toBe("pt_abc");
    expect(parseTokenIssueOutput("no json")).toBeNull();
  });

  it("names a device token inside the allowed alphabet", () => {
    const name = deviceTokenName("Mo's iPhone", () => 0.5);
    expect(name).toBe("Mo-s-iPhone-80000000");
    expect(isValidTokenName(name)).toBe(true);
  });
});
