import { expect, type Locator, type Page } from "@playwright/test";
import { test } from "../support/fixtures";
import { runWorkspaceActionFromCommandCenter } from "../support/helpers/command-center-workspace-actions";
import {
  clickNewChat,
  gotoWorkspace,
  pressDirectNewTabShortcut,
} from "../support/helpers/launcher";
import { seedWorkspace, type SeededWorkspace } from "../support/helpers/seed-client";
import { waitForWorkspaceTabsVisible } from "../support/helpers/workspace-tabs";

function visible(page: Page, testId: string): Locator {
  return page.getByTestId(testId).filter({ visible: true });
}

function panes(page: Page): Locator {
  return page.locator('[data-testid^="workspace-pane-"]').filter({ visible: true });
}

function splitDividers(page: Page): Locator {
  return visible(page, "workspace-split-resize-handle");
}

async function openSplitWorkspace(
  page: Page,
  repoPrefix: string,
  split: "Split pane right" | "Split pane down",
): Promise<SeededWorkspace> {
  await page.setViewportSize({ width: 1600, height: 900 });
  const workspace = await seedWorkspace({ repoPrefix });
  await gotoWorkspace(page, workspace.workspaceId);
  await waitForWorkspaceTabsVisible(page);
  await clickNewChat(page);
  await expect(visible(page, "workspace-header-title")).toHaveCount(1);
  await runWorkspaceActionFromCommandCenter(page, split);
  await expect(splitDividers(page)).toHaveCount(1);
  await expect(panes(page)).toHaveCount(2);
  return workspace;
}

async function expectOneSharedWorkspaceHeader(page: Page): Promise<void> {
  await expect(visible(page, "workspace-header-title")).toHaveCount(1);
  await expect(visible(page, "workspace-header-menu-trigger")).toHaveCount(1);
  await expect(panes(page).getByTestId("workspace-header-title")).toHaveCount(0);
  await expect(panes(page).getByTestId("workspace-header-menu-trigger")).toHaveCount(0);
}

/** The tab counter belongs to the single-pane layout: split panes always show their rails. */
async function expectPanesKeepTabRails(page: Page): Promise<void> {
  for (const pane of await panes(page).all()) {
    await expect(pane.getByTestId("workspace-tabs-row")).toBeVisible();
  }
  await expect(visible(page, "workspace-tab-switcher-trigger")).toHaveCount(0);
}

async function dragDivider(divider: Locator, deltaX: number): Promise<void> {
  const page = divider.page();
  const box = await divider.boundingBox();
  if (!box) throw new Error("Divider has no bounding box");
  const x = box.x + box.width / 2;
  const y = box.y + box.height / 2;
  await page.mouse.move(x, y);
  await page.mouse.down();
  await page.mouse.move(x + deltaX, y, { steps: 8 });
  await page.mouse.up();
}

test.describe("Workspace header with split panes", () => {
  test("side-by-side panes share a header through resizing and closing", async ({ page }) => {
    const workspace = await openSplitWorkspace(page, "split-header-wide-", "Split pane right");
    try {
      await test.step("Wide panes share a header and keep their tab rails", async () => {
        await expectOneSharedWorkspaceHeader(page);
        await expectPanesKeepTabRails(page);
      });

      await test.step("A narrow pane keeps its rail beside a wide pane", async () => {
        await dragDivider(splitDividers(page), -300);
        const [left, right] = await panes(page).all();
        const leftBox = await left.boundingBox();
        const rightBox = await right.boundingBox();
        expect(leftBox!.width).toBeLessThan(500);
        expect(rightBox!.width).toBeGreaterThan(500);
        await expectPanesKeepTabRails(page);
        await expectOneSharedWorkspaceHeader(page);
      });

      await test.step("A narrow viewport keeps the shared header and both rails", async () => {
        await dragDivider(splitDividers(page), 300);
        await page.setViewportSize({ width: 760, height: 900 });
        await expectPanesKeepTabRails(page);
        await expectOneSharedWorkspaceHeader(page);
      });

      await test.step("Closing the split restores the compact single-pane header", async () => {
        await page.setViewportSize({ width: 1600, height: 900 });
        const [, emptyPane] = await panes(page).all();
        const emptyPaneRail = emptyPane.getByTestId("workspace-tabs-row");
        await emptyPaneRail.locator('[data-testid^="workspace-tab-"]').first().hover();
        await emptyPaneRail.locator('[data-testid*="-close-"]').first().click();
        await expect(splitDividers(page)).toHaveCount(0);
        await expect(visible(page, "workspace-header-title")).toHaveCount(1);
        await page.setViewportSize({ width: 760, height: 900 });
        await expect(visible(page, "workspace-tabs-row")).toHaveCount(0);
        await expect(visible(page, "workspace-tab-switcher-trigger")).toHaveCount(1);
        await expect(visible(page, "workspace-header-title")).toHaveCount(1);
      });
    } finally {
      await workspace.cleanup();
    }
  });

  test("stacked panes share one header", async ({ page }) => {
    const workspace = await openSplitWorkspace(page, "split-header-stacked-", "Split pane down");
    try {
      await expectOneSharedWorkspaceHeader(page);
      await expectPanesKeepTabRails(page);
    } finally {
      await workspace.cleanup();
    }
  });
});

function tabRowWithWidthToggle(page: Page): Locator {
  return page
    .getByTestId("workspace-tabs-row")
    .filter({ has: page.getByTestId("workspace-tab-width-toggle") })
    .filter({ visible: true })
    .first();
}

function tabChips(page: Page): Locator {
  return tabRowWithWidthToggle(page).locator(
    '[data-testid^="workspace-tab-"]:not([data-testid^="workspace-tab-switcher"]):not([data-testid^="workspace-tab-width"]):not([data-testid*="-modified-"]):not([data-testid*="-tooltip-"]):not([data-testid*="-context"]):not([data-testid*="-close"])',
  );
}

async function spreadOf(widths: Promise<number[]>): Promise<number> {
  const values = await widths;
  return values.length === 0 ? Number.POSITIVE_INFINITY : Math.max(...values) - Math.min(...values);
}

async function tabWidths(tabs: Locator): Promise<number[]> {
  const count = await tabs.count();
  const widths: number[] = [];
  for (let index = 0; index < count; index += 1) {
    const box = await tabs.nth(index).boundingBox();
    widths.push(Math.round(box?.width ?? 0));
  }
  return widths;
}

test("the tab width toggle fills the desktop tab row and keeps the choice across reloads", async ({
  page,
}) => {
  await page.setViewportSize({ width: 1600, height: 900 });
  const workspace = await seedWorkspace({ repoPrefix: "tab-width-toggle-" });
  try {
    await gotoWorkspace(page, workspace.workspaceId);
    await waitForWorkspaceTabsVisible(page);
    await clickNewChat(page);
    await pressDirectNewTabShortcut(page, "t");
    await pressDirectNewTabShortcut(page, "t");

    const tabs = tabChips(page);
    await expect.poll(() => tabs.count()).toBeGreaterThanOrEqual(2);
    const toggle = visible(page, "workspace-tab-width-toggle");
    const capped = await tabWidths(tabs);

    await toggle.click();
    await expect.poll(() => tabWidths(tabs)).not.toEqual(capped);
    const filled = await tabWidths(tabs);
    expect(Math.max(...filled) - Math.min(...filled)).toBeLessThanOrEqual(1);
    expect(Math.min(...filled)).toBeGreaterThanOrEqual(64);
    expect(filled[0]).toBeGreaterThan(capped[0]);

    // Labels can change while the test runs, so the capped widths are not compared exactly. Capped
    // tabs stop sharing one width and no tab exceeds the 260px cap.
    await toggle.click();
    await expect.poll(() => tabWidths(tabs)).not.toEqual(filled);
    const cappedAgain = await tabWidths(tabs);
    expect(Math.max(...cappedAgain)).toBeLessThanOrEqual(260);

    await toggle.click();
    await expect.poll(() => spreadOf(tabWidths(tabs))).toBeLessThanOrEqual(1);
    await page.reload();
    await waitForWorkspaceTabsVisible(page);
    await expect.poll(() => spreadOf(tabWidths(tabChips(page)))).toBeLessThanOrEqual(1);
  } finally {
    await workspace.cleanup();
  }
});
