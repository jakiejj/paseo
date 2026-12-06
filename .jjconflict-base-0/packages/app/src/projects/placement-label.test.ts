import { describe, expect, test } from "vitest";
import { placementFolder, placementRowLabel } from "./placement-label";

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
