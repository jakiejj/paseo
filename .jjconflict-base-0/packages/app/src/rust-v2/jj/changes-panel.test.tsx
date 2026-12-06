import React, { act } from "react";
import { createRoot, type Root } from "react-dom/client";
import { JSDOM } from "jsdom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import cleanFixture from "../fixtures/jj/status-clean.json";
import statusFixture from "../fixtures/jj/status.json";
import { workspaceJjSchema, type WorkspaceJj } from "../wire";
import { ChangesPanelView, type ChangesPanelViewProps } from "./changes-panel";

vi.mock("react-i18next", () => ({
  useTranslation: () => ({
    t: (key: string, options?: { count?: number }) =>
      options?.count === undefined ? key : `${key}:${options.count}`,
  }),
}));

// The view takes everything through props; the container's data layer stays out of the test.
vi.mock("../hooks", () => ({}));
vi.mock("../use-topic", () => ({ topicValue: () => null }));
vi.mock("../source", () => ({
  toRustCallError: (error: unknown) => error,
  useRustSource: () => null,
}));
vi.mock("@/contexts/toast-context", () => ({ useToast: () => ({}) }));
vi.mock("@/utils/confirm-dialog", () => ({ confirmDialog: vi.fn() }));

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

const conflicted = workspaceJjSchema.parse(statusFixture);
const clean = workspaceJjSchema.parse(cleanFixture);

function render(status: WorkspaceJj, overrides: Partial<ChangesPanelViewProps> = {}) {
  const props: ChangesPanelViewProps = {
    status,
    workspaceNames: new Map([["wsp_alpha", "alpha"]]),
    expanded: new Set(),
    onToggleChange: vi.fn(),
    onChangeAction: vi.fn(),
    onOpenFile: vi.fn(),
    onRestoreFile: vi.fn(),
    onCommit: vi.fn(),
    onRebase: vi.fn(),
    onSquashResolution: vi.fn(),
    renderChangeFiles: () => null,
    ...overrides,
  };
  act(() => root?.render(<ChangesPanelView {...props} />));
  return props;
}

function byTestId(id: string): HTMLElement | null {
  return document.querySelector(`[data-testid="${id}"]`);
}

function press(id: string) {
  const node = byTestId(id);
  const target = (
    node?.getAttribute("role") === "button" ? node : node?.querySelector('[role="button"]')
  ) as HTMLElement | null;
  act(() => target?.click());
}

describe("ChangesPanelView", () => {
  it("heads the panel with the workspace bookmark and the change count", () => {
    render(conflicted);
    expect(byTestId("jj-panel-bookmark")?.textContent).toBe("feature-x");
    expect(byTestId("jj-panel-header")?.textContent).toContain("rustV2.jj.panel.changeCount:3");
    expect(byTestId("jj-trunk-moved")).toBeNull();
  });

  it("reads Not pushed before the workspace has a bookmark", () => {
    render(clean);
    expect(byTestId("jj-panel-bookmark")?.textContent).toBe("rustV2.jj.panel.notPushed");
  });

  it("warns once about conflicted changes and offers Show", () => {
    const props = render(conflicted);
    const alert = byTestId("jj-conflicts-alert");
    expect(alert?.textContent).toContain("rustV2.jj.panel.conflicts:3");
    press("jj-conflicts-show");
    // Show expands the oldest conflicted change, the bottom of the stack.
    expect(props.onToggleChange).toHaveBeenCalledWith(
      expect.objectContaining({ change_id: "rormzzqrmzvnwutkpmkwwqtwxmzmkoyp" }),
    );
  });

  it("has no alert when nothing conflicts", () => {
    render(clean);
    expect(byTestId("jj-conflicts-alert")).toBeNull();
  });

  it("lists the working copy's files and opens one on press", () => {
    const props = render(conflicted);
    press("jj-file-wip.txt");
    expect(props.onOpenFile).toHaveBeenCalledWith(expect.objectContaining({ path: "wip.txt" }));
    expect(byTestId("jj-no-changes")).toBeNull();
  });

  it("says No changes and disables Commit when the working copy is clean", () => {
    const props = render({ ...clean, files: [] });
    expect(byTestId("jj-no-changes")?.textContent).toBe("rustV2.jj.panel.noChanges");
    press("jj-commit");
    expect(props.onCommit).not.toHaveBeenCalled();
  });

  it("lists the stack newest first, from @ down to trunk", () => {
    render(conflicted);
    const rows = [...document.querySelectorAll('[data-testid^="jj-stack-row-"]')]
      .map((node) => node.getAttribute("data-testid") ?? "")
      .filter((id) => /^jj-stack-row-[a-z]+$/.test(id));
    expect(rows).toEqual([
      "jj-stack-row-oxuwzxqwxrrkuqlmrzvvywpvqltqknxt",
      "jj-stack-row-wprnvpnzzooylvwuuvuwvqkzkmrzsrxt",
      "jj-stack-row-rormzzqrmzvnwutkpmkwwqtwxmzmkoyp",
      "jj-stack-row-pzxqoyypskunutvwmstwsqqmrxtvwqln",
    ]);
    expect(byTestId("jj-stack-row-oxuwzxqwxrrkuqlmrzvvywpvqltqknxt-marker")?.textContent).toBe("@");
  });

  it("offers Rebase when trunk moved", () => {
    const moved = { ...clean, working_copy: { ...clean.working_copy, parents: ["old-trunk"] } };
    const props = render(moved);
    expect(byTestId("jj-trunk-moved")).not.toBeNull();
    press("jj-rebase");
    expect(props.onRebase).toHaveBeenCalledTimes(1);
  });

  it("offers Squash resolution once @ resolves its conflicted parent", () => {
    const parent = conflicted.stack[0];
    if (!parent) throw new Error("fixture has a stack");
    const resolving: WorkspaceJj = {
      ...conflicted,
      working_copy: { ...conflicted.working_copy, conflict: false, conflicted_paths: [] },
      conflicts: conflicted.conflicts.filter(
        (conflict) => conflict.change_id !== conflicted.working_copy.change_id,
      ),
    };
    const props = render(resolving);
    press("jj-squash-resolution");
    expect(props.onSquashResolution).toHaveBeenCalledTimes(1);
  });

  it("names another workspace's working copy on its row", () => {
    const [top, ...rest] = conflicted.stack;
    if (!top) throw new Error("fixture has a stack");
    render({ ...conflicted, stack: [{ ...top, working_copies: ["wsp_alpha"] }, ...rest] });
    expect(byTestId("jj-stack-row-wprnvpnzzooylvwuuvuwvqkzkmrzsrxt-workspaces")?.textContent).toBe(
      "alpha",
    );
  });
});
