import { describe, expect, it } from "vitest";
import { pageDaemonConnectionHint } from "./initial-connection";

const page = { isRustAdapter: true, isWeb: true, isElectron: false, isDev: false };

describe("pageDaemonConnectionHint", () => {
  it("connects a Rust-adapter web bundle to the host that served it", () => {
    expect(
      pageDaemonConnectionHint({
        ...page,
        location: { protocol: "http:", hostname: "box.local", port: "7767" },
      }),
    ).toEqual({ listen: "box.local:7767", useTls: false });
  });

  it("keeps the WebSocket host identical to the page host for loopback cookie sign-in", () => {
    expect(
      pageDaemonConnectionHint({
        ...page,
        location: { protocol: "http:", hostname: "127.0.0.1", port: "7767" },
      }),
    ).toEqual({ listen: "127.0.0.1:7767", useTls: false });
  });

  it("uses TLS and the default port for https pages", () => {
    expect(
      pageDaemonConnectionHint({
        ...page,
        location: { protocol: "https:", hostname: "box.tail1234.ts.net", port: "" },
      }),
    ).toEqual({ listen: "box.tail1234.ts.net:443", useTls: true });
  });

  it("keeps an IPv6 host in brackets", () => {
    expect(
      pageDaemonConnectionHint({
        ...page,
        location: { protocol: "http:", hostname: "[::1]", port: "7767" },
      }),
    ).toEqual({ listen: "[::1]:7767", useTls: false });
  });

  it("does nothing outside a Rust-adapter production web bundle", () => {
    const location = { protocol: "http:", hostname: "box.local", port: "7767" };
    expect(pageDaemonConnectionHint({ ...page, isRustAdapter: false, location })).toBeNull();
    expect(pageDaemonConnectionHint({ ...page, isWeb: false, location })).toBeNull();
    expect(pageDaemonConnectionHint({ ...page, isElectron: true, location })).toBeNull();
    expect(pageDaemonConnectionHint({ ...page, isDev: true, location })).toBeNull();
    expect(pageDaemonConnectionHint({ ...page, location: null })).toBeNull();
    expect(
      pageDaemonConnectionHint({
        ...page,
        location: { protocol: "file:", hostname: "", port: "" },
      }),
    ).toBeNull();
  });
});
