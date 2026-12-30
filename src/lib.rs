#[cfg(any(test, not(target_os = "linux")))]
mod audio_resampler;
mod keyboard;
/// cbindgen:ignore
pub mod platform;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use platform::{
    clip_cursor, get_cursor, get_cursor_data, get_cursor_pos, get_focused_display,
    set_cursor_pos,
};
#[cfg(target_os = "macos")]
pub fn start_standalone_service() {
    // The standalone service skips core_main, which normally restores saved policy.
    managed_policy::image::startup(true);
    managed_policy::overlay::initialize();
    start_os_service();
}
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub fn start_os_service() {
    managed_policy::delivery::start_polling();
    #[cfg(all(feature = "usb-tunnel", target_os = "macos"))]
    let _usb_service = tcdesk_usb::broker::start();
    platform::start_os_service();
}
#[cfg(not(any(target_os = "ios")))]
/// cbindgen:ignore
mod server;
#[cfg(all(feature = "usb-tunnel", target_os = "linux"))]
pub mod usb_host_cli;
#[cfg(not(any(target_os = "ios")))]
pub use self::server::*;
mod client;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod cli_account;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod cli_admin;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub use cli_admin::{init_cli_profile, run_cli_admin};
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub use client::terminal_cli::{cli_usage, run_cli, run_terminal_cli};
mod lan;
#[cfg(not(any(target_os = "ios")))]
mod rendezvous_mediator;
#[cfg(not(any(target_os = "ios")))]
pub use self::rendezvous_mediator::*;
/// cbindgen:ignore
pub mod common;
#[cfg(not(any(target_os = "ios")))]
pub mod ipc;
#[cfg(not(any(
    target_os = "android",
    target_os = "ios",
    feature = "flutter"
)))]
pub mod ui;
pub(crate) mod update_metadata;
pub(crate) mod update_hash;
#[cfg(target_os = "macos")]
mod manual_update;
mod version;
pub use version::*;
#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
mod bridge_generated;
#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
pub mod flutter;
#[cfg(any(target_os = "android", target_os = "ios", feature = "flutter"))]
pub mod flutter_ffi;
use common::*;
mod auth_2fa;
mod remembered;
mod trusted_devices;
#[cfg(not(target_os = "ios"))]
mod clipboard;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub mod core_main;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
mod managed_policy;
mod custom_server;
mod lang;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod port_forward;
mod port_forward_mux;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod tray;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod whiteboard;

#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod updater;

mod ui_cm_interface;
mod ui_interface;
mod ui_session_interface;

mod hbbs_http;

#[cfg(any(target_os = "windows", target_os = "linux", target_os = "macos"))]
pub mod clipboard_file;

pub mod privacy_mode;

#[cfg(windows)]
pub mod virtual_display_manager;

mod kcp_stream;
#[cfg(feature = "transport-v1")]
pub(crate) mod transport_v1;
