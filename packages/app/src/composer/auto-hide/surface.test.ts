import { describe, expect, it } from "vitest";
import { resolveComposerAutoHideSurface } from "./surface";

const touch = { finePointer: false };
const mouse = { finePointer: true };

describe("resolveComposerAutoHideSurface", () => {
  it("hides on a phone held upright", () => {
    expect(
      resolveComposerAutoHideSurface({
        ...touch,
        isCompact: true,
        windowWidth: 393,
        windowHeight: 852,
      }),
    ).toBe(true);
  });

  it("hides on a phone held sideways, which is wider than the compact layout", () => {
    expect(
      resolveComposerAutoHideSurface({
        ...touch,
        isCompact: false,
        windowWidth: 932,
        windowHeight: 430,
      }),
    ).toBe(true);
  });

  it.each([
    { name: "upright", windowWidth: 744, windowHeight: 1133 },
    { name: "sideways", windowWidth: 1180, windowHeight: 820 },
  ])("keeps the composer on a tablet held $name", ({ windowWidth, windowHeight }) => {
    expect(
      resolveComposerAutoHideSurface({ ...touch, isCompact: false, windowWidth, windowHeight }),
    ).toBe(false);
  });

  it("keeps the composer in a short desktop window driven by a mouse", () => {
    expect(
      resolveComposerAutoHideSurface({
        ...mouse,
        isCompact: false,
        windowWidth: 1200,
        windowHeight: 480,
      }),
    ).toBe(false);
  });

  it("follows the compact layout in a narrow desktop window", () => {
    expect(
      resolveComposerAutoHideSurface({
        ...mouse,
        isCompact: true,
        windowWidth: 420,
        windowHeight: 900,
      }),
    ).toBe(true);
  });
});
