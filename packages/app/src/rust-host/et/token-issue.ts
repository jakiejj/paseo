// The client token the app gets over its own SSH session (DESIGN.md D6). `token.issue` on the
// WebSocket needs a token already, so a phone that has never paired runs the CLI on the host.
// Mirrors `token_issue_command` / `parse_token_output` in rust/crates/cluster/src/et.rs.

const TOKEN_NAME = /^[A-Za-z0-9._:@-]{1,64}$/;

export function isValidTokenName(name: string): boolean {
  return TOKEN_NAME.test(name);
}

/**
 * The remote command; a login shell so `paseo` is on PATH. Prefers `paseo-rs`: hosts that keep the
 * TypeScript `paseo` CLI install the Rust one under that name. Throws on a bad name.
 */
export function tokenIssueCommand(name: string): string {
  if (!isValidTokenName(name)) {
    throw new Error(`Token name ${JSON.stringify(name)}: use letters, digits and . _ : @ -`);
  }
  return `sh -lc 'PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"; exec "$(command -v paseo-rs || echo paseo)" token issue --json --name ${name}'`;
}

/** A token name for this device: `<prefix>-<random>`, inside the allowed alphabet. */
export function deviceTokenName(prefix: string, random: () => number = Math.random): string {
  const base = prefix.replace(/[^A-Za-z0-9._:@-]+/g, "-").slice(0, 40) || "paseo-app";
  const suffix = Math.floor(random() * 0x100000000)
    .toString(16)
    .padStart(8, "0");
  return `${base}-${suffix}`;
}

/**
 * The token from `paseo token issue --json` output. A login shell may print a motd first, so
 * parsing starts at the first line that opens a JSON object, which may span several lines.
 */
export function parseTokenIssueOutput(output: string): string | null {
  const lines = output.split("\n");
  let offset = 0;
  for (const line of lines) {
    if (line.trimStart().startsWith("{")) {
      const value = firstJsonValue(output.slice(offset));
      const token = value && typeof value === "object" ? Reflect.get(value, "token") : undefined;
      return typeof token === "string" && token.length > 0 ? token : null;
    }
    offset += line.length + 1;
  }
  return null;
}

function firstJsonValue(text: string): unknown {
  const start = text.indexOf("{");
  let depth = 0;
  let inString = false;
  let escaped = false;
  for (let i = start; i < text.length; i++) {
    const ch = text[i];
    if (inString) {
      if (escaped) escaped = false;
      else if (ch === "\\") escaped = true;
      else if (ch === '"') inString = false;
    } else if (ch === '"') {
      inString = true;
    } else if (ch === "{") {
      depth++;
    } else if (ch === "}") {
      depth--;
      if (depth === 0) {
        try {
          return JSON.parse(text.slice(start, i + 1));
        } catch {
          return null;
        }
      }
    }
  }
  return null;
}
