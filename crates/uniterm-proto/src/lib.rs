//! `uniterm-proto` - shared wire and channel message types.
//!
//! Two boundaries are defined here:
//!
//! 1. The **runtime boundary** ([`CoreToAgent`], [`AgentToCore`]): the typed
//!    messages passed over channels between the single-threaded `mio` core loop
//!    and the `tokio` agent runtime. This is the seam from Decision R1
//!    (`docs/01-language-decision.md`, `docs/03-system-architecture.md`). The
//!    two halves communicate *only* through these types - never shared mutable
//!    state - which is what keeps the render path lock-free.
//!
//! 2. The **client boundary** ([`ClientMessage`], [`ServerMessage`]): what a
//!    thin attach client and the server exchange over the Unix socket.
//!
//! The JSON [`ControlRequest`] API has its own version. Domain modules stay
//! private so all three protocols retain their crate-root type paths.

pub mod checkpoint;
pub mod overwatch;

mod agents;
mod catalog;
mod client;
mod codec;
mod commands;
mod control;
mod files;
mod handoff;
mod inbox;
mod orchestration;
mod projects;
mod runtime;
mod server;
mod settings;
mod tasks;

pub use agents::*;
pub use catalog::*;
pub use client::*;
pub use codec::*;
pub use commands::*;
pub use control::*;
pub use files::*;
pub use handoff::*;
pub use inbox::*;
pub use orchestration::*;
pub use projects::*;
pub use runtime::*;
pub use server::*;
pub use settings::*;
pub use tasks::*;

pub use uniterm_core::orchestrate::RoleProviderSelection;
/// The pane identifier lives in core (the layout tree and grid model use it);
/// re-exported here so protocol users have one name for it.
pub use uniterm_core::{ArtifactId, ArtifactKind, PaneId, ProjectId, RoleId, RunId, SplitDir};

/// Release identity shared by the server, client and command-line updater.
pub const BUILD_VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), env!("UNITERM_VERSION_SUFFIX"));

/// Compatibility version for the client/server wire vocabulary.
///
/// Local clients normally come from the same installed binary. SSH bridges
/// check this explicitly before exposing a remote socket so mismatched bincode
/// enums fail with a useful error instead of corrupting the terminal stream.
pub const WIRE_PROTOCOL_VERSION: u32 = 37;

#[cfg(test)]
mod tests;
