import { afterEach, beforeEach, describe, expect, it } from "vitest";
import {
  resolveAppVersion,
  resolveAppVersionLabel,
  resolveDaemonVersionLabel,
} from "./app-version";

describe("app version", () => {
  const original = process.env.EXPO_PUBLIC_SNAPSHOT_REVISION;
  const originalIosSlot = process.env.EXPO_PUBLIC_IOS_SLOT;

  beforeEach(() => {
    delete process.env.EXPO_PUBLIC_SNAPSHOT_REVISION;
  });

  afterEach(() => {
    if (original === undefined) delete process.env.EXPO_PUBLIC_SNAPSHOT_REVISION;
    else process.env.EXPO_PUBLIC_SNAPSHOT_REVISION = original;
    if (originalIosSlot === undefined) delete process.env.EXPO_PUBLIC_IOS_SLOT;
    else process.env.EXPO_PUBLIC_IOS_SLOT = originalIosSlot;
  });

  it("shows the plain version when the build has no revision", () => {
    expect(resolveAppVersionLabel()).toBe(resolveAppVersion());
  });

  it("appends the revision to the label but never to the comparison version", () => {
    process.env.EXPO_PUBLIC_SNAPSHOT_REVISION = "abc123def";
    const version = resolveAppVersion();
    expect(version).not.toContain("abc123def");
    expect(resolveAppVersionLabel()).toBe(`${version}-abc123def`);
  });

  it("shows the iOS A/B slot after the version and revision", () => {
    process.env.EXPO_PUBLIC_SNAPSHOT_REVISION = "abc123def";
    process.env.EXPO_PUBLIC_IOS_SLOT = "B";
    expect(resolveAppVersionLabel()).toBe(`${resolveAppVersion()}-abc123def (B)`);
  });
});

describe("daemon version label", () => {
  it("prefers the daemon's own label and falls back to the plain version for older daemons", () => {
    expect(resolveDaemonVersionLabel({ versionLabel: "0.1.0-abc123def", version: "0.1.0" })).toBe(
      "0.1.0-abc123def",
    );
    expect(resolveDaemonVersionLabel({ versionLabel: null, version: "0.1.0" })).toBe("0.1.0");
    expect(resolveDaemonVersionLabel(null)).toBeNull();
  });
});
