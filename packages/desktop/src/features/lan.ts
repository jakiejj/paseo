// RS Mac LAN gateway. Keep the ordinary plaintext daemon listener on loopback.
import { execFile, spawn } from "node:child_process";
import { createHash, randomBytes, X509Certificate } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { connect, isIPv4 } from "node:net";
import { hostname, networkInterfaces } from "node:os";
import { join } from "node:path";
import { createServer, type TLSSocket } from "node:tls";
import { promisify } from "node:util";

const digest = (value: string) => createHash("sha256").update(value).digest("hex");
export function onLan(local: string, remote: string, interfaces = networkInterfaces()) {
  if (!isIPv4(local) || !isIPv4(remote)) return false;
  const number = (ip: string) => ip.split(".").reduce((v, b) => (v << 8) | Number(b), 0);
  return Object.entries(interfaces).some(
    ([name, addresses]) =>
      /^en\d+$/.test(name) &&
      addresses?.some(
        (a) =>
          !a.internal &&
          a.address === local &&
          a.netmask !== "0.0.0.0" &&
          ((number(local) ^ number(remote)) & number(a.netmask)) === 0,
      ),
  );
}

interface Device {
  name: string;
  hash: string;
  added: string;
}
interface Settings {
  label?: string;
  enabled: boolean;
  devices: Device[];
}
export interface LanActions<Grant = unknown> {
  approve(code: string): Promise<boolean>;
  /** A single-use invitation for `grant`, expiring after `expiresInMs`. */
  invite(grant: Grant, expiresInMs: number): Promise<string>;
  /** Redeem `invite` for a fresh device token named `name`. */
  redeem(invite: string, name: string): Promise<string>;
  revoke(name: string): Promise<void>;
  port(): Promise<number>;
  failure(): void;
}

const network = {
  host: "0.0.0.0",
  accept: (local: string, remote: string) => onLan(local, remote),
  advertise(name: string, port: number, failed: () => void) {
    const ad = spawn("/usr/bin/dns-sd", ["-R", name, "_paseo-rs._tcp", "local.", String(port)], {
      stdio: "ignore",
    });
    ad.once("error", failed);
    ad.once("exit", failed);
    return () => {
      ad.kill();
    };
  },
};
/** How long Pair iPhone stays open, and its invitation with it. */
const PAIR_WINDOW_MS = 120000;

export class LanGateway<Grant = unknown> {
  private readonly settings: Settings;
  private readonly file: string;
  private server?: ReturnType<typeof createServer>;
  private unpublish?: () => void;
  private sockets = new Map<TLSSocket, string>();
  private until = 0;
  /** The invitation the open pairing window redeems for the approved phone. */
  private invitation?: string;
  private approving = false;
  private starting?: Promise<void>;
  constructor(
    private readonly dir: string,
    private readonly actions: LanActions<Grant>,
    private readonly net = network,
  ) {
    this.file = join(dir, "devices.json");
    this.settings = existsSync(this.file)
      ? JSON.parse(readFileSync(this.file, "utf8"))
      : { enabled: false, devices: [] };
  }
  get devices(): readonly Device[] {
    return this.settings.devices;
  }
  get enabled() {
    return this.settings.enabled;
  }
  private save() {
    const tmp = this.file + ".tmp";
    writeFileSync(tmp, JSON.stringify(this.settings), { mode: 0o600 });
    renameSync(tmp, this.file);
  }
  async revoke(name: string) {
    const device = this.devices.find((d) => d.name === name);
    if (!device) return;
    await this.actions.revoke(name);
    for (const [socket, hash] of this.sockets) if (hash === device.hash) socket.destroy();
    this.settings.devices = this.settings.devices.filter((d) => d.name !== name);
    this.save();
  }
  stop(disable = false) {
    this.until = 0;
    this.invitation = undefined;
    this.unpublish?.();
    this.unpublish = undefined;
    this.server?.close();
    this.server = undefined;
    for (const socket of this.sockets.keys()) socket.destroy();
    if (disable) {
      this.settings.enabled = false;
      this.save();
    }
  }
  /** Listen; with `grant`, also open a pairing window whose phone gets that grant. */
  async start(grant?: Grant) {
    if (!this.server) {
      this.starting ??= this.listen().finally(() => {
        this.starting = undefined;
      });
      await this.starting;
    }
    if (grant !== undefined) {
      this.invitation = await this.actions.invite(grant, PAIR_WINDOW_MS);
      this.until = Date.now() + PAIR_WINDOW_MS;
    }
    this.settings.enabled = true;
    this.save();
  }
  private async listen() {
    mkdirSync(this.dir, { recursive: true, mode: 0o700 });
    const key = join(this.dir, "key.pem"),
      cert = join(this.dir, "cert.pem");
    if (!existsSync(key) || !existsSync(cert)) {
      await promisify(execFile)("/usr/bin/openssl", [
        "req",
        "-new",
        "-x509",
        "-nodes",
        "-newkey",
        "rsa:2048",
        "-sha256",
        "-days",
        "3650",
        "-subj",
        "/CN=Paseo LAN",
        "-keyout",
        key,
        "-out",
        cert,
      ]);
    }
    const pem = readFileSync(cert);
    const pin = new X509Certificate(pem).fingerprint256
      .replaceAll(":", "")
      .toLowerCase()
      .slice(0, 32);
    const name = (this.settings.label ??=
      (hostname().split(".")[0] ?? "")
        .toLowerCase()
        .replace(/[^a-z0-9]/g, "")
        .slice(0, 24) || "mac");
    const server = createServer(
      { cert: pem, key: readFileSync(key), minVersion: "TLSv1.3", handshakeTimeout: 5000 },
      (socket) => {
        if (
          this.server !== server ||
          !this.net.accept(socket.localAddress ?? "", socket.remoteAddress ?? "")
        ) {
          socket.destroy();
          return;
        }
        this.handle(socket);
      },
    );
    server.prependListener("connection", (socket) => {
      if (!this.net.accept(socket.localAddress ?? "", socket.remoteAddress ?? "")) socket.destroy();
    });
    server.maxConnections = 32;
    await new Promise<void>((resolve, reject) => {
      server.once("error", reject);
      server.listen(0, this.net.host, () => {
        server.off("error", reject);
        resolve();
      });
    });
    this.server = server;
    const addr = server.address();
    if (!addr || typeof addr === "string") throw new Error("Missing LAN port");
    const failed = () => {
      if (this.server === server) {
        this.stop();
        this.actions.failure();
      }
    };
    this.unpublish = this.net.advertise(name + "-" + pin, addr.port, failed);
    server.on("error", failed);
  }
  private handle(socket: TLSSocket) {
    this.sockets.set(socket, "");
    socket.on("error", () => socket.destroy());
    socket.once("close", () => this.sockets.delete(socket));
    socket.setTimeout(8000, () => socket.destroy());
    let line = "";
    const read = (bytes: Buffer) => {
      line += bytes.toString("utf8");
      if (line.length > 160) {
        socket.destroy();
        return;
      }
      if (!line.includes("\n")) return;
      socket.off("data", read);
      socket.pause();
      void this.request(socket, line).catch(() => socket.destroy());
    };
    socket.on("data", read);
  }
  private async request(socket: TLSSocket, line: string) {
    if (line === "PAIR\n" && Date.now() < this.until && !this.approving) {
      this.approving = true;
      const deadline = this.until;
      socket.setTimeout(90000);
      try {
        const code = socket
          .exportKeyingMaterial(4, "EXPORTER-Paseo-LAN-v1", Buffer.alloc(0))
          .toString("hex")
          .toUpperCase();
        if (
          !(await this.actions.approve(code)) ||
          socket.destroyed ||
          this.until !== deadline ||
          Date.now() >= deadline
        ) {
          socket.destroy();
          return;
        }
        this.until = 0;
        const invitation = this.invitation;
        this.invitation = undefined;
        if (!invitation) {
          socket.destroy();
          return;
        }
        const name = "lan-iphone-" + randomBytes(8).toString("hex");
        const token = await this.actions.redeem(invitation, name);
        if (socket.destroyed || !this.settings.enabled) {
          await this.actions.revoke(name);
          return;
        }
        this.settings.devices.push({ name, hash: digest(token), added: new Date().toISOString() });
        try {
          this.save();
        } catch {
          this.settings.devices = this.devices.filter((d) => d.name !== name);
          await this.actions.revoke(name);
          socket.destroy();
          return;
        }
        socket.end(token + "\n");
      } finally {
        this.approving = false;
      }
      return;
    }
    const token = /^OPEN (psk_[0-9a-f]+)\n$/.exec(line)?.[1];
    if (!token || !this.devices.some((d) => d.hash === digest(token))) {
      socket.destroy();
      return;
    }
    this.sockets.set(socket, digest(token));
    const port = await this.actions.port();
    if (socket.destroyed) return;
    const target = connect(port, "127.0.0.1", () => {
      socket.setTimeout(0);
      socket.write("OK\n");
      socket.pipe(target).pipe(socket);
    });
    target.on("error", () => socket.destroy());
    socket.once("close", () => target.destroy());
    target.once("close", () => socket.end());
  }
}
