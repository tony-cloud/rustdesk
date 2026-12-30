#[cfg(windows)]
#[path = "tcdesk-usb-share/lan.rs"]
mod lan;
#[cfg(windows)]
#[path = "tcdesk-usb-share/viewer.rs"]
mod viewer;

#[cfg(windows)]
#[tokio::main]
async fn main() -> std::process::ExitCode {
    match viewer::run().await {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(reason) => {
            eprintln!("{reason}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("USB export requires Windows.");
    std::process::ExitCode::FAILURE
}
