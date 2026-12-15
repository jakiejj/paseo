#[cfg(unix)]
#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<std::process::ExitCode> {
    use clap::Parser;
    Ok(std::process::ExitCode::from(
        paseo_build::run(&paseo_build::Args::parse()).await? as u8,
    ))
}
#[cfg(not(unix))]
fn main() {
    eprintln!("Build pools require Linux or macOS");
    std::process::exit(1);
}
