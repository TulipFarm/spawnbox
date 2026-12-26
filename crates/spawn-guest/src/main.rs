#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

mod archive;
mod identity;

#[cfg(target_os = "linux")]
mod agent;
#[cfg(target_os = "linux")]
mod exec;
#[cfg(target_os = "linux")]
mod files;
#[cfg(target_os = "linux")]
mod init;
#[cfg(target_os = "linux")]
mod jobs;
#[cfg(target_os = "linux")]
mod ports;
#[cfg(target_os = "linux")]
mod pty;
#[cfg(target_os = "linux")]
mod reaper;
#[cfg(target_os = "linux")]
mod supervisor;
#[cfg(target_os = "linux")]
mod unpack;
#[cfg(target_os = "linux")]
mod volumes;

const AGENT_FLAG: &str = "--agent";
const BACKEND_ENV: &str = "SPAWN_BACKEND";

fn under_gvisor() -> bool {
    std::env::var_os(BACKEND_ENV).is_some_and(|v| v == "gvisor")
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    let as_agent = std::env::args().nth(1).as_deref() == Some(AGENT_FLAG);
    if as_agent || std::process::id() != 1 {
        return agent::run();
    }
    init::run()
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("spawn-guest runs only inside a Linux VM");
    std::process::ExitCode::FAILURE
}
