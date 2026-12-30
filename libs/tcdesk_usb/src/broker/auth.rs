use std::io;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;

#[cfg(unix)]
pub(super) use unix::{bind, connect, Caller, Listener};
#[cfg(windows)]
pub(super) use windows::{bind, connect, Caller, Listener};

fn denied() -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, "Untrusted USB broker peer")
}

async fn check<T: Send + 'static>(
    verify: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> io::Result<T> {
    tokio::task::spawn_blocking(verify)
        .await
        .map_err(io::Error::other)?
        .map_err(|_| denied())
}
