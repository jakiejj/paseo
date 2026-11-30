//! Wire protocol (DESIGN.md D1).
//!
//! One connection carries two primitives: calls and subscriptions. Control
//! messages are JSON. Binary data (terminal output, file chunks, audio) rides on
//! numbered channels. When `hello` negotiates a codec (`zstd`, else
//! `deflate`), every server frame, control included, is a binary WebSocket
//! frame compressed with a per-channel stream (channel 0 carries control JSON).

pub mod codec;
pub mod envelope;
pub mod error;
pub mod frame;
pub mod types;

pub use envelope::*;
pub use error::*;
pub use frame::*;

/// Bumped on any breaking wire change. Every host in a cluster runs the same
/// build; a mismatch is refused (D7).
pub const PROTOCOL_VERSION: u32 = 1;

/// The build version. Hosts with a different version refuse each other.
pub const BUILD_VERSION: &str = env!("CARGO_PKG_VERSION");
