import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { expect, it } from "vitest";

const APP_SOURCE = fileURLToPath(new URL("../../../packages/app/src", import.meta.url));

// Metro resolves these for a Rust build; the app's typecheck reads the TypeScript client instead,
// so a name the adapter lacks is `undefined` in the running app and nothing reports it earlier.
const ENTRIES: Record<string, () => Promise<object>> = {
  "@getpaseo/client": () => import("../src/index"),
  "@getpaseo/client/internal/daemon-client": () => import("../src/daemon-client"),
  "@getpaseo/client/internal/daemon-client-websocket-transport": () =>
    import("../src/websocket-transport"),
  "@getpaseo/client/internal/hosts": () => import("../src/hosts"),
};

// Device keys sign in to TypeScript hosts. RS hosts use tokens and never ask the app for one.
const NOT_NEEDED = new Set([
  "generateDeviceKeypair",
  "parseDeviceKeypairJson",
  "serializeDeviceKeypairJson",
]);

function valueImports(source: string): Array<{ entry: string; name: string }> {
  return [
    ...source.matchAll(
      /(?:import|export)\s+(type\s+)?\{([^}]*)\}\s*from\s*"(@getpaseo\/client[^"]*)"/g,
    ),
  ].flatMap(([, typeOnly, names, entry]) =>
    typeOnly
      ? []
      : names
          .split(",")
          .map((name) => name.trim())
          .filter((name) => name && !name.startsWith("type "))
          .map((name) => ({ entry, name: name.split(" as ")[0].trim() })),
  );
}

it("exports every client value the app imports", async () => {
  const files = readdirSync(APP_SOURCE, { recursive: true, encoding: "utf8" }).filter(
    (file) => /\.tsx?$/.test(file) && !/\.test\.tsx?$/.test(file) && !/(^|\/)test\//.test(file),
  );
  const missing = new Set<string>();
  let checked = 0;
  for (const file of files) {
    for (const { entry, name } of valueImports(readFileSync(join(APP_SOURCE, file), "utf8"))) {
      checked += 1;
      if (NOT_NEEDED.has(name)) continue;
      const exported = await ENTRIES[entry]?.();
      if (!exported || !(name in exported)) missing.add(`${name} from ${entry} (${file})`);
    }
  }
  expect(checked).toBeGreaterThan(20);
  expect([...missing]).toEqual([]);
});
