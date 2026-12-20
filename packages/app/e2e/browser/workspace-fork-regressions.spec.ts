// FORK(workspace-tabs): fork-only workspace regressions, kept out of upstream's journey specs so
// upstream consolidations do not conflict with them.
import type { Locator, Page } from "@playwright/test";
import { expect, test } from "../support/fixtures";
import { gotoAppShell } from "../support/helpers/app";
import { createMockIdleAgent, openWorkspaceWithAgents } from "../support/helpers/archive-tab";
import { openAgentRoute, seedMockAgentWorkspace } from "../support/helpers/mock-agent";
import { seedWorkspace } from "../support/helpers/seed-client";
import { getServerId } from "../support/helpers/server-id";
import { waitForWorkspaceTabsVisible } from "../support/helpers/workspace-tabs";
import {
  switchWorkspaceViaSidebar,
  waitForSidebarHydration,
} from "../support/helpers/workspace-ui";

function visible(page: Page, testId: string): Locator {
  return page.getByTestId(testId).filter({ visible: true }).first();
}

test("returning to a workspace from the sidebar keeps the tab the user left focused", async ({
  page,
}) => {
  const serverId = getServerId();

  const firstWorkspace = await seedWorkspace({ repoPrefix: "workspace-tab-focus-a-" });
  const secondWorkspace = await seedWorkspace({ repoPrefix: "workspace-tab-focus-b-" });

  try {
    const leftAgent = await createMockIdleAgent(firstWorkspace.client, {
      cwd: firstWorkspace.repoPath,
      workspaceId: firstWorkspace.workspaceId,
      title: `workspace-tab-focus-left-${Date.now()}`,
    });
    // Created second, so it drives the workspace's sidebar dot.
    const latestAgent = await createMockIdleAgent(firstWorkspace.client, {
      cwd: firstWorkspace.repoPath,
      workspaceId: firstWorkspace.workspaceId,
      title: `workspace-tab-focus-latest-${Date.now()}`,
    });

    await gotoAppShell(page);
    await waitForSidebarHydration(page);
    await openWorkspaceWithAgents(page, [leftAgent, latestAgent]);

    const agentTab = (agentId: string) =>
      page.getByTestId(`workspace-tab-agent_${agentId}`).filter({ visible: true }).first();
    await agentTab(leftAgent.id).click();
    await expect(agentTab(leftAgent.id)).toHaveAttribute("aria-selected", "true");

    await switchWorkspaceViaSidebar({ page, serverId, workspaceId: secondWorkspace.workspaceId });
    await switchWorkspaceViaSidebar({ page, serverId, workspaceId: firstWorkspace.workspaceId });

    await waitForWorkspaceTabsVisible(page);
    await expect(agentTab(leftAgent.id)).toHaveAttribute("aria-selected", "true");
    await expect(agentTab(latestAgent.id)).toHaveAttribute("aria-selected", "false");
  } finally {
    await secondWorkspace.cleanup();
    await firstWorkspace.cleanup();
  }
});

test("chat width follows the active agent and leaves the tab row alone", async ({ page }) => {
  await page.setViewportSize({ width: 1800, height: 900 });
  const agent = await seedMockAgentWorkspace({
    repoPrefix: "chat-width-",
    title: "Width test",
    initialPrompt: "hello",
  });
  try {
    await openAgentRoute(page, agent);
    const toggle = visible(page, "workspace-chat-width-toggle");
    const composer = visible(page, "message-input-root");
    await expect(toggle).toBeVisible();
    await expect(composer).toBeVisible();
    const width = () => composer.evaluate((node) => node.getBoundingClientRect().width);
    const tab = visible(page, "workspace-tabs-row").locator(
      '[data-testid^="workspace-tab-"][aria-selected="true"]',
    );
    const chipWidth = () => tab.evaluate((node) => node.getBoundingClientRect().width);
    const capped = await width();
    const chip = await chipWidth();
    await toggle.click();
    await expect.poll(width).toBeGreaterThan(capped);
    expect(await chipWidth()).toBe(chip);
    await page.reload();
    await expect(composer).toBeVisible();
    await expect.poll(width).toBeGreaterThan(capped);
    await toggle.click();
    await expect.poll(width).toBe(capped);
  } finally {
    await agent.cleanup();
  }
});
