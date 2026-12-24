import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import path from "node:path";
import { afterEach, beforeEach, describe, expect, it } from "vitest";
import afterPackModule from "./after-pack-rs.js";

const afterPack = afterPackModule.default ?? afterPackModule;
const UUID_AT = 32 + 16 + 8;

/** A Mach-O header, one unrelated load command, then LC_UUID. */
function machO(uuidByte, uuidCommand = 0x1b) {
  const file = Buffer.alloc(128, 0x77);
  file.writeUInt32LE(0xfeedfacf, 0);
  file.writeUInt32LE(2, 16);
  file.writeUInt32LE(40, 20);
  file.writeUInt32LE(0x2a, 32);
  file.writeUInt32LE(16, 36);
  file.writeUInt32LE(uuidCommand, 48);
  file.writeUInt32LE(24, 52);
  file.fill(uuidByte, UUID_AT, UUID_AT + 16);
  return file;
}

describe("Paseo RS macOS packaging", () => {
  let dir;
  beforeEach(() => {
    dir = mkdtempSync(path.join(tmpdir(), "after-pack-rs-"));
  });
  afterEach(() => rmSync(dir, { recursive: true, force: true }));

  async function pack(name, contents) {
    const appOutDir = path.join(dir, name);
    const bin = path.join(appOutDir, "Paseo RS.app", "Contents", "Resources", "bin");
    mkdirSync(bin, { recursive: true });
    const file = path.join(bin, "paseo");
    writeFileSync(file, contents);
    await afterPack({
      electronPlatformName: "darwin",
      appOutDir,
      packager: { appInfo: { productFilename: "Paseo RS" } },
    });
    return file;
  }

  it("gives different builds the same UUID and leaves the rest alone", async () => {
    const one = readFileSync(await pack("one", machO(1)));
    const two = readFileSync(await pack("two", machO(2)));
    expect(one.equals(two)).toBe(true);
    const original = machO(1);
    expect(one.subarray(UUID_AT, UUID_AT + 16)).not.toEqual(
      original.subarray(UUID_AT, UUID_AT + 16),
    );
    expect(one.subarray(0, UUID_AT)).toEqual(original.subarray(0, UUID_AT));
    expect(one.subarray(UUID_AT + 16)).toEqual(original.subarray(UUID_AT + 16));
  });

  it("refuses a daemon it cannot give the UUID", async () => {
    await expect(pack("script", "#!/bin/sh\necho not a daemon at all\n")).rejects.toThrow("Mach-O");
    await expect(pack("bare", machO(1, 0x2b))).rejects.toThrow("LC_UUID");
  });

  it.runIf(process.platform === "darwin")(
    "keeps a real program signable and runnable",
    async () => {
      const source = path.join(dir, "main.c");
      const built = path.join(dir, "built");
      writeFileSync(source, "int main(void) { return 0; }\n");
      execFileSync("cc", [source, "-o", built]);
      const file = await pack("real", readFileSync(built));
      execFileSync("codesign", ["--force", "--sign", "-", file], { stdio: "ignore" });
      execFileSync("codesign", ["--verify", "--strict", file]);
      execFileSync(file);
      const uuid = (f) =>
        execFileSync("dwarfdump", ["--uuid", f], { encoding: "utf8" }).split(" ")[1];
      expect(uuid(file)).not.toBe(uuid(built));
    },
  );
});
