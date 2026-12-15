//! Project Inbox identities, requests and incremental replies.

use crate::{PaneId, ProjectId};
use serde::{Deserialize, Serialize};

/// Opt into extended Inbox replies using the existing opaque request ID. Earlier
/// engines echo the entire ID and return the original page format.
pub const INBOX_LIVE_REQUEST: u64 = 1 << 63;

/// Reader understands the remote author variant in page and delta replies.
pub const INBOX_PEER_REQUEST: u64 = 1 << 62;

/// A bounded projection of the current visible state for changed IDs in one Project.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxDelta {
    pub posts: Vec<InboxPost>,
    pub parents: Vec<(u64, u64)>,
    pub removed: Vec<u64>,
}

/// Resume within the posts that existed when the human opened this Project.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxReadCursor {
    pub after: u64,
    pub through: u64,
}

/// Complete a bounded read only when the earlier pages still contain live posts.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InboxPageStatus {
    More(InboxReadCursor),
    /// Number of retained posts up to the read's original upper bound.
    Complete {
        retained: usize,
    },
}

/// Attributed identity on the binary attach protocol. A Pane and invocation identify an agent together.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum InboxAuthor {
    Human,
    Agent { pane: PaneId, invocation: u64 },
    Peer(Box<uniterm_core::inbox::PeerAuthor>),
}

impl From<&uniterm_core::inbox::Author> for InboxAuthor {
    fn from(author: &uniterm_core::inbox::Author) -> Self {
        match *author {
            uniterm_core::inbox::Author::Human => Self::Human,
            uniterm_core::inbox::Author::Agent { pane, invocation } => {
                Self::Agent { pane, invocation }
            }
            uniterm_core::inbox::Author::Peer(ref peer) => Self::Peer(peer.clone()),
        }
    }
}

/// Read-only message content for the human reader.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InboxPost {
    pub id: u64,
    pub thread: u64,
    pub author: InboxAuthor,
    pub to: Option<InboxAuthor>,
    pub task: Option<u64>,
    pub created_ms: u64,
    pub kind: uniterm_core::inbox::Kind,
    pub body: String,
    pub claimed_by: Option<InboxAuthor>,
}

/// A live process proof, checked against both the socket peer and the Pane owner.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct InboxIdentity {
    /// Optional invocation grant for detached tool backends. Never logged.
    #[serde(default)]
    pub capability: Option<String>,
    /// Prevent a grant from following a Pane moved to another Project.
    #[serde(default)]
    pub capability_project: Option<ProjectId>,
    pub pane: PaneId,
    pub invocation: u64,
    pub foreground_pid: i32,
}
