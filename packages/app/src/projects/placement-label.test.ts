import { describe, expect, test } from "vitest";
import { placementFolder, placementRowLabel, resolveRowTitle } from "./placement-label";

describe("placementRowLabel", () => {
  test("joins the host and the folder with a middle dot", () => {
    expect(placementRowLabel({ serverName: "M2", folder: "paseo" })).toBe("M2 · paseo");
  });
});

describe("placementFolder", () => {
  test("is the checkout's basename", () => {
    expect(placementFolder("/home/me/github/paseo/")).toBe("paseo");
  });

  test("a secondary workspace uses its workspace name", () => {
    expect(placementFolder("/home/me/github/paseo-rs-v123", "feature-x")).toBe("feature-x");
  });
});

describe("resolveRowTitle", () => {
  test("shows the workspace title when the group has one placement", () => {
    expect(resolveRowTitle({ primary: "feature-x" })).toBe("feature-x");
  });

  test("a spanning group's row shows its title without the host, which the host tag shows", () => {
    expect(resolveRowTitle({ primary: "main" })).toBe("main");
  });
});
