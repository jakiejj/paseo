/**
 * @vitest-environment jsdom
 */
import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { useHostDisplayName } from "./display-name";

const state = vi.hoisted(() => ({
  profiles: [] as Array<{ serverId: string; label: string }>,
  clusterHosts: [] as Array<{ serverId: string; label: string }>,
}));

vi.mock("@/runtime/host-runtime", () => ({
  useHosts: () => state.profiles,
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

  it("shows the cluster's name over the saved label after a rename", () => {
    state.profiles = [{ serverId: "hst_box", label: "Old name" }];
    state.clusterHosts = [{ serverId: "hst_box", label: "bakery" }];
    expect(render("hst_box")).toBe("bakery");
  });

  it("falls back to the saved label, then to the id", () => {
    state.profiles = [{ serverId: "hst_box", label: "Office Mac" }];
    expect(render("hst_box")).toBe("Office Mac");
    expect(render("hst_unknown")).toBe("hst_unknown");
  });
});
