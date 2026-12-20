import { mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { afterEach, describe, expect, it } from "vitest";
import { buildEnvModuleSource, stampWebBuildLabel } from "../../build-env.cjs";
import { resolveAppVersionLabel } from "./app-version";
import { buildEnv } from "@paseo/build-env";

describe("web build label", () => {
  const compiled = { snapshotRevision: "", snapshotStamp: "", iosSlot: "" };
  afterEach(() => {
    Object.assign(buildEnv, compiled);
    delete (globalThis as { __PASEO_BUILD__?: unknown }).__PASEO_BUILD__;
  });

  it("stamps a reused export with the current build's label, once", () => {
    const dist = mkdtempSync(path.join(tmpdir(), "paseo-label-"));
    try {
      writeFileSync(path.join(dist, "index.html"), "<html><head></head><body></body></html>");
      stampWebBuildLabel(dist, {
        EXPO_PUBLIC_SNAPSHOT_STAMP: "2612192257",
        EXPO_PUBLIC_SNAPSHOT_REVISION: "45780a08a",
      });
      stampWebBuildLabel(dist, {
        EXPO_PUBLIC_SNAPSHOT_STAMP: "2612201000",
        EXPO_PUBLIC_SNAPSHOT_REVISION: "f00dbabe",
      });

      const html = readFileSync(path.join(dist, "index.html"), "utf8");
      expect(html.match(/build-label\.js/g)).toHaveLength(1);
      expect(readFileSync(path.join(dist, "build-label.js"), "utf8")).toContain(
        '"snapshotStamp":"2612201000"',
      );
    } finally {
      rmSync(dist, { recursive: true, force: true });
    }
  });

  it("shows the label the export was stamped with, over the one compiled into the bundle", () => {
    Object.assign(buildEnv, { snapshotRevision: "655b17ec4", snapshotStamp: "2612151212" });
    Object.assign(globalThis, {
      __PASEO_BUILD__: { snapshotRevision: "45780a08a", snapshotStamp: "2612192257" },
    });

    expect(resolveAppVersionLabel()).toBe("2612192257-45780a08");
  });
});

describe("build env module", () => {
  it("carries the label values of the build that wrote it", () => {
    const source = buildEnvModuleSource({
      EXPO_PUBLIC_SNAPSHOT_STAMP: "2612192257",
      EXPO_PUBLIC_SNAPSHOT_REVISION: "45780a08a",
      EXPO_PUBLIC_IOS_SLOT: "B",
    });

    expect(source).toContain('"snapshotStamp": "2612192257"');
    expect(source).toContain('"snapshotRevision": "45780a08a"');
    expect(source).toContain('"iosSlot": "B"');
  });

  it("changes with the label, so Metro transforms it again for each build", () => {
    const previous = buildEnvModuleSource({
      EXPO_PUBLIC_SNAPSHOT_STAMP: "2612151212",
      EXPO_PUBLIC_SNAPSHOT_REVISION: "655b17ec4",
    });
    const current = buildEnvModuleSource({
      EXPO_PUBLIC_SNAPSHOT_STAMP: "2612192257",
      EXPO_PUBLIC_SNAPSHOT_REVISION: "45780a08a",
    });

    expect(current).not.toEqual(previous);
  });

  it("leaves unset values empty", () => {
    const source = buildEnvModuleSource({});

    expect(source).toContain('"snapshotStamp": ""');
    expect(source).toContain('"snapshotRevision": ""');
    expect(source).toContain('"iosSlot": ""');
  });
});
