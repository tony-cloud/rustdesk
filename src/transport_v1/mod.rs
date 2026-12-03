pub(crate) mod admission;
pub(crate) mod config;
pub(crate) mod policy;

const VERSION: u32 = 1;
const QUIC_FEATURE: u64 = 1;
const MAX_FRAME_BYTES: usize = 16 * 1024;

fn valid_identity(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value == value.trim()
        && !value.chars().any(char::is_control)
}
