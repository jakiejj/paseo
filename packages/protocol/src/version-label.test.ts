import { describe, expect, it } from "vitest";
import { buildVersionLabel } from "./version-label";

describe("buildVersionLabel", () => {
  it("appends the revision when the build has one", () => {
    expect(buildVersionLabel("0.1.0", "8ca0ae2b8")).toBe("0.1.0-8ca0ae2b8");
  });

  it("shows the build stamp in place of the version when the build has one", () => {
    expect(buildVersionLabel("0.1.0", "c8c76e54f", "2612140748")).toBe("2612140748-c8c76e54");
    expect(buildVersionLabel("0.1.0", "c8c76e54f", " ")).toBe("0.1.0-c8c76e54f");
    expect(buildVersionLabel("0.1.0", null, "2612140748")).toBe("0.1.0");
  });

  it("shows the plain version when there is no revision", () => {
    expect(buildVersionLabel("0.1.0")).toBe("0.1.0");
    expect(buildVersionLabel("0.1.0", null)).toBe("0.1.0");
    expect(buildVersionLabel("0.1.0", "  ")).toBe("0.1.0");
  });
});
