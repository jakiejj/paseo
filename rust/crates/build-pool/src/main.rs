#[cfg(unix)]
fn main() -> anyhow::Result<std::process::ExitCode> {
    use clap::Parser;
    let code = match paseo_build::shims::dispatch() {
        Some(result) => result?,
        None => tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?
            .block_on(paseo_build::run(&paseo_build::Args::parse()))?,
    };
    Ok(std::process::ExitCode::from(code as u8))
}
#[cfg(not(unix))]
fn main() {
    eprintln!("Build pools require Linux or macOS");
    std::process::exit(1);
}
