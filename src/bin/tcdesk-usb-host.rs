use std::process::ExitCode;

#[cfg(target_os = "linux")]
#[hbb_common::tokio::main(flavor = "current_thread", crate = "hbb_common::tokio")]
async fn main() -> ExitCode {
    match librustdesk::usb_host_cli::run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("tcdesk-usb-host: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> ExitCode {
    eprintln!("tcdesk-usb-host requires Linux.");
    ExitCode::FAILURE
}
