import { describe, expect, test } from "vitest";
import { placementFolder, placementRowLabel, resolveRowTitle } from "./placement-label";

describe("placementFolder", () => {
  test("is the checkout's basename", () => {
    expect(placementFolder("/home/me/github/paseo/")).toBe("paseo");
  });

  test("a secondary workspace uses its workspace name", () => {
    expect(placementFolder("/home/me/github/paseo-rs-v123", "feature-x")).toBe("feature-x");
  });
});

describe("placementRowLabel", () => {
  test("joins the host and the folder with a middle dot", () => {
    expect(placementRowLabel({ serverName: "M2", folder: "paseo" })).toBe("M2 · paseo");
  });
});

describe("resolveRowTitle", () => {
  test("shows the workspace title when the group has one placement", () => {
    expect(
      resolveRowTitle({
        primary: "feature-x",
        spansPlacements: false,
        hostLabel: "M2",
        directory: "/home/me/paseo",
      }),
    ).toBe("feature-x");
  });

  test("shows host and folder when the group spans placements", () => {
    expect(
      resolveRowTitle({
        primary: "main",
        spansPlacements: true,
        hostLabel: "M2",
        directory: "/home/me/paseo-rs-v123",
      }),
    ).toBe("M2 · paseo-rs-v123");
  });
});
