import { deepStrictEqual } from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdir, mkdtemp, readFile, rename, rm, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { promisify } from "node:util";
import { parse } from "smol-toml";

const run = promisify(execFile);
const label = "sh.paseo.rs.daemon";

async function addBrowserOrigin(configPath, appOrigin) {
  let original;
  try {
    original = await readFile(configPath, "utf8");
  } catch (error) {
    if (error.code !== "ENOENT") throw error;
    original = "";
  }
  const config = parse(original);
  config.server ??= {};
  const allowed = (config.server.allowed_origins ??= []);
  if (allowed.includes(appOrigin)) return;
  const quotedOrigin = JSON.stringify(appOrigin);
  const server = /^[\t ]*\[server\][\t ]*(?:#[^\n]*)?\r?$/m.exec(original);
  let updated;
  if (server) {
    const start = server.index + server[0].length;
    const remaining = original.slice(start);
    const nextTable = remaining.search(/^\s*\[/m);
    const section = nextTable < 0 ? remaining : remaining.slice(0, nextTable);
    const origins = /^[\t ]*allowed_origins[\t ]*=[\t ]*\[/m;
    const replacement = origins.test(section)
      ? section.replace(origins, (prefix) => `${prefix}${quotedOrigin}, `)
      : `\nallowed_origins = [${quotedOrigin}]${section}`;
    updated = original.slice(0, start) + replacement + remaining.slice(section.length);
  } else {
    updated = `${original.trimEnd()}\n\n[server]\nallowed_origins = [${quotedOrigin}]\n`;
  }
  allowed.unshift(appOrigin);
  deepStrictEqual(parse(updated), config, "Could not safely update the RS origin list.");

  const staging = await mkdtemp(join(resolve(configPath, ".."), ".web-config-"));
  try {
    const staged = join(staging, "config.toml");
    await writeFile(staged, updated, { mode: 0o600 });
    await rename(staged, configPath);
  } finally {
    await rm(staging, { recursive: true, force: true });
  }
}

async function originStatus(daemonOrigin, appOrigin) {
  // An invalid code reaches authentication only after the daemon accepts the origin.
  const response = await fetch(`${daemonOrigin}/login`, {
    method: "POST",
    headers: { Origin: appOrigin },
    body: new URLSearchParams({ code: "" }),
    redirect: "manual",
    signal: AbortSignal.timeout(1000),
  }).catch(() => null);
  return response?.status;
}

export async function setupLocalRsWeb({ cli, appOrigin, daemonOrigin }) {
  const status = await originStatus(daemonOrigin, appOrigin);
  if (status === 401) return;
  if (status !== undefined && status !== 403) {
    throw new Error(`Unexpected response (HTTP ${status}) from the RS daemon at ${daemonOrigin}.`);
  }
  const home = process.env.PASEO_RS_HOME || join(homedir(), ".paseo-rs");
  const domain = `gui/${process.getuid()}`;
  const service = `${domain}/${label}`;
  const loaded = await run("launchctl", ["print", service]).then(
    () => true,
    () => false,
  );
  if (status === 403) {
    if (!loaded) throw new Error("Start the local RS daemon as a launchd service before setup.");
    const { stdout } = await run(cli, [
      "--json",
      "daemon",
      "status",
      "--url",
      "ws://localhost:6866/ws",
    ]);
    const daemon = JSON.parse(stdout);
    if (
      resolve(daemon.home) !== resolve(home) ||
      daemon.listen?.split(",")[0] !== "127.0.0.1:6866"
    ) {
      throw new Error("The RS CLI and the browser are targeting different daemons.");
    }
  }
  await mkdir(home, { recursive: true, mode: 0o700 });
  const plist = join(homedir(), "Library", "LaunchAgents", `${label}.plist`);
  if (!loaded) {
    const exists = await readFile(plist).then(
      () => true,
      (error) => {
        if (error.code !== "ENOENT") throw error;
        return false;
      },
    );
    if (!exists) await run(cli, ["daemon", "install"]);
  }
  await addBrowserOrigin(join(home, "config.toml"), appOrigin);
  if (status === 403) {
    console.log("Restarting the local RS daemon to apply the browser origin.");
    await run(cli, ["daemon", "stop", "--timeout", "30"]);
  } else if (loaded) {
    await run("launchctl", ["kickstart", service]);
  } else {
    await run("launchctl", ["bootstrap", domain, plist]);
  }
  for (let attempt = 0; attempt < 60; attempt += 1) {
    if ((await originStatus(daemonOrigin, appOrigin)) === 401) return;
    await delay(500);
  }
  throw new Error("The local RS daemon did not accept the browser origin after setup.");
}
