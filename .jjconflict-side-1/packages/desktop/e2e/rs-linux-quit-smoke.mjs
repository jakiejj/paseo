// Launch Paseo RS's packaged Linux app, verify its bundled Rust daemon reaches the app, then
// close the window and verify the daemon exits with it. Run as an unprivileged user under Xvfb.
// Usage: node rs-linux-quit-smoke.mjs "<path to Paseo RS>"
import { spawn } from "node:child_process";
import { existsSync, mkdtempSync, readFileSync, rmSync } from "node:fs";
import net from "node:net";
import { once } from "node:events";
import os from "node:os";
import path from "node:path";
import { chromium } from "playwright";

const executable = process.argv[2];
if (!executable || !existsSync(executable)) throw new Error(`No app at ${executable}`);
if (process.getuid?.() === 0) throw new Error("Launch the smoke as an unprivileged user");

const temp = mkdtempSync(path.join(os.tmpdir(), "paseo-rs-linux-smoke-"));
const home = path.join(temp, "home");
const cdpPort = await reserveLocalPort();
const app = spawn(
  "xvfb-run",
  ["-a", "--server-args=-screen 0 1280x800x24", executable, `--remote-debugging-port=${cdpPort}`],
  {
    env: {
      ...process.env,
      PASEO_RS_HOME: home,
      PASEO_ELECTRON_USER_DATA_DIR: path.join(temp, "user-data"),
      PASEO_ELECTRON_FLAGS: "--disable-gpu",
    },
    stdio: "inherit",
  },
);

let exitCode = null;
let daemonPid = null;
app.on("exit", (code) => {
  exitCode = code ?? 0;
});

function read(name) {
  try {
    return readFileSync(path.join(home, name), "utf8");
  } catch {
    return "";
  }
}

function isAlive(pid) {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return typeof error === "object" && error !== null && "code" in error && error.code === "EPERM";
  }
}

async function waitFor(readValue, timeoutMs, label) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const value = readValue();
    if (value !== null) return value;
    if (exitCode !== null) throw new Error(`App exited (${exitCode}) before ${label}`);
    await new Promise((resolve) => setTimeout(resolve, 500));
  }
  throw new Error(`Timed out waiting for ${label}`);
}

async function reserveLocalPort() {
  const server = net.createServer();
  server.unref();
  const listening = once(server, "listening");
  server.listen(0, "127.0.0.1");
  await listening;
  const address = server.address();
  if (!address || typeof address === "string") {
    server.close();
    throw new Error("Could not reserve a CDP port");
  }
  const closed = once(server, "close");
  server.close();
  await closed;
  return address.port;
}

try {
  const pid = await waitFor(
    () => {
      const raw = read("desktop-launch.json");
      if (!raw) return null;
      const launch = JSON.parse(raw);
      return typeof launch.pid === "number" ? launch.pid : null;
    },
    180_000,
    "the daemon launch record",
  );
  daemonPid = pid;
  await waitFor(
    () => (read("daemon.log").includes('caller="desktop"') ? true : null),
    120_000,
    "the app connection",
  );
  if (!isAlive(pid)) throw new Error("The Rust daemon exited before the window connected");

  const browser = await chromium.connectOverCDP(`http://127.0.0.1:${cdpPort}`);
  try {
    const pages = browser.contexts().flatMap((context) => context.pages());
    if (pages.length === 0) throw new Error("Paseo RS opened no renderer windows");
    await Promise.all(pages.map((page) => page.close().catch(() => {})));
  } finally {
    await browser.close();
  }

  await waitFor(() => (exitCode === null ? null : exitCode), 90_000, "Paseo RS to quit");
  await waitFor(() => (!isAlive(pid) ? true : null), 30_000, `daemon pid ${pid} to exit`);
  console.log(`PASS: Linux Paseo RS quit stopped its Rust daemon (pid ${pid})`);
} catch (error) {
  for (const name of ["desktop-launch.log", "daemon.log"]) {
    const contents = read(name);
    if (contents) console.error(`----- ${name} -----\n${contents.slice(-5000)}`);
  }
  app.kill("SIGTERM");
  throw error;
} finally {
  if (exitCode === null) app.kill("SIGTERM");
  if (daemonPid !== null && isAlive(daemonPid)) process.kill(daemonPid, "SIGTERM");
  rmSync(temp, { recursive: true, force: true });
}
