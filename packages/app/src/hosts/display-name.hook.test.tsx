/**
 * @vitest-environment jsdom
 */
import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useHostDisplayName, useHostVersionLabel } from "./display-name";

const state = vi.hoisted(() => ({
  profiles: [] as Array<{ serverId: string; label: string }>,
  clusterHosts: [] as Array<{
    serverId: string;
    label: string;
    status: string;
    version?: string | null;
    revision?: string | null;
  }>,
}));

vi.mock("@/runtime/host-runtime", () => ({
  useHosts: () => state.profiles,
  useHostRuntimeIsConnected: () => false,
}));

vi.mock("@/hooks/use-is-local-daemon", () => ({
  useLocalDaemonServerId: () => "hst_local",
}));

vi.mock("@/rust-v2/hooks", () => ({
  useClusterHosts: () => ({ data: state.clusterHosts }),
}));

function Name({ serverId }: { serverId: string }) {
  return <span>{useHostDisplayName(serverId)}</span>;
}

function Version({ serverId }: { serverId: string }) {
  return <span>{useHostVersionLabel(serverId) ?? "none"}</span>;
}

describe("useHostDisplayName", () => {
  let container: HTMLDivElement;
  let root: Root;

  beforeEach(() => {
    (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
    container = document.createElement("div");
    document.body.appendChild(container);
    root = createRoot(container);
  });

  afterEach(() => {
    act(() => root.unmount());
    container.remove();
    state.profiles = [];
    state.clusterHosts = [];
  });

  function render(serverId: string): string {
    act(() => root.render(<Name serverId={serverId} />));
    return container.textContent ?? "";
  }

  function renderVersion(serverId: string): string {
    act(() => root.render(<Version serverId={serverId} />));
    return container.textContent ?? "";
  }

  it("shows the cluster's name over the saved label after a rename", () => {
    state.profiles = [{ serverId: "hst_box", label: "Old name" }];
    state.clusterHosts = [{ serverId: "hst_box", label: "bakery", status: "online" }];
    expect(render("hst_box")).toBe("bakery");
  });

  it("falls back to the saved label, then to the id", () => {
    state.profiles = [{ serverId: "hst_box", label: "Office Mac" }];
    expect(render("hst_box")).toBe("Office Mac");
    expect(render("hst_unknown")).toBe("hst_unknown");
  });

  it("names and versions a routed member renamed after discovery, with no session of its own", () => {
    // The member was discovered as "host" and the cluster now calls it "m1pro".
    state.profiles = [{ serverId: "hst_bc9dd388b16f9594", label: "host" }];
    state.clusterHosts = [
      {
        serverId: "hst_bc9dd388b16f9594",
        label: "m1pro",
        status: "online",
        version: "0.1.0",
        revision: "2c2f7a064",
      },
    ];
    expect(render("hst_bc9dd388b16f9594")).toBe("m1pro");
    expect(renderVersion("hst_bc9dd388b16f9594")).toBe("0.1.0-2c2f7a064");
  });

  it("shows the plain version for a cluster member whose build has no revision", () => {
    state.clusterHosts = [
      { serverId: "hst_box", label: "box", status: "online", version: "0.1.0", revision: null },
    ];
    expect(renderVersion("hst_box")).toBe("0.1.0");
  });
});
