//! `uniterm-server` - the server half: the `mio` core loop, the damage-tracked
//! renderer, and the `tokio` agent runtime bridged over channels.
//!
//! Phase 0 contents:
//! - [`renderer`]: the dirty-cell diff renderer (Decision R2). Proves the
//!   zero-output-when-idle and minimal-output properties.
//! - [`runtime`]: the two-runtime skeleton (Decision R1). Proves the mio<->tokio
//!   channel boundary with a `mio::Waker`.
//!
//! Everything the hot path touches stays off the async runtime by construction.

#[cfg(unix)]
mod admission;
#[cfg(unix)]
mod agent_config;
#[cfg(unix)]
mod chrome;
#[cfg(unix)]
pub mod connectors;
#[cfg(unix)]
mod context_menu;
#[cfg(unix)]
mod control_api;
#[cfg(unix)]
pub mod copymode;
#[cfg(unix)]
pub mod dev_server;
#[cfg(unix)]
pub mod eventlog;
#[cfg(unix)]
pub mod file_manager;
#[cfg(unix)]
mod git_status;
#[cfg(unix)]
mod graph_history;
#[cfg(unix)]
pub mod history;
#[cfg(unix)]
mod hook_process;
#[cfg(unix)]
pub mod persist;
#[cfg(unix)]
pub mod privacy;
#[cfg(unix)]
pub mod process_watch;
#[cfg(unix)]
pub mod providers;
#[cfg(unix)]
pub mod pty;
pub mod renderer;
#[cfg(unix)]
pub mod runtime;
#[cfg(unix)]
pub mod server;
pub mod terminal;
#[cfg(unix)]
mod timeline;
#[cfg(unix)]
pub mod workflow;
#[cfg(unix)]
pub mod workspace_catalog;
#[cfg(unix)]
mod worktree;

pub use renderer::Renderer;
#[cfg(unix)]
pub use server::{run_server, Server};
pub use terminal::Terminal;

#[cfg(windows)]
pub mod windows;

#[cfg(any(windows, test))]
#[path = "windows/screen.rs"]
mod windows_screen;
