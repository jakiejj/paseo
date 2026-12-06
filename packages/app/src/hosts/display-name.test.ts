import { describe, expect, it } from "vitest";
import { resolveHostDisplayName } from "./display-name";

describe("resolveHostDisplayName", () => {
  const serverId = "hst_0000000000000001";

  it("prefers the name the cluster reports", () => {
    expect(
      resolveHostDisplayName({ serverId, clusterName: "bakery", profileLabel: "Old name" }),
    ).toBe("bakery");
  });

  it("falls back to the saved profile label when the cluster reports no name", () => {
    expect(
      resolveHostDisplayName({ serverId, clusterName: null, profileLabel: "Office Mac" }),
    ).toBe("Office Mac");
    expect(resolveHostDisplayName({ serverId, profileLabel: "Office Mac" })).toBe("Office Mac");
  });

  it("falls back to the id when neither name is set, and ignores blank names", () => {
    expect(resolveHostDisplayName({ serverId, clusterName: "  ", profileLabel: "" })).toBe(
      serverId,
    );
    expect(resolveHostDisplayName({ serverId })).toBe(serverId);
  });
});
