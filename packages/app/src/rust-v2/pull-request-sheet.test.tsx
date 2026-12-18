// @vitest-environment jsdom
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { act, renderHook, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import type { TopicSource } from "@/subscriptions/source";
import { usePrDetails, useRustHostCapabilities } from "./hooks";

vi.mock("@/runtime/host-runtime", () => ({ useHostRuntimeClient: () => null }));
vi.mock("@/rust-host/client", () => ({ getRustHostClient: () => null }));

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
