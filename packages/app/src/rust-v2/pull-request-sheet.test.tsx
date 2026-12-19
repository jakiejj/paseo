// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, render, renderHook, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import type { ForgeStatus } from "./wire";
import { PullRequestSheet } from "./pull-request-sheet";
import { subscriptions } from "@/subscriptions/store";
import type { TopicHandlers, TopicSource } from "@/subscriptions/source";
import { usePrDetails, useRustHostCapabilities } from "./hooks";

vi.mock("@/runtime/host-runtime", () => ({ useHostRuntimeClient: () => null }));
vi.mock("@/rust-host/client", () => ({ getRustHostClient: () => null }));

vi.mock("@/utils/confirm-dialog", () => ({ confirmDialog: vi.fn() }));
vi.mock("@/components/ui/external-link", () => ({ ExternalLink: vi.fn() }));
vi.mock("@/components/ui/segmented-control", () => ({ SegmentedControl: vi.fn() }));
vi.mock("@/components/ui/button", () => ({
  Button: ({ children }: { children: React.ReactNode }) => (
    <button type="button">{children}</button>
  ),
}));
vi.mock("@/subscriptions/host-key", () => ({ subscriptionHostKey: (id: string) => id }));
vi.mock("@/components/adaptive-modal-sheet", () => ({
  AdaptiveModalSheet: ({ children }: { children: React.ReactNode }) => children,
}));
vi.mock("@/components/settings", () => ({
  SettingsSwitch: ({ label }: { label: string }) => label,
}));
vi.mock("@/stores/session-store-hooks", () => ({ useWorkspaceFields: () => false }));
vi.mock("@/contexts/toast-context", () => ({
  useToast: () => ({ show: vi.fn(), error: vi.fn() }),
}));
vi.mock("react-i18next", async (importOriginal) => ({
  ...(await importOriginal<typeof import("react-i18next")>()),
  useTranslation: () => ({ t: (key: string) => key }),
}));

function forgeSubscription() {
  let stream!: TopicHandlers;
  const source: TopicSource = {
    call: vi.fn(),
    subscribe: (topic, params, handlers) => {
      expect([topic, params]).toEqual(["forge.status", { workspace: "w" }]);
      stream = handlers;
      return { close: vi.fn() };
    },
  };
  return { source, stream: () => stream };
}

it.each(["unsupported", "unavailable", "unpushed"])(
  "renders the PR sheet for %s without a forge mutation",
  (outcome) => {
    const host = "pr-" + outcome;
    const client = new QueryClient();
    const { source, stream } = forgeSubscription();
    const close = vi.fn();
    const view = render(
      <QueryClientProvider client={client}>
        <PullRequestSheet source={source} serverId={host} workspaceId="w" onClose={close} />
      </QueryClientProvider>,
    );
    try {
      expect(view.container.textContent).toContain("rustV2.pr.loading");
      if (outcome === "unpushed") {
        act(() =>
          stream().snapshot({ workspace_id: "w", pr: null } satisfies ForgeStatus, {
            resumed: false,
          }),
        );
        expect(view.container.textContent).toContain("rustV2.jj.pr.push");
        expect(view.container.textContent).toContain("rustV2.pr.autoArchiveLabel");
      } else {
        act(() => stream().closed(Object.assign(new Error("forge failed"), { code: outcome })));
        expect(view.container.textContent).toContain("rustV2.pr." + outcome);
        expect(view.container.textContent).not.toContain("rustV2.pr.autoArchiveLabel");
      }
      expect(source.call).not.toHaveBeenCalled();
    } finally {
      view.unmount();
      subscriptions.setSource(host, null);
      client.clear();
    }
  },
);

it("gates PR details, reads on demand and refreshes allowed actions after a mutation", async () => {
  const client = new QueryClient();
  const target = { workspace: "w", number: 42, head_sha: "abc" };
  let enabled = false;
  const call = vi.fn(async (method: string, params: unknown) => {
    switch (method) {
      case "host.info":
        return { id: "s", name: "host", version: "1", capabilities: ["github"] };
      case "forge.pr.auto_merge":
        return { enabled, can_disable: enabled, methods: enabled ? [] : ["squash"] };
      case "forge.pr.timeline":
        return { items: [], truncated: true };
      case "forge.check.details":
        return { output: "failure", failed_jobs: ["log"], annotations: [], truncated: false };
      case "forge.pr.set_auto_merge":
        expect(params).toEqual({ target, method: "squash", enabled: true });
        enabled = true;
        return true;
      default:
        throw new Error(method);
    }
  });
  const source: TopicSource = {
    call,
    subscribe: () => {
      throw new Error("unexpected subscribe");
    },
  };
  const { result, rerender, unmount } = renderHook(
    (ready: boolean) => ({
      caps: useRustHostCapabilities("s", source),
      ...usePrDetails("s", source, ready ? target : null, true),
    }),
    {
      initialProps: false,
      wrapper: ({ children }) => (
        <QueryClientProvider client={client}>{children}</QueryClientProvider>
      ),
    },
  );
  await waitFor(() => expect(result.current.caps.github).toBe(true));
  expect(result.current.caps.githubDetails).toBe(false);
  expect(call).toHaveBeenCalledTimes(1);
  rerender(true);
  await waitFor(() => expect(result.current.autoMerge.data?.methods).toEqual(["squash"]));
  expect(call).toHaveBeenCalledTimes(2);
  await act(async () => {
    expect(await result.current.timeline.mutateAsync()).toEqual({ items: [], truncated: true });
    expect((await result.current.check.mutateAsync("job")).failed_jobs).toEqual(["log"]);
    await result.current.update.mutateAsync({ enabled: true, method: "squash" });
  });
  expect(call).toHaveBeenCalledWith("forge.check.details", { target, url: "job" });
  expect(call).toHaveBeenCalledWith("forge.pr.timeline", target);
  await waitFor(() => expect(result.current.autoMerge.data?.can_disable).toBe(true));
  unmount();
  client.clear();
});
