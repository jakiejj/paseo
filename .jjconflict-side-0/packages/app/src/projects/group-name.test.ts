import { describe, expect, test } from "vitest";
import { pickGroupName } from "./group-name";

describe("pickGroupName", () => {
  test("a custom name wins over every display name", () => {
    expect(
      pickGroupName([
        { displayName: "acme-app", customName: null },
        { displayName: "app", customName: "Shipping app" },
      ]),
    ).toBe("Shipping app");
  });

  test("otherwise the most common display name", () => {
    expect(
      pickGroupName([
        { displayName: "paseo", customName: null },
        { displayName: "paseo-rs", customName: null },
        { displayName: "paseo-rs", customName: null },
      ]),
    ).toBe("paseo-rs");
  });

  test("a tie goes to the alphabetically first name", () => {
    expect(
      pickGroupName([
        { displayName: "zeta", customName: null },
        { displayName: "alpha", customName: null },
      ]),
    ).toBe("alpha");
  });
});
