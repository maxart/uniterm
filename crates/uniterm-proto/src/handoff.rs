//! Live engine identity and private upgrade resources.

use serde::{Deserialize, Serialize};

/// Identifies the executable that answered a live control request, including
/// the protocol it can speak to an attached client.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct WorkspaceBuild {
    /// Includes the source revision when built outside a tagged release.
    pub version: String,
    /// Binary attach compatibility is independent of the JSON control API.
    pub wire_protocol: u32,
    /// Private handoff format understood by this engine, when activation is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_handoff: Option<u32>,
}

/// Private kernel listener and the identity of its filesystem entry. Only
/// the runtime seam carries this handle. Public control clients never do.
#[derive(Clone, Debug)]
pub struct HandoffListener {
    /// The source retains its descriptor until the engine commits.
    pub file: std::sync::Arc<std::fs::File>,
    /// Device and inode of the socket pathname at its original bind.
    pub identity: (u64, u64),
    /// Device and inode of the listening socket itself, sampled by its acceptor.
    pub socket_identity: (u64, u64),
}

/// Named scopes prevent a manager or inbox descriptor acquiring the general
/// control permissions when a new engine starts accepting its backlog.
#[derive(Clone, Debug)]
pub struct HandoffControlListeners {
    /// Owner-only endpoint with the full control vocabulary.
    pub control: HandoffListener,
    /// The optional restricted manager endpoint keeps its read-only scope.
    pub manager: Option<HandoffListener>,
    /// Invocation-restricted inbox endpoint.
    pub inbox: HandoffListener,
}

/// Ephemeral state accompanying the control sockets on the private handoff
/// channel. Its inbox bytes can contain invocation credentials and bodies.
#[derive(Clone)]
pub struct HandoffControlState {
    /// The three listener scopes retain their independently checked identities.
    pub listeners: HandoffControlListeners,
    /// Only the owning runtime interprets the versioned, Workspace-scoped inbox.
    pub inbox: std::sync::Arc<[u8]>,
    /// Native transcript identities, offsets and partially read task records.
    pub native_sessions: std::sync::Arc<[u8]>,
}

impl std::fmt::Debug for HandoffControlState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandoffControlState")
            .field("listeners", &self.listeners)
            .field("inbox_bytes", &self.inbox.len())
            .finish()
    }
}

/// An exclusively owned replacement child is reaped on every abandoned offer.
#[derive(Debug)]
pub struct UpgradeCandidate {
    /// Taken by the incumbent only after the irrevocable commit.
    pub child: Option<std::process::Child>,
    /// Connected only to the verified child.
    #[cfg(unix)]
    pub channel: std::os::unix::net::UnixStream,
}

impl Drop for UpgradeCandidate {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Authoritative acknowledgement from the engine that still owns this Workspace.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerActivation {
    /// A replacement engine acquired ownership.
    pub activated: bool,
    /// The build now serving the original client connection.
    pub version: String,
    /// A refusal retains the incumbent. An unchanged verified image succeeds.
    pub error: Option<String>,
}
