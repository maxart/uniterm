//! The `uniterm` binary - a thin wrapper over `uniterm_cli::run`.
#[cfg(unix)]
use uniterm_cli as platform;
#[cfg(windows)]
#[path = "windows/mod.rs"]
mod platform;

fn main() {
    std::process::exit(platform::run());
}
