import { readFileSync } from "node:fs";
import { createPhoneLink } from "./relay-pairing";

async function main() {
  const home = process.env.PASEO_RS_BRIDGE_RELAY_HOME;
  if (!home)
    throw Error("Set PASEO_RS_BRIDGE_RELAY_HOME to the running bridge's identity directory");
  if (process.stdin.isTTY)
    throw Error("Pipe the JSON output of paseo token issue into this command");
  const issued = JSON.parse(readFileSync(0, "utf8")) as { token?: unknown };
  if (typeof issued?.token !== "string" || !/^[!-~]+$/.test(issued.token)) {
    throw Error("Expected a client token in the JSON output of paseo token issue");
  }
  console.log(await createPhoneLink(home, issued.token));
}

void main().catch(() => {
  console.error("Could not create link. Set the relay home and pipe in valid token issue JSON.");
  process.exitCode = 1;
});
