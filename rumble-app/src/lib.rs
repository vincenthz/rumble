//! Everything a rumble GUI needs that is not the GUI itself.
//!
//! There are two front-ends — `rumble-win` (Win32) and `rumble-gpui` (macOS and
//! Linux) — and this crate is the part they share. It holds the whole running
//! application except the widgets: the [`engine`] that opens the audio devices
//! and drives one live [`Session`](engine::Session), the [`devices`] enumeration
//! the selectors are populated from, the persisted [`state`], and the [`config`]
//! file it round-trips through.
//!
//! Nothing here draws or knows what a window is. A front-end's job is to render
//! [`state::AppState`], to call [`engine::Session::host`] or
//! [`engine::Session::join`], and then to poll the session it gets back — which
//! is why the two front-ends can differ completely and still behave the same.
//!
//! Platform differences are settled here rather than in the front-ends: the
//! config file's location, the account name to default to, and the neutral
//! [`state::Hotkey`] each platform registers in its own way.

pub mod audio;
pub mod config;
pub mod devices;
pub mod discovery;
pub mod engine;
pub mod logging;
pub mod state;

pub use discovery::{DiscoveredServer, LanAnnouncer, LanScanner};
pub use engine::{ConnectedLink, MicTest, RosterEntry, Session, SessionOptions};
pub use state::{AppState, Hotkey, Key, Server};
