const fs = require("node:fs");

// macOS remembers the Local Network approval by the main executable's UUID (Apple TN3179). The
// linker derives a new UUID for every build, so an update was blocked from the LAN until macOS
// reread the installed binary. Every build of the Paseo RS daemon carries this one instead.
// Never reuse it for another program.
const DAEMON_UUID = Buffer.from("74C739B549184CE0A98D3FFA0A631E4D", "hex");

const MH_MAGIC_64 = 0xfeedfacf;
const HEADER_SIZE = 32;
const LC_UUID = 0x1b;

function uuidOffset(binary) {
  if (binary.length < HEADER_SIZE || binary.readUInt32LE(0) !== MH_MAGIC_64) {
    throw new Error("Paseo RS: the daemon is not a single-architecture 64-bit Mach-O binary");
  }
  const count = binary.readUInt32LE(16);
  const end = HEADER_SIZE + binary.readUInt32LE(20);
  let offset = HEADER_SIZE;
  for (let i = 0; i < count && offset + 8 <= end; i += 1) {
    const size = binary.readUInt32LE(offset + 4);
    if (size < 8) break;
    if (binary.readUInt32LE(offset) === LC_UUID) return offset + 8;
    offset += size;
  }
  throw new Error("Paseo RS: the daemon has no LC_UUID load command");
}

/** Run before signing: this changes signed bytes. */
function setStableUuid(file) {
  const binary = fs.readFileSync(file);
  DAEMON_UUID.copy(binary, uuidOffset(binary));
  // A new file, so a hard-linked build output keeps its own bytes.
  const next = `${file}.uuid`;
  fs.writeFileSync(next, binary, { mode: 0o755 });
  fs.renameSync(next, file);
}

module.exports = { setStableUuid };
