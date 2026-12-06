import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { describe, expect, it } from "vitest";
import { parseRustPassthroughCliArgs, runRustPassthroughCli } from "./rust-passthrough";

const exe = "/Applications/Paseo RS.app/Contents/MacOS/Paseo RS";

function parse(args: string[], forceCli = false): string[] | null {
  return parseRustPassthroughCliArgs({ argv: [exe, ...args], isDefaultApp: false, forceCli });
}

describe("Paseo RS CLI passthrough", () => {
  it("starts the app for a plain launch", () => {
    expect(parse([])).toBeNull();
    expect(parse(["-psn_0_12345"])).toBeNull();
  });

  it("ignores Chromium and Electron switches instead of running the CLI", () => {
    expect(parse(["--user-data-dir=/tmp/paseo-profile"])).toBeNull();
    expect(parse(["--enable-logging", "--v=1"])).toBeNull();
    expect(parse(["--inspect=9229"])).toBeNull();
  });

  it("starts the app for project paths and deep links", () => {
    expect(parse(["/Users/me/code/project"])).toBeNull();
    expect(parse(["--open-project", "/Users/me/code/project"])).toBeNull();
    expect(parse(["paseo://agent/abc"])).toBeNull();
  });

  it("passes subcommands and the CLI's global flags to the Rust binary", () => {
    expect(parse(["daemon", "status"])).toEqual(["daemon", "status"]);
    expect(parse(["--no-sandbox", "ls"])).toEqual(["ls"]);
    expect(parse(["--json", "terminal", "ls"])).toEqual(["--json", "terminal", "ls"]);
    expect(parse(["--url=ws://localhost:7767/ws", "ls"])).toEqual([
      "--url=ws://localhost:7767/ws",
      "ls",
    ]);
    expect(parse(["--version"])).toEqual(["--version"]);
  });

  it("runs anything when PASEO_DESKTOP_CLI forces the CLI", () => {
    expect(parse([], true)).toEqual([]);
    expect(parse(["--user-data-dir=/x"], true)).toEqual(["--user-data-dir=/x"]);
  });

  it.skipIf(process.platform === "win32")(
    "runs the binary with the args and returns its exit code",
    async () => {
      const dir = mkdtempSync(path.join(os.tmpdir(), "paseo-rs-cli-"));
      try {
        const binary = path.join(dir, "paseo");
        writeFileSync(binary, '#!/bin/sh\n[ "$1 $2" = "daemon status" ] && exit 3\nexit 9\n', {
          mode: 0o755,
        });
        expect(await runRustPassthroughCli(binary, ["daemon", "status"])).toBe(3);
        expect(await runRustPassthroughCli(binary, ["other"])).toBe(9);
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    },
  );
});
