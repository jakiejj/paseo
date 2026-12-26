import { MutableDaemonConfigSchema } from "@getpaseo/protocol/messages";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { expect, it, onTestFinished, vi } from "vitest";
import { page } from "vitest/browser";
import { daemonConfigQueryKey } from "@/data/daemon-config";
import { useSessionStore } from "@/stores/session-store";
import { AdvancedSection } from "./advanced-section";
import { renderInHost } from "./render-in-host";

vi.mock("@/rust-host/adapter-build", () => ({ isRustDaemonAdapterBuild: true }));

it("names the variables of a provider on a Rust host without offering to edit them", async () => {
  const serverId = "rust-advanced";
  const queryClient = new QueryClient();
  const store = useSessionStore.getState();
  store.initializeSession(serverId, null);
  onTestFinished(() => store.clearSession(serverId));
  queryClient.setQueryData(
    daemonConfigQueryKey(serverId),
    MutableDaemonConfigSchema.parse({
      mcp: { injectIntoAgents: false },
      // The adapter sends an empty value for each name.
      providers: { work: { env: { API_KEY: "", REGION: "" } } },
    }),
  );
  renderInHost(
    <QueryClientProvider client={queryClient}>
      <AdvancedSection serverId={serverId} provider="work" disabled={false} />
    </QueryClientProvider>,
  );

  const advanced = page.getByTestId("provider-advanced");
  await expect.element(advanced).toHaveTextContent("API_KEY, REGION");
  await expect.element(advanced).not.toHaveTextContent("Empty");
  await expect.element(page.getByRole("button", { name: "Add variable" })).not.toBeInTheDocument();
});
