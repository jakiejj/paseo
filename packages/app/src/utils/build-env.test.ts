import { describe, expect, it } from "vitest";
import { buildEnvModuleSource } from "../../build-env.cjs";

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
