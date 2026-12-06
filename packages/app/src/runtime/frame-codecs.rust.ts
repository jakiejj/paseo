export function appFrameCodecConfig(): { frameCodecs?: never } {
  // The Rust adapter selects wire codec names for each connection.
  return {};
}
