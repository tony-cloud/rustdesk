pub(crate) mod admission;
pub(crate) mod authority;
pub(crate) mod config;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) mod desktop_cm;
pub(crate) mod desktop_ingress;
pub(crate) mod desktop_io;
pub(crate) mod desktop_sender;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) mod file_cm;
pub(crate) mod file_ingress;
#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
pub(crate) mod file_ipc;
pub(crate) mod file_pump;
pub(crate) mod file_scope;
pub(crate) mod file_wire;
pub(crate) mod host;
pub(crate) mod policy;
pub(crate) mod recovery;
pub(crate) mod session;
pub(crate) mod viewer;
pub(crate) mod viewer_file_io;
pub(crate) mod viewer_file_work;
pub(crate) mod vp8;

#[cfg(all(test, target_os = "macos"))]
pub(crate) mod integration_tests;

const VERSION: u32 = 1;
const QUIC_FEATURE: u64 = 1;
const MAX_FRAME_BYTES: usize = 16 * 1024;
// A bounded write holds block data, decoder state, streaming buffers and decoded output.
pub(crate) const FILE_WRITE_WORKSPACE_BYTES: usize = 2 * 1024 * 1024;

fn valid_identity(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value == value.trim()
        && !value.chars().any(char::is_control)
}
