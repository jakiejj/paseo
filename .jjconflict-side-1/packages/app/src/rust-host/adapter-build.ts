import * as PaseoClient from "@getpaseo/client";

// Kept apart from ./client so modules that only need the flag skip that module's imports.

/**
 * True when this bundle was built with the Rust adapter in place of @getpaseo/client. The adapter
 * exports the marker; the real client does not.
 */
export const isRustDaemonAdapterBuild: boolean =
  Reflect.get(PaseoClient, "RUST_DAEMON_ADAPTER") === true;
