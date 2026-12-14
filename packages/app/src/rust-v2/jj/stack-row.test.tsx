import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { JSDOM } from "jsdom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { Change } from "../wire";
import { CoreRegistriesProvider } from "@/core-actions/testing";
import { StackRow } from "./stack-row";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({ t: (key: string) => key }),
}));

let root: Root | null = null;

beforeEach(() => {
  const dom = new JSDOM("<!doctype html><html><body></body></html>");
  vi.stubGlobal("React", React);
  vi.stubGlobal("IS_REACT_ACT_ENVIRONMENT", true);
  vi.stubGlobal("window", dom.window);
  vi.stubGlobal("document", dom.window.document);
  vi.stubGlobal("HTMLElement", dom.window.HTMLElement);
  vi.stubGlobal("Node", dom.window.Node);
  vi.stubGlobal("navigator", dom.window.navigator);
  const container = document.createElement("div");
  document.body.appendChild(container);
  root = createRoot(container);
});

afterEach(() => {
  act(() => root?.unmount());
  root = null;
  vi.unstubAllGlobals();
});

function change(overrides: Partial<Change> = {}): Change {
  return {
    change_id: "wprnvpnzzooylvwuuvuwvqkzkmrzsrxt",
    short_change_id: "w",
    commit_id: "ebdddd8aaa5b935ca1fa709beb5c39dc11535166",
    parents: ["rormzzqrmzvnwutkpmkwwqtwxmzmkoyp"],
    description: "Update README\n",
    author: { name: "Dev", email: "dev@example.com", at: 0 },
    empty: false,
    conflict: false,
    divergent: false,
    immutable: false,
    conflicted_paths: [],
    bookmarks: [],
    working_copies: [],
    stats: { files: 1, additions: 12, deletions: 3 },
    ...overrides,
  };
}

const ROW = "jj-stack-row-wprnvpnzzooylvwuuvuwvqkzkmrzsrxt";

// The row's menu registers keys while open, which needs the app's registries.
function render(element: React.ReactElement) {
  act(() => root?.render(<CoreRegistriesProvider>{element}</CoreRegistriesProvider>));
}

function byTestId(id: string): HTMLElement | null {
  return document.querySelector(`[data-testid="${id}"]`);
}

function rowText(): string {
  return byTestId(ROW)?.textContent ?? "";
}

describe("StackRow", () => {
  it("prints the change id as jj does, the subject and the diff stat", () => {
    render(<StackRow change={change()} isWorkingCopy={false} />);
    expect(rowText()).toContain("wprnvpnz");
    expect(byTestId(`${ROW}-subject`)?.textContent).toBe("Update README");
    expect(byTestId(`${ROW}-stat`)?.textContent).toBe("+12 −3");
    expect(rowText()).not.toContain("rustV2.jj.row.conflict");
    expect(rowText()).not.toContain("rustV2.jj.row.divergent");
  });

  it("leads with @ for this workspace's working copy and a dot otherwise", () => {
    render(<StackRow change={change()} isWorkingCopy />);
    expect(byTestId(`${ROW}-marker`)?.textContent).toBe("@");
    render(<StackRow change={change()} isWorkingCopy={false} />);
    expect(byTestId(`${ROW}-marker`)?.textContent).toBe("");
  });

  it("badges a conflicted change", () => {
    render(
      <StackRow
        change={change({ conflict: true, conflicted_paths: ["app.txt"] })}
        isWorkingCopy={false}
      />,
    );
    expect(rowText()).toContain("rustV2.jj.row.conflict");
    expect(rowText()).not.toContain("rustV2.jj.row.divergent");
  });

  it("badges a divergent change", () => {
    render(<StackRow change={change({ divergent: true })} isWorkingCopy={false} />);
    expect(rowText()).toContain("rustV2.jj.row.divergent");
    expect(rowText()).not.toContain("rustV2.jj.row.conflict");
  });

  it("shows an empty, undescribed change as such", () => {
    render(
      <StackRow
        change={change({ empty: true, description: "", stats: undefined })}
        isWorkingCopy={false}
      />,
    );
    expect(byTestId(`${ROW}-subject`)?.textContent).toBe("rustV2.jj.row.noDescription");
    expect(byTestId(`${ROW}-stat`)?.textContent).toBe("rustV2.jj.row.empty");
  });

  it("names the other workspace whose working copy the change is", () => {
    render(
      <StackRow
        change={change({ working_copies: ["wsp_alpha"] })}
        isWorkingCopy={false}
        otherWorkspaces={["alpha"]}
      />,
    );
    expect(byTestId(`${ROW}-workspaces`)?.textContent).toBe("alpha");
    expect(byTestId(`${ROW}-marker`)?.textContent).toBe("");
  });

  it("shows bookmark chips", () => {
    render(<StackRow change={change({ bookmarks: ["feature-x"] })} isWorkingCopy={false} />);
    expect(rowText()).toContain("feature-x");
  });

  it("gives the trunk change no kebab and keeps the stat slot", () => {
    render(<StackRow change={change({ immutable: true })} isWorkingCopy={false} isTrunk />);
    expect(byTestId(`${ROW}-kebab`)).toBeNull();
    expect(byTestId(`${ROW}-stat`)).not.toBeNull();
  });

  it("expands to its files on press", () => {
    const onToggle = vi.fn();
    render(
      <StackRow change={change()} isWorkingCopy={false} onToggle={onToggle} expanded={false}>
        <span data-testid="files">files</span>
      </StackRow>,
    );
    expect(byTestId("files")).toBeNull();
    const button = byTestId(ROW)?.querySelector('[role="button"]') as HTMLElement | null;
    act(() => button?.click());
    expect(onToggle).toHaveBeenCalledTimes(1);
    render(
      <StackRow change={change()} isWorkingCopy={false} onToggle={onToggle} expanded>
        <span data-testid="files">files</span>
      </StackRow>,
    );
    expect(byTestId("files")).not.toBeNull();
  });
});
