import { expect, type Page } from "@playwright/test";
import { test } from "../support/fixtures";
import { attachComposerTestImage } from "../support/helpers/composer";
import {
  readScrollMetrics,
  scrollChatAwayFromBottom,
} from "../support/helpers/agent-bottom-anchor";
import { openAgentChat } from "../support/helpers/mock-agent";
import {
  expectTimelinePromptVisible,
  seedLongMockAgentTimeline,
} from "../support/helpers/timeline-pagination";

const PHONE = { width: 390, height: 844 };
const PHONE_SIDEWAYS = { width: 844, height: 390 };
const TABLET_SIDEWAYS = { width: 1180, height: 820 };
const DESKTOP = { width: 1280, height: 800 };

function viewportHeight(page: Page): number {
  const viewport = page.viewportSize();
  if (!viewport) throw new Error("the page has no viewport");
  return viewport.height;
}

function composerSlot(page: Page) {
  return page.getByTestId("composer-auto-hide-slot").filter({ visible: true }).first();
}

async function readComposerTop(page: Page): Promise<number> {
  const box = await composerSlot(page).boundingBox();
  if (!box) throw new Error("composer slot is not laid out");
  return box.y;
}

async function readOpacity(page: Page, testId: string): Promise<number> {
  return page
    .getByTestId(testId)
    .first()
    .evaluate((element) => Number(getComputedStyle(element).opacity));
}

async function expectComposerHidden(page: Page) {
  await expect.poll(() => readComposerTop(page)).toBeGreaterThanOrEqual(viewportHeight(page));
  // Solid glyphs and label over fills that are 75% transparent.
  await expect.poll(() => readOpacity(page, "composer-auto-hide-pill")).toBe(1);
  await expect.poll(() => readOpacity(page, "composer-auto-hide-pill-fill")).toBeCloseTo(0.25, 2);
}

/** The opacity the composer paints at: its own times every ancestor's. */
async function readComposerPaintedOpacity(page: Page): Promise<number> {
  return composerSlot(page).evaluate((slot) => {
    let opacity = 1;
    for (let node: Element | null = slot; node; node = node.parentElement) {
      opacity *= Number(getComputedStyle(node).opacity);
    }
    return opacity;
  });
}

async function attachPhotoAndBlur(page: Page) {
  await attachComposerTestImage(page);
  await expect(page.getByTestId("composer-attachment-tray").filter({ visible: true })).toHaveCount(
    1,
  );
  await page.evaluate(() => {
    if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
  });
}

/** The attachment tray sits inside the composer, so it moves and folds with it. */
async function expectTrayInsideComposer(page: Page) {
  const tray = await page
    .getByTestId("composer-attachment-tray")
    .filter({ visible: true })
    .boundingBox();
  const composer = await composerSlot(page).boundingBox();
  if (!tray || !composer) throw new Error("the composer or its attachment tray is not laid out");
  expect(tray.y).toBeGreaterThanOrEqual(composer.y);
  expect(tray.y + tray.height).toBeLessThanOrEqual(composer.y + composer.height);
}

async function expectComposerShown(page: Page) {
  await expect.poll(() => readComposerTop(page)).toBeLessThan(viewportHeight(page) - 60);
  // The pill's transparency never reaches the expanded composer.
  expect(await readComposerPaintedOpacity(page)).toBe(1);
  await expect.poll(() => readOpacity(page, "composer-auto-hide-pill")).toBe(0);
}

test("a phone chat slides its composer away while reading back and returns it from the pill", async ({
  page,
}, testInfo) => {
  test.setTimeout(240_000);
  const chat = await seedLongMockAgentTimeline({ turns: 16 });

  try {
    await page.setViewportSize(PHONE);
    await openAgentChat(page, chat);
    await expectTimelinePromptVisible(page, chat.newestPrompt);
    await expect(page.getByTestId("scroll-to-bottom-button")).toHaveCount(0);

    for (const colorScheme of ["light", "dark"] as const) {
      await page.emulateMedia({ colorScheme });
      await expectComposerShown(page);
      await page.screenshot({ path: testInfo.outputPath(`expanded-${colorScheme}.png`) });

      // A scroll back shorter than the hide distance keeps the composer.
      await scrollChatAwayFromBottom(page, { deltaY: -60, minDistanceFromBottom: 40 });
      await expectComposerShown(page);

      await scrollChatAwayFromBottom(page, { deltaY: -1400, minDistanceFromBottom: 1000 });
      const reading = await readScrollMetrics(page);
      await expectComposerHidden(page);
      // Hiding grew the timeline at its end by as much as its viewport: nothing the reader sees moved.
      const hidden = await readScrollMetrics(page);
      expect(hidden.offsetY).toBe(reading.offsetY);
      expect(hidden.contentHeight - hidden.viewportHeight).toBe(
        reading.contentHeight - reading.viewportHeight,
      );
      await expect(page.getByTestId("scroll-to-bottom-button")).toHaveCount(0);
      await page.screenshot({ path: testInfo.outputPath(`collapsed-${colorScheme}.png`) });

      // Latest brings it back and jumps to the newest message.
      await page.getByTestId("composer-auto-hide-latest").click();
      await expectComposerShown(page);
      await expect.poll(async () => (await readScrollMetrics(page)).distanceFromBottom).toBe(0);

      // Message brings the composer back and focuses it without scrolling the conversation.
      await scrollChatAwayFromBottom(page, { deltaY: -1400, minDistanceFromBottom: 1000 });
      await expectComposerHidden(page);
      const beforeMessage = await readScrollMetrics(page);
      await page.getByTestId("composer-auto-hide-message").click();
      await expectComposerShown(page);
      expect((await readScrollMetrics(page)).offsetY).toBe(beforeMessage.offsetY);
      const focusedInput = page.locator("textarea:focus, [contenteditable=true]:focus");
      await expect(focusedInput).toHaveCount(1);

      // A focused composer never hides.
      await scrollChatAwayFromBottom(page, { deltaY: -1400, minDistanceFromBottom: 1000 });
      await expectComposerShown(page);
      await page.evaluate(() => {
        if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
      });
      await expect(focusedInput).toHaveCount(0);
      await page.mouse.wheel(0, 100_000);
      await expect.poll(async () => (await readScrollMetrics(page)).distanceFromBottom).toBe(0);
    }

    // Latest returns to the end and follows output from there, as the scroll-to-bottom button did.
    await scrollChatAwayFromBottom(page, { deltaY: -1400, minDistanceFromBottom: 1000 });
    await expectComposerHidden(page);
    await page.getByTestId("composer-auto-hide-latest").click();
    await expectComposerShown(page);
    await expect.poll(async () => (await readScrollMetrics(page)).distanceFromBottom).toBe(0);
    const followedPrompt = "composer-auto-hide-follow: emit 3 coalesced agent stream updates";
    const contentBefore = (await readScrollMetrics(page)).contentHeight;
    await chat.client.sendAgentMessage(chat.agentId, followedPrompt);
    await expectTimelinePromptVisible(page, followedPrompt);
    await chat.client.waitForFinish(chat.agentId, 15_000);
    await expect
      .poll(async () => (await readScrollMetrics(page)).contentHeight)
      .toBeGreaterThan(contentBefore);
    await expect.poll(async () => (await readScrollMetrics(page)).distanceFromBottom).toBe(0);
  } finally {
    await chat.cleanup();
  }
});

test.describe("on a touch screen", () => {
  test.use({ hasTouch: true });

  test("a phone held sideways hides its composer and returns to the latest from the pill", async ({
    page,
  }, testInfo) => {
    test.setTimeout(240_000);
    const chat = await seedLongMockAgentTimeline({ turns: 16 });

    try {
      await page.setViewportSize(PHONE_SIDEWAYS);
      await openAgentChat(page, chat);
      await expectTimelinePromptVisible(page, chat.newestPrompt);
      await expect(page.getByTestId("scroll-to-bottom-button")).toHaveCount(0);
      await expectComposerShown(page);

      await scrollChatAwayFromBottom(page, { deltaY: -1400, minDistanceFromBottom: 1000 });
      await expectComposerHidden(page);
      await expect(page.getByTestId("scroll-to-bottom-button")).toHaveCount(0);
      const pill = await page.getByTestId("composer-auto-hide-pill").boundingBox();
      expect(pill).not.toBeNull();
      expect(pill!.x + pill!.width).toBeLessThanOrEqual(PHONE_SIDEWAYS.width);
      expect(pill!.y + pill!.height).toBeLessThanOrEqual(PHONE_SIDEWAYS.height);
      await page.screenshot({ path: testInfo.outputPath("sideways-collapsed.png") });

      // Message brings the composer back without scrolling.
      const beforeMessage = await readScrollMetrics(page);
      await page.getByTestId("composer-auto-hide-message").click();
      await expectComposerShown(page);
      expect((await readScrollMetrics(page)).offsetY).toBe(beforeMessage.offsetY);
      await page.evaluate(() => {
        if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
      });

      // Latest brings it back and returns to the newest message.
      await scrollChatAwayFromBottom(page, { deltaY: -1400, minDistanceFromBottom: 1000 });
      await expectComposerHidden(page);
      await page.getByTestId("composer-auto-hide-latest").click();
      await expectComposerShown(page);
      await expect.poll(async () => (await readScrollMetrics(page)).distanceFromBottom).toBe(0);
      await page.screenshot({ path: testInfo.outputPath("sideways-expanded.png") });
    } finally {
      await chat.cleanup();
    }
  });

  test("an attached photo folds away with the composer and is counted on the pill", async ({
    page,
  }, testInfo) => {
    test.setTimeout(240_000);
    const chat = await seedLongMockAgentTimeline({ turns: 16 });

    try {
      await page.setViewportSize(PHONE);
      await openAgentChat(page, chat);
      await expectTimelinePromptVisible(page, chat.newestPrompt);
      await attachPhotoAndBlur(page);
      await expectComposerShown(page);
      await expectTrayInsideComposer(page);

      for (const viewport of [PHONE, PHONE_SIDEWAYS]) {
        await page.setViewportSize(viewport);
        await page.mouse.wheel(0, 100_000);
        await expect.poll(async () => (await readScrollMetrics(page)).distanceFromBottom).toBe(0);
        await expectComposerShown(page);
        await expectTrayInsideComposer(page);

        await scrollChatAwayFromBottom(page, { deltaY: -1400, minDistanceFromBottom: 1000 });
        await expectComposerHidden(page);
        // The tray left with the composer: nothing of it stays over the conversation.
        const tray = await page.getByTestId("composer-attachment-tray").first().boundingBox();
        expect(tray?.y ?? viewport.height).toBeGreaterThanOrEqual(viewport.height);
        await expect(page.getByTestId("composer-auto-hide-attachments")).toHaveText("1");
        await page.screenshot({
          path: testInfo.outputPath(
            `attachment-collapsed-${viewport.width}x${viewport.height}.png`,
          ),
        });

        // Message brings the composer back with the photo still attached.
        await page.getByTestId("composer-auto-hide-message").click();
        await expectComposerShown(page);
        await expectTrayInsideComposer(page);
        await page.screenshot({
          path: testInfo.outputPath(`attachment-expanded-${viewport.width}x${viewport.height}.png`),
        });
        await page.evaluate(() => {
          if (document.activeElement instanceof HTMLElement) document.activeElement.blur();
        });
      }
    } finally {
      await chat.cleanup();
    }
  });

  test("a tablet keeps its composer and the scroll-to-bottom arrow", async ({ page }) => {
    test.setTimeout(240_000);
    const chat = await seedLongMockAgentTimeline({ turns: 16 });

    try {
      await page.setViewportSize(TABLET_SIDEWAYS);
      await openAgentChat(page, chat);
      await expectTimelinePromptVisible(page, chat.newestPrompt);
      const composerTop = await readComposerTop(page);

      await scrollChatAwayFromBottom(page, { deltaY: -2400, minDistanceFromBottom: 1500 });
      await expect(page.getByTestId("scroll-to-bottom-button")).toBeVisible();
      expect(await readComposerTop(page)).toBe(composerTop);
      await expect(page.getByTestId("composer-auto-hide-pill")).toHaveCount(0);
    } finally {
      await chat.cleanup();
    }
  });
});

test("a desktop chat keeps its composer and attached photo in place", async ({
  page,
}, testInfo) => {
  test.setTimeout(240_000);
  const chat = await seedLongMockAgentTimeline({ turns: 16 });

  try {
    await page.setViewportSize(DESKTOP);
    await openAgentChat(page, chat);
    await expectTimelinePromptVisible(page, chat.newestPrompt);
    await attachPhotoAndBlur(page);
    await expectTrayInsideComposer(page);
    const composerTop = await readComposerTop(page);

    await scrollChatAwayFromBottom(page, { deltaY: -2400, minDistanceFromBottom: 1500 });
    expect(await readComposerTop(page)).toBe(composerTop);
    await expectTrayInsideComposer(page);
    await expect(page.getByTestId("composer-auto-hide-pill")).toHaveCount(0);
    await page.screenshot({ path: testInfo.outputPath("attachment-desktop.png") });
  } finally {
    await chat.cleanup();
  }
});
