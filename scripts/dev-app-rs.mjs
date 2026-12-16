import { execFile, spawn } from "node:child_process";
import { randomBytes } from "node:crypto";
import { once } from "node:events";
import { realpath } from "node:fs/promises";
import { createServer } from "node:http";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const run = promisify(execFile);
const appOrigin = "http://localhost:8091";
const daemonOrigin = "http://localhost:7767";
const appRoot = await realpath(fileURLToPath(new URL("../packages/app/", import.meta.url)));
const headers = { "Cache-Control": "no-store", "Referrer-Policy": "no-referrer" };
const cli = process.env.PASEO_RS_BIN || "paseo-rs";

async function expoIsReady() {
  const status = await fetch(`${appOrigin}/status`, {
    redirect: "error",
    signal: AbortSignal.timeout(1000),
  }).catch(() => null);
  if (status === null) return false;
  if (!status.ok || status.headers.get("x-react-native-project-root") !== appRoot) {
    throw new Error(`${appOrigin} is already serving another project.`);
  }
  return true;
}

async function redeemBrowserLogin() {
  const { stdout } = await run(
    cli,
    ["--json", "token", "issue", "--name", "local-web", "--web", "--url", "ws://localhost:7767/ws"],
    { timeout: 10_000 },
  );
  const login = new URL(JSON.parse(stdout).url);
  const code = login.searchParams.get("code");
  if (login.origin !== daemonOrigin || login.pathname !== "/login" || !code) {
    throw new Error("Unexpected RS browser login URL.");
  }
  const response = await fetch(`${daemonOrigin}/login`, {
    method: "POST",
    headers: { Origin: appOrigin },
    body: new URLSearchParams({ code }),
    redirect: "manual",
    signal: AbortSignal.timeout(5000),
  });
  const cookie = response.headers.get("set-cookie");
  if (response.status !== 303 || !cookie?.startsWith("paseo_token=")) {
    throw new Error(
      `RS browser login failed (HTTP ${response.status}). Check the origin allowlist.`,
    );
  }
  return cookie;
}

async function openSignedInBrowser() {
  // The browser receives the daemon's HttpOnly cookie from a single-use loopback URL.
  // Cookies are scoped to the hostname, so keep localhost on all three ports.
  let loginPath = `/${randomBytes(32).toString("hex")}`;
  const server = createServer(async (req, res) => {
    if (req.method !== "GET" || req.headers.host !== authority || req.url !== loginPath) {
      res.writeHead(404, headers).end();
      return;
    }
    loginPath = null;
    try {
      const cookie = await redeemBrowserLogin();
      res.writeHead(303, { ...headers, "Set-Cookie": cookie, Location: appOrigin }).end();
    } catch (error) {
      const message =
        error instanceof Error && error.code === "ENOENT"
          ? "Install the paseo-rs CLI or set PASEO_RS_BIN to its path."
          : "RS sign-in failed. Check that the daemon is running and allows http://localhost:8091.";
      console.error(message);
      res.writeHead(502, { ...headers, "Content-Type": "text/plain; charset=utf-8" }).end(message);
      failed = true;
    } finally {
      server.close();
    }
  });
  let authority;
  let failed = false;
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const closed = once(server, "close");
  authority = `localhost:${server.address().port}`;
  const timer = setTimeout(() => server.close(), 30_000);
  try {
    await run(process.platform === "darwin" ? "open" : "xdg-open", [
      `http://${authority}${loginPath}`,
    ]);
    await closed;
    if (loginPath) throw new Error("The browser did not complete local sign-in.");
    if (failed) process.exitCode = 1;
  } finally {
    clearTimeout(timer);
    server.close();
  }
}

let expo;
try {
  if (process.argv.includes("--setup")) {
    const { setupLocalRsWeb } = await import("./setup-local-rs-web.mjs");
    await setupLocalRsWeb({ cli, appOrigin, daemonOrigin });
  }
  if (!(await expoIsReady())) {
    expo = spawn("npm", ["run", "dev:web:rs", "--workspace=@getpaseo/app"], {
      env: { ...process.env, BROWSER: "none" },
      stdio: "inherit",
    });
    for (let attempt = 0; !(await expoIsReady()); attempt += 1) {
      if (expo.exitCode !== null || attempt === 60) {
        throw new Error("The RS web app did not start.");
      }
      await delay(500);
    }
  }
  if (process.env.BROWSER !== "none") await openSignedInBrowser();
  if (expo && expo.exitCode === null) await once(expo, "exit");
} catch (error) {
  // CLI failures can include the one-time URL in their captured output.
  console.error(
    error?.message?.startsWith("Command failed") ? "Could not open the browser." : error.message,
  );
  expo?.kill();
  process.exitCode = 1;
}
