//! The `ut` binary - the short alias, identical to `uniterm`.
#[cfg(unix)]
use uniterm_cli as platform;
#[cfg(windows)]
#[path = "../windows/mod.rs"]
mod platform;

fn main() {
    std::process::exit(platform::run());
}
