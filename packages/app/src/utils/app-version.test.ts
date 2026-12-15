import { afterEach, beforeEach, describe, expect, it } from "vitest";
import {
  formatNightlyBuildDetails,
  resolveAppVersion,
  resolveAppVersionLabel,
  resolveDaemonVersionLabel,
} from "./app-version";

import { buildBugReportUrl } from "./bug-report";

describe("app version", () => {
  const original = process.env.EXPO_PUBLIC_SNAPSHOT_REVISION;
  const originalIosSlot = process.env.EXPO_PUBLIC_IOS_SLOT;
  const originalStamp = process.env.EXPO_PUBLIC_SNAPSHOT_STAMP;

  beforeEach(() => {
    delete process.env.EXPO_PUBLIC_SNAPSHOT_REVISION;
    delete process.env.EXPO_PUBLIC_SNAPSHOT_STAMP;
  });

  afterEach(() => {
    if (original === undefined) delete process.env.EXPO_PUBLIC_SNAPSHOT_REVISION;
    else process.env.EXPO_PUBLIC_SNAPSHOT_REVISION = original;
    if (originalIosSlot === undefined) delete process.env.EXPO_PUBLIC_IOS_SLOT;
    else process.env.EXPO_PUBLIC_IOS_SLOT = originalIosSlot;
    if (originalStamp === undefined) delete process.env.EXPO_PUBLIC_SNAPSHOT_STAMP;
    else process.env.EXPO_PUBLIC_SNAPSHOT_STAMP = originalStamp;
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

  it("shows the build stamp and revision in place of the version for a stamped build", () => {
    process.env.EXPO_PUBLIC_SNAPSHOT_REVISION = "c8c76e54f";
    process.env.EXPO_PUBLIC_SNAPSHOT_STAMP = "2612140748";
    process.env.EXPO_PUBLIC_IOS_SLOT = "A";
    expect(resolveAppVersionLabel()).toBe("2612140748-c8c76e54 (A)");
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
describe("app-version", () => {
  it("prefers expoConfig.extra.nightlyVersion over package.json and expoConfig.version on iOS Nightly", () => {
    const iosNightlySource = {
      packageVersion: "0.21.3",
      expoConfig: {
        version: "0.999.0",
        ios: { buildNumber: "2026121401" },
        extra: {
          nightlyVersion: "0.21.4-nightly.20261214.1",
          nightlyCommit: "428d938735f8abcdef0123456789abcdef012345",
        },
      },
      platformOs: "ios",
    };

    const resolved = resolveAppVersion(iosNightlySource);
    expect(resolved).toBe("0.21.4-nightly.20261214.1");
    expect(buildBugReportUrl(resolved)).toBe(
      "https://github.com/getpaseo/paseo/issues/new?template=bug-report.yml&paseo-version=0.21.4-nightly.20261214.1",
    );
    expect(formatNightlyBuildDetails(iosNightlySource)).toBe("428d938 · 0.999.0 (2026121401)");
  });

  it("reports Nightly version, short commit, and versionCode on Android Nightly", () => {
    const androidNightlySource = {
      packageVersion: "0.21.4-nightly.20261214.2",
      expoConfig: {
        version: "0.21.4-nightly.20261214.2",
        android: { versionCode: 2026121402 },
        extra: {
          nightlyVersion: "0.21.4-nightly.20261214.2",
          nightlyCommit: "abcdef1234567890",
        },
      },
      platformOs: "android",
    };

    expect(resolveAppVersion(androidNightlySource)).toBe("0.21.4-nightly.20261214.2");
    expect(formatNightlyBuildDetails(androidNightlySource)).toBe("abcdef1 · build 2026121402");
  });

  it("omits Nightly build details for Stable and Beta builds", () => {
    const stableSource = {
      packageVersion: "0.21.3",
      expoConfig: {
        version: "0.21.3",
        ios: { buildNumber: "21003999" },
        extra: {},
      },
      platformOs: "ios",
    };

    expect(resolveAppVersion(stableSource)).toBe("0.21.3");
    expect(formatNightlyBuildDetails(stableSource)).toBeNull();
  });

  it("handles Nightly builds without a commit SHA or without native build numbers", () => {
    expect(
      formatNightlyBuildDetails({
        packageVersion: "0.21.3",
        expoConfig: {
          version: "0.999.0",
          ios: { buildNumber: "2026121401" },
          extra: { nightlyVersion: "0.21.4-nightly.20261214.1" },
        },
        platformOs: "ios",
      }),
    ).toBe("0.999.0 (2026121401)");

    expect(
      formatNightlyBuildDetails({
        packageVersion: "0.21.4-nightly.20261214.1",
        expoConfig: {
          version: "0.21.4-nightly.20261214.1",
          extra: {},
        },
        platformOs: "web",
      }),
    ).toBeNull();
  });
});
