#[cfg(target_os = "macos")]
mod helper;

#[cfg(target_os = "macos")]
#[tokio::main(flavor = "current_thread")]
async fn main() -> std::io::Result<()> {
    helper::run().await
}

#[cfg(not(target_os = "macos"))]
fn main() -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "USB host controller import requires macOS 13 or newer",
    ))
}
