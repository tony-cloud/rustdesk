pub(crate) mod admission;
pub(crate) mod config;
pub(crate) mod file_pump;
pub(crate) mod host;
pub(crate) mod policy;
pub(crate) mod session;
pub(crate) mod viewer;

#[cfg(all(test, target_os = "macos"))]
pub(crate) mod integration_tests;

const VERSION: u32 = 1;
const QUIC_FEATURE: u64 = 1;
const MAX_FRAME_BYTES: usize = 16 * 1024;

fn valid_identity(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value == value.trim()
        && !value.chars().any(char::is_control)
}
