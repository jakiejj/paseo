// Paseo RS quit smoke for Windows: launch the packaged app, wait until its Rust daemon is up and
// the window has connected, close the window, and require that quitting also ended the daemon.
// On Windows the daemon's lock makes daemon.pid unreadable and `paseo daemon stop` has no
// implementation, so this proves the desktop-launch.json + `taskkill /T /F` path end to end.
// Usage: node rs-windows-quit-smoke.mjs "<path to Paseo RS.exe>"
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { chromium } from "playwright";

const exe = process.argv[2];
if (!exe || !existsSync(exe)) throw new Error(`No app at ${exe}`);

const tmp = mkdtempSync(path.join(os.tmpdir(), "paseo-rs-quit-"));
const home = path.join(tmp, "home");
const env = {
  ...process.env,
  PASEO_RS_HOME: home,
  APPDATA: path.join(tmp, "appdata"),
  LOCALAPPDATA: path.join(tmp, "localappdata"),
};

const app = spawn(exe, ["--remote-debugging-port=9333"], { env, stdio: "inherit" });
let appExit = null;
app.on("exit", (code) => {
  appExit = code ?? 0;
});

function alive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return error.code === "EPERM";
  }
}

function read(file) {
  try {
    return readFileSync(path.join(home, file), "utf8");
  } catch {
    return "";
  }
}

async function waitFor(check, ms, what) {
  const deadline = Date.now() + ms;
  for (;;) {
    const value = check();
    if (value) return value;
    if (Date.now() > deadline) throw new Error(`Timed out waiting for ${what}`);
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
}

function dumpLogs() {
  for (const file of ["desktop-launch.log", "daemon.log"]) {
    console.log(`----- ${file} -----\n${read(file).slice(-4000)}`);
  }
}

try {
  const pid = await waitFor(
    () => (read("desktop-launch.json") ? JSON.parse(read("desktop-launch.json")).pid : null),
    180_000,
    "the daemon launch record",
  );
  console.log("daemon pid", pid);
  await waitFor(
    () => read("daemon.log").includes('caller="desktop"'),
    120_000,
    "the window to connect",
  );
  if (!alive(pid)) throw new Error("The daemon is not running before quit");

  const browser = await chromium.connectOverCDP("http://127.0.0.1:9333");
  const pages = browser.contexts().flatMap((context) => context.pages());
  console.log(
    "windows",
    pages.map((page) => page.url()),
  );
  await Promise.all(pages.map((page) => page.close().catch(() => {})));

  await waitFor(() => appExit !== null, 90_000, "the app to quit");
  console.log("app exited with", appExit);
  await waitFor(() => !alive(pid), 30_000, `daemon pid ${pid} to exit after quit`);
  console.log(`PASS: quitting Paseo RS stopped its daemon (pid ${pid})`);
  process.exit(0);
} catch (error) {
  console.error(`FAIL: ${error.message}`);
  dumpLogs();
  app.kill();
  process.exit(1);
}
