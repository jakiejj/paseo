//! The speech worker as its own binary, for tests; the daemon runs it as `paseo speech-worker`.

fn main() -> anyhow::Result<()> {
    paseo_speech_local::worker::run()
}
