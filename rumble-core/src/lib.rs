//! Sans-IO core for rumble.
//!
//! This crate holds the parts of rumble that perform no I/O of their own: the
//! wire [`protocol`] for a one-to-one stream and the [`session`] protocol for a
//! multi-party one (serialization and parsing over caller-provided buffers or
//! `Read`/`Write` streams), the bounded [`buffer`] shared between the audio and
//! network threads, the [`mixer`] that decodes and sums a session's concurrent
//! speakers, and the [`voice`] processing (denoise + voice-activity gate). It
//! knows nothing about sockets, audio devices, or connection state — the
//! `rumble-proto` crate wires those around this core.

pub mod buffer;
pub mod crypto;
pub mod mixer;
pub mod protocol;
pub mod resample;
pub mod session;
pub mod voice;
