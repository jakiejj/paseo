import { describe, expect, it, vi } from "vitest";
import { connectionFromListen } from "@/types/host-connection";
import { buildDaemonWebSocketUrl } from "@/utils/daemon-endpoints";
import {
  pageDaemonConnectionHint,
  pageDaemonDialEndpoint,
  rustDesktopClientConfig,
} from "./initial-connection";

const page = { isRustAdapter: true, isWeb: true, isElectron: false, isDev: false };

describe("rustDesktopClientConfig", () => {
  it("asks RS desktop main again on reconnect and leaves owner IPC and routed hosts alone", async () => {
    const invoke = vi.fn().mockResolvedValueOnce("first").mockResolvedValueOnce("next");
    const direct = { id: "tcp", type: "directTcp", endpoint: "localhost:7767" } as const;
    expect(rustDesktopClientConfig(direct, false, invoke)).toEqual({});
    expect(
      rustDesktopClientConfig({ type: "routed", id: "r", originServerId: "origin" }, true, invoke),
    ).toEqual({});
    expect(
      rustDesktopClientConfig(
        { type: "directSocket", id: "ipc", path: "/tmp/owner.sock" },
        true,
        invoke,
      ),
    ).toEqual({});
    const config = rustDesktopClientConfig(direct, true, invoke);
    expect(invoke).not.toHaveBeenCalled();
    expect(await config.localCredential?.()).toBe("first");
    expect(await config.localCredential?.()).toBe("next");
    expect(invoke).toHaveBeenCalledWith("desktop_local_credential", { listen: direct.endpoint });
  });
});

describe("pageDaemonConnectionHint", () => {
  it("connects a Rust-adapter web bundle to the host that served it", () => {
    expect(
      pageDaemonConnectionHint({
        ...page,
        location: { protocol: "http:", hostname: "box.local", port: "7767" },
      }),
    ).toEqual({ listen: "box.local:7767", useTls: false });
  });

  it.each(["127.0.0.1", "[::1]"])(
    "dials %s for cookie sign-in after endpoint normalization",
    (hostname) => {
      const hint = pageDaemonConnectionHint({
        ...page,
        location: { protocol: "http:", hostname, port: "49621" },
      });
      const connection = connectionFromListen(hint!.listen);
      expect(connection).toEqual({
        id: "direct:localhost:49621",
        type: "directTcp",
        endpoint: "localhost:49621",
      });
      if (connection?.type !== "directTcp") throw new Error("Expected a direct TCP connection");
      const endpoint = pageDaemonDialEndpoint(connection.endpoint, false, hint);
      expect(buildDaemonWebSocketUrl(endpoint, { useTls: false })).toBe(
        `ws://${hostname}:49621/ws`,
      );
      expect(pageDaemonDialEndpoint(connection.endpoint, false, null)).toBe("localhost:49621");
      expect(pageDaemonDialEndpoint("localhost:49622", false, hint)).toBe("localhost:49622");
      expect(pageDaemonDialEndpoint(connection.endpoint, true, hint)).toBe("localhost:49621");
    },
  );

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
