//! Transport for rumble audio streams.
//!
//! This crate owns everything to do with sockets: opening a connection and
//! streaming to a peer ([`send`]), and binding, listening, and receiving from
//! peers ([`recv`]). It builds the wire format on top of [`rumble_core::protocol`]
//! but performs the actual I/O here, so the application layer deals in stream
//! headers and Opus packets rather than `TcpStream`s and `UdpSocket`s.
//!
//! The [`Transport`] enum selects between reliable TCP and connectionless UDP;
//! both `send` and `recv` are written against it.
//!
//! # One-to-one and multi-party
//!
//! [`send`] and [`recv`] carry a single stream from one machine to another — the
//! `rumble send` / `rumble play` pair.
//!
//! [`server`] and [`client`] implement the multi-party session instead: many
//! named participants around one relay, each identified by a session id the
//! server assigns, with a control plane over TCP for the roster and an audio
//! plane over UDP. They are two ends of the same protocol, and either can be the
//! one a GUI drives — hosting a session and joining one differ only in which of
//! the two the application builds.

pub mod client;
pub mod event;
pub mod recv;
pub mod send;
pub mod server;
mod transport;

pub use event::SessionEvent;
pub use transport::Transport;
