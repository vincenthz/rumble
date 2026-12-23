//! Events a live session reports to the application driving it.
//!
//! Both [`crate::server::SessionServer`] and [`crate::client::SessionClient`]
//! hand these out over an [`std::sync::mpsc`] channel, so a GUI can poll for
//! them from its event loop and a CLI can print them, without either having to
//! know whether it is hosting the session or has joined one.

use rumble_core::session::Participant;

/// Something that changed about the session's membership.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    /// A participant joined. Also emitted once per participant already present
    /// when a client first receives the roster.
    Joined(Participant),
    /// A participant left, or was dropped because its control connection died.
    Left(Participant),
    /// The session is over. Only a client sees this: the server closed the
    /// connection, refused the join, or the link failed.
    Disconnected { reason: String },
}
