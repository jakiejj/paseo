// `et://` addresses (V5). Mirrors `EtAddress` in rust/crates/cluster/src/et.rs so the app, the
// CLI and cluster join codes agree on syntax and on the canonical form.
//
// `et://user@host[:et_port][?ssh=PORT&port=PORT]`: `et_port` is the remote etserver (2022),
// `ssh` its SSH port (22), `port` the daemon's loopback listen port on that host (7767). The CLI
// falls back to `$USER`; a phone has no such default, so the app requires the user.

export const ET_SCHEME = "et://";
export const DEFAULT_ET_PORT = 2022;
export const DEFAULT_SSH_PORT = 22;
export const DEFAULT_DAEMON_PORT = 7767;

export interface EtAddress {
  user: string | null;
  /** Hostname or IP, IPv6 without brackets. */
  host: string;
  etPort: number;
  sshPort: number;
  daemonPort: number;
}

export type EtAddressParseResult = { ok: true; address: EtAddress } | { ok: false; error: string };

export function isEtAddress(input: string): boolean {
  return input.trim().slice(0, ET_SCHEME.length).toLowerCase() === ET_SCHEME;
}

function hasControlOrSpace(value: string): boolean {
  for (const ch of value) {
    const code = ch.codePointAt(0) ?? 0;
    if (code <= 0x20 || (code >= 0x7f && code <= 0x9f) || /\s/u.test(ch)) return true;
  }
  return false;
}

function parsePort(value: string): number | null {
  if (!/^\d{1,5}$/.test(value)) return null;
  const port = Number(value);
  return port >= 1 && port <= 65535 ? port : null;
}

export function parseEtAddress(input: string): EtAddressParseResult {
  const a = input.trim();
  if (!isEtAddress(a)) return { ok: false, error: "Not an et:// address" };
  const split = splitAddress(a.slice(ET_SCHEME.length));
  if (!split.ok) return split;
  const authority = parseAuthority(split.authority);
  if (!authority.ok) return authority;
  const etPort = parseEtPort(authority.etPortText);
  if (!etPort.ok) return etPort;
  const query = parseAddressQuery(split.query);
  if (!query.ok) return query;
  return {
    ok: true,
    address: { ...authority.address, etPort: etPort.port, ...query.ports },
  };
}

interface Failure {
  ok: false;
  error: string;
}

function splitAddress(rest: string): { ok: true; authority: string; query: string } | Failure {
  let query = "";
  const q = rest.indexOf("?");
  if (q >= 0) {
    query = rest.slice(q + 1);
    rest = rest.slice(0, q);
  }
  const slash = rest.indexOf("/");
  const authority = slash >= 0 ? rest.slice(0, slash) : rest;
  const path = slash >= 0 ? rest.slice(slash) : "";
  if (!["", "/", "/ws", "/ws/"].includes(path)) {
    return { ok: false, error: "et:// addresses take no path" };
  }
  return { ok: true, authority, query };
}

function parseAuthority(
  authority: string,
): { ok: true; address: Pick<EtAddress, "user" | "host">; etPortText: string | null } | Failure {
  const at = authority.lastIndexOf("@");
  const user = at >= 0 ? authority.slice(0, at) : null;
  const hostport = at >= 0 ? authority.slice(at + 1) : authority;
  if (user !== null && (user.length === 0 || hasControlOrSpace(user) || user.includes(":"))) {
    return { ok: false, error: "Bad user name" };
  }
  const parsedHost = parseHostPort(hostport);
  if (!parsedHost.ok) return parsedHost;
  return {
    ok: true,
    address: { user, host: parsedHost.host },
    etPortText: parsedHost.etPortText,
  };
}

function parseHostPort(
  hostport: string,
): { ok: true; host: string; etPortText: string | null } | Failure {
  let host: string;
  let etPortText: string | null = null;
  if (hostport.startsWith("[")) {
    const close = hostport.indexOf("]");
    if (close < 0) return { ok: false, error: "Unclosed [" };
    host = hostport.slice(1, close);
    const after = hostport.slice(close + 1);
    if (after !== "") {
      if (!after.startsWith(":")) return { ok: false, error: "Unexpected text after ]" };
      etPortText = after.slice(1);
    }
  } else {
    const colon = hostport.indexOf(":");
    if (colon >= 0) {
      etPortText = hostport.slice(colon + 1);
      if (etPortText.includes(":")) {
        return { ok: false, error: "Put an IPv6 host in brackets" };
      }
      host = hostport.slice(0, colon);
    } else {
      host = hostport;
    }
  }
  if (host.length === 0 || host.length > 253 || hasControlOrSpace(host) || /[/@[\]?#]/.test(host)) {
    return { ok: false, error: "Bad host" };
  }
  return { ok: true, host, etPortText };
}

function parseEtPort(value: string | null): { ok: true; port: number } | Failure {
  if (value === null) return { ok: true, port: DEFAULT_ET_PORT };
  const port = parsePort(value);
  return port === null ? { ok: false, error: `Bad et port "${value}"` } : { ok: true, port };
}

function parseAddressQuery(
  query: string,
): { ok: true; ports: Pick<EtAddress, "sshPort" | "daemonPort"> } | Failure {
  let sshPort = DEFAULT_SSH_PORT;
  let daemonPort = DEFAULT_DAEMON_PORT;
  for (const kv of query.split("&")) {
    if (kv === "") continue;
    const eq = kv.indexOf("=");
    const key = eq >= 0 ? kv.slice(0, eq) : kv;
    const value = eq >= 0 ? kv.slice(eq + 1) : null;
    if (value === null || (key !== "ssh" && key !== "port")) {
      return { ok: false, error: `Unknown option "${kv}" (known: ssh=, port=)` };
    }
    const port = parsePort(value);
    if (port === null) {
      const label = key === "ssh" ? "ssh" : "daemon";
      return { ok: false, error: `Bad ${label} port "${value}"` };
    }
    if (key === "ssh") sshPort = port;
    else daemonPort = port;
  }
  return { ok: true, ports: { sshPort, daemonPort } };
}

function bracketedHost(host: string): string {
  return host.includes(":") ? `[${host}]` : host;
}

/** Canonical form: defaults left out, so equal addresses compare equal. */
export function formatEtAddress(address: EtAddress): string {
  let out = ET_SCHEME;
  if (address.user !== null) out += `${address.user}@`;
  out += bracketedHost(address.host);
  if (address.etPort !== DEFAULT_ET_PORT) out += `:${address.etPort}`;
  const query: string[] = [];
  if (address.sshPort !== DEFAULT_SSH_PORT) query.push(`ssh=${address.sshPort}`);
  if (address.daemonPort !== DEFAULT_DAEMON_PORT) query.push(`port=${address.daemonPort}`);
  if (query.length > 0) out += `?${query.join("&")}`;
  return out;
}

/** Canonical form of `input`, or null when it does not parse. */
export function normalizeEtAddress(input: string): string | null {
  const parsed = parseEtAddress(input);
  return parsed.ok ? formatEtAddress(parsed.address) : null;
}

/** The URL a WebSocket over the tunnel asks for: a loopback connection on the far host. */
export function etWebSocketUrl(address: EtAddress): string {
  return `ws://127.0.0.1:${address.daemonPort}/ws`;
}

/** `[host]:port` key used for host-key pins, like OpenSSH known_hosts for non-22 ports. */
export function etHostKeyPinKey(address: EtAddress): string {
  return address.sshPort === DEFAULT_SSH_PORT
    ? address.host
    : `[${address.host}]:${address.sshPort}`;
}
