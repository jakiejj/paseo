import React, { act } from "react";
import type { Root } from "react-dom/client";
import { JSDOM } from "jsdom";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { createRegistriesRoot } from "@/core-actions/testing";
import { subscriptions } from "@/subscriptions/store";
import type { TopicSource, TopicHandlers } from "@/subscriptions/source";
import cleanFixture from "../fixtures/jj/status-clean.json";
import statusFixture from "../fixtures/jj/status.json";
import { workspaceJjSchema, type WorkspaceJj } from "../wire";
import { ChangesPanelView, type ChangesPanelViewProps } from "./changes-panel";
import { FileChecklist, useFilePicker } from "./commit-sheet";
import { useJjWorkspaceActions } from "./workspace-actions";
import { ConflictView } from "./conflict-view";

vi.mock("react-i18next", async (importOriginal) => ({
  ...(await importOriginal<typeof import("react-i18next")>()),
  useTranslation: () => ({
    t: (key: string, options?: { count?: number; agents?: string; bookmark?: string }) => {
      const value = options?.agents ?? options?.bookmark ?? options?.count;
      return value === undefined ? key : `${key}:${value}`;
    },
  }),
}));

// The view takes everything through props; the container's data layer stays out of the test.
const conflictHooks = vi.hoisted(() => ({
  status: vi.fn(),
  push: vi.fn(),
  fetch: vi.fn(),
  error: vi.fn(),
  diff: vi.fn(),
  actions: vi.fn(),
}));

vi.mock("../hooks", () => ({
  useJjDiff: conflictHooks.diff,
  useJjStatus: conflictHooks.status,
  useJjGitActions: () => ({
    push: { mutateAsync: conflictHooks.push },
    fetch: { mutateAsync: conflictHooks.fetch },
  }),
  useJjChangeActions: conflictHooks.actions,
}));
vi.mock("@/components/adaptive-modal-sheet", () => ({
  AdaptiveModalSheet: ({ children }: { children: React.ReactNode }) => children,
}));

vi.mock("@/subscriptions/host-key", () => ({ subscriptionHostKey: (id: string) => id }));
vi.mock("../source", () => ({
  toRustCallError: (error: unknown) => error,
  useRustSource: () => conflictSource,
}));
vi.mock("@/contexts/toast-context", () => ({
  useToast: () => ({ show: vi.fn(), error: conflictHooks.error }),
}));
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
  root = createRegistriesRoot(container);
});

afterEach(() => {
  act(() => root?.unmount());
  root = null;
  vi.useRealTimers();
  vi.unstubAllGlobals();
});

const conflicted = workspaceJjSchema.parse(statusFixture);
const clean = workspaceJjSchema.parse(cleanFixture);
const conflictSource: TopicSource = { call: vi.fn(), subscribe: vi.fn() };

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

describe("ConflictView", () => {
  const destination = { label: "Change on trunk (rebase destination)", text: "trunk content" };
  const rebased = { label: "Local change (rebased revision)", text: "local content" };

  function renderConflict(sides?: Array<{ label: string; text: string }>) {
    const resolve = vi.fn();
    const create = vi.fn();
    conflictHooks.diff.mockReturnValue({
      data: { files: [{ path: "app.txt", conflict: sides ? { sides } : undefined }] },
    });
    conflictHooks.actions.mockReturnValue({
      resolve: { isPending: false, mutate: resolve },
      create: { isPending: false, mutate: create },
    });
    act(() =>
      root?.render(
        <ConflictView
          changeId="conflicted-change"
          onClose={vi.fn()}
          path="app.txt"
          serverId="server"
          source={conflictSource}
          workspaceId="workspace"
        />,
      ),
    );
    return { resolve, create };
  }

  it("shows jj's labels and resolves the first and second sides in order", () => {
    const { resolve } = renderConflict([destination, rebased]);
    expect(byTestId("jj-conflict-side-0")?.textContent).toContain(destination.label);
    expect(byTestId("jj-conflict-side-1")?.textContent).toContain(rebased.label);

    press("jj-conflict-take-0");
    press("jj-conflict-take-1");

    expect(resolve).toHaveBeenNthCalledWith(
      1,
      { change_id: "conflicted-change", path: "app.txt", take: "ours" },
      expect.any(Object),
    );
    expect(resolve).toHaveBeenNthCalledWith(
      2,
      { change_id: "conflicted-change", path: "app.txt", take: "theirs" },
      expect.any(Object),
    );
  });

  it("offers working-copy resolution for a three-sided conflict", () => {
    const { create, resolve } = renderConflict([
      destination,
      rebased,
      { label: "Another side", text: "another version" },
    ]);

    for (const index of [0, 1, 2]) {
      expect(byTestId(`jj-conflict-side-${index}`)).not.toBeNull();
      expect(byTestId(`jj-conflict-take-${index}`)).toBeNull();
    }
    press("jj-conflict-resolve-in-working-copy");
    expect(create).toHaveBeenCalledWith({ parents: ["conflicted-change"] }, expect.any(Object));
    expect(resolve).not.toHaveBeenCalled();
  });

  it("shows no side to take for a file without a conflict", () => {
    renderConflict();

    expect(document.body.textContent).toContain("rustV2.jj.conflict.none");
    expect(byTestId("jj-conflict-side-0")).toBeNull();
    expect(byTestId("jj-conflict-take-0")).toBeNull();
  });
});

it("snapshots on open, follows live status and releases the menu subscription on close", async () => {
  vi.useFakeTimers();
  conflictHooks.fetch.mockResolvedValue({});
  conflictHooks.actions.mockReturnValue({ rebase: {} });
  conflictHooks.status.mockReturnValue({ status: "live", value: clean });
  const close = vi.fn();
  let stream!: TopicHandlers;
  const subscribe = vi
    .mocked(conflictSource.subscribe)
    .mockImplementation((_name, _params, handlers) => {
      stream = handlers;
      return { close };
    });
  function Header() {
    const { actions, onMenuOpenChange } = useJjWorkspaceActions("menu-server", "workspace", null);
    const open = React.useCallback(() => onMenuOpenChange(true), [onMenuOpenChange]);
    const dismiss = React.useCallback(() => onMenuOpenChange(false), [onMenuOpenChange]);
    return (
      <>
        <button type="button" data-testid="open" onClick={open} />
        <button type="button" data-testid="close" onClick={dismiss} />
        {actions.menu
          .filter((item) => !item.disabled)
          .map((item) => item.id)
          .join(",")}
      </>
    );
  }
  act(() => root?.render(<Header />));
  expect(subscribe).not.toHaveBeenCalled();
  act(() => byTestId("open")?.click());
  expect(subscribe.mock.calls[0].slice(0, 2)).toEqual([
    "jj.status",
    { workspace_id: "workspace", include_remotes: true },
  ]);
  expect(document.body.textContent).toBe("");
  act(() =>
    stream.snapshot({ ...clean, action_remotes: { fetch: false, push: [] } }, { resumed: false }),
  );
  expect(document.body.textContent).toBe("commit");
  expect(conflictHooks.fetch).not.toHaveBeenCalled();
  const fetched = { ...clean, files: [], action_remotes: { fetch: true, push: ["fork"] } };
  await act(async () => stream.delta(fetched));
  expect(conflictHooks.fetch).toHaveBeenCalledTimes(1);
  expect(document.body.textContent).toBe("pull");
  act(() => stream.delta({ ...fetched, stack: [{ ...clean.working_copy, parents: ["old"] }] }));
  expect(document.body.textContent).toBe("push,pull,merge-from-base");
  act(() => byTestId("close")?.click());
  expect(close).toHaveBeenCalledTimes(1);
  act(() => byTestId("open")?.click());
  expect(subscribe).toHaveBeenCalledTimes(2);
  expect(document.body.textContent).toBe("");
  act(() => stream.snapshot(fetched, { resumed: false }));
  expect(document.body.textContent).toBe("pull");
  expect(conflictHooks.fetch).toHaveBeenCalledTimes(1);
  act(() => {
    vi.advanceTimersByTime(60_000);
  });
  expect(conflictHooks.fetch).toHaveBeenCalledTimes(1);
  act(() => byTestId("close")?.click());
  act(() => byTestId("open")?.click());
  await act(async () => stream.snapshot(fetched, { resumed: false }));
  expect(conflictHooks.fetch).toHaveBeenCalledTimes(2);
  act(() => subscriptions.setSource("menu-server", null));
  expect(document.body.textContent).toBe("");
});

it("names the default push destination before the bookmark exists and keeps implicit push semantics", async () => {
  vi.useFakeTimers();
  conflictHooks.push.mockResolvedValue({ bookmark: "paseo" });
  conflictHooks.status.mockReturnValue({
    status: "live",
    value: workspaceJjSchema.parse({
      ...clean,
      stack: [clean.working_copy],
      bookmark: undefined,
      push_bookmark: "paseo",
    }),
  });
  conflictHooks.actions.mockReturnValue({ rebase: {} });
  function Header() {
    const { actions } = useJjWorkspaceActions("server", "workspace", null);
    const push = actions.menu.find((item) => item.id === "push");
    return (
      <button type="button" data-testid="push" disabled={push?.disabled} onClick={push?.handler}>
        {push?.label}
      </button>
    );
  }
  act(() => root?.render(<Header />));
  expect(byTestId("push")?.textContent).toBe("rustV2.jj.actions.pushTo:paseo");
  await act(async () => byTestId("push")?.click());
  expect(conflictHooks.push).toHaveBeenCalledWith({});
  act(() => {
    vi.advanceTimersByTime(1000);
  });
});

it("allows Fetch again after the shared success feedback and immediately after an error", async () => {
  vi.useFakeTimers();
  conflictHooks.status.mockReturnValue({ status: "live", value: clean });
  conflictHooks.actions.mockReturnValue({ rebase: {} });
  let finish!: () => void;
  const pending = new Promise<void>((resolve) => {
    finish = resolve;
  });
  conflictHooks.fetch
    .mockReset()
    .mockResolvedValueOnce(pending)
    .mockRejectedValueOnce(new Error("offline"))
    .mockResolvedValueOnce({});
  function Header({ workspaceId, projectId }: { workspaceId: string; projectId: string }) {
    const { actions } = useJjWorkspaceActions("server", workspaceId, null, projectId);
    const fetch = actions.menu.find((item) => item.id === "pull")!;
    return (
      <button
        type="button"
        data-testid={workspaceId}
        disabled={fetch.disabled || fetch.status !== "idle"}
        onClick={fetch.handler}
      >
        {fetch.status}
      </button>
    );
  }
  act(() =>
    root?.render(
      <>
        <Header workspaceId="fetch" projectId="repo" />
        <Header workspaceId="sibling" projectId="repo" />
        <Header workspaceId="other" projectId="other-repo" />
      </>,
    ),
  );
  const button = byTestId("fetch")!;
  act(() => button.click());
  expect(button.textContent).toBe("pending");
  expect(byTestId("sibling")?.textContent).toBe("pending");
  expect(byTestId("other")?.textContent).toBe("idle");
  await act(async () => finish());
  expect(button.textContent).toBe("success");
  act(() => {
    vi.advanceTimersByTime(999);
  });
  expect(button.textContent).toBe("success");
  act(() => {
    vi.advanceTimersByTime(1);
  });
  expect(button.textContent).toBe("idle");
  await act(async () => button.click());
  expect(conflictHooks.error).toHaveBeenCalledTimes(1);
  expect(button.textContent).toBe("idle");
  await act(async () => button.click());
  expect(conflictHooks.fetch).toHaveBeenCalledTimes(3);
  act(() => {
    vi.advanceTimersByTime(1000);
  });
});

function agentName(id: string) {
  return id === "a" ? "Atlas" : id;
}

it("shows live claims without changing the commit selection", () => {
  const file = { path: "src/file", status: "modified", conflict: false };
  function Checklist({ ids }: { ids: string[] }) {
    const { files } = workspaceJjSchema.parse({ ...clean, files: [{ ...file, claimed_by: ids }] });
    const picker = useFilePicker(files);
    return (
      <>
        <FileChecklist files={files} picker={picker} testIDPrefix="pick" agentName={agentName} />
        <span data-testid="selected">{picker.selected.size}</span>
      </>
    );
  }
  const ids = ["a", "agt_b"];
  const released: string[] = [];
  act(() => root?.render(<Checklist ids={ids} />));
  expect(byTestId("pick-src/file")?.textContent).toContain(
    "rustV2.jj.commit.claimedBy:Atlas, agt_b",
  );
  expect(byTestId("selected")?.textContent).toBe("1");
  act(() => byTestId("pick-src/file")?.click());
  act(() => root?.render(<Checklist ids={released} />));
  expect(byTestId("pick-src/file")?.textContent).not.toContain("claimedBy");
  expect(byTestId("selected")?.textContent).toBe("0");
});
