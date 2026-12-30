//! Session-scoped USB transport and local approval for desktop connections.
#![cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]

pub mod broker;
#[cfg(any(target_os = "linux", windows))]
pub mod headless;
mod session;
mod tickets;
pub mod transport;

pub use session::{available, dispatch, host, viewer, Parent};
pub use tickets::{redeem, Dial, Grant};
pub use usb_tunnel_proto::BoxStream;
