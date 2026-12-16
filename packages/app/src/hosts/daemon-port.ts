import { isRustDaemonAdapterBuild } from "@/rust-host/adapter-build";
import { DEFAULT_DAEMON_PORT as RUST_DAEMON_PORT } from "@/rust-host/et/et-address";

export const DEFAULT_DAEMON_PORT = isRustDaemonAdapterBuild ? String(RUST_DAEMON_PORT) : "6767";
