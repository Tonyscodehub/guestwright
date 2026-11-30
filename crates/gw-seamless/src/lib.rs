//! Seamless windows and shared clipboard: the protocol spoken between the
//! Guestwright host and its guest agents, and the host-side clipboard broker.
//!
//! This crate is platform-neutral so the Windows guest agent and the Linux
//! host share exactly the same message definitions.

pub mod clipboard;
pub mod codec;
pub mod formats;
pub mod protocol;
pub mod windows;

pub use protocol::{Endpoint, Message};
