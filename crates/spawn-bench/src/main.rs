#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

mod stats;

#[cfg(target_os = "linux")]
mod m0;

#[cfg(target_os = "linux")]
#[derive(clap::Parser)]
#[command(version, about)]
enum Cli {
    M0(m0::Args),
}

#[cfg(target_os = "linux")]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    match <Cli as clap::Parser>::parse() {
        Cli::M0(args) => m0::run(args).await,
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("spawn-bench needs Linux with KVM");
    std::process::ExitCode::FAILURE
}
