use std::process::ExitCode;

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[hbb_common::tokio::main(flavor = "current_thread", crate = "hbb_common::tokio")]
async fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    const USAGE: &str = "Usage: rustdesk-cli terminal <ID|127.0.0.1[:port]>\n\
        Open an interactive RustDesk terminal. Enter the password at the prompt\n\
        or press Enter to request approval on the host. Type exit to disconnect.";
    match args.as_slice() {
        [help] if matches!(help.as_str(), "--help" | "-h") => {
            println!("{USAGE}");
            ExitCode::SUCCESS
        }
        [command, peer]
            if matches!(command.as_str(), "terminal" | "--terminal")
                && !peer.starts_with('-')
                && librustdesk::common::is_valid_untrusted_peer_id(peer) =>
        {
            librustdesk::common::init_sodium();
            match librustdesk::run_terminal_cli(peer).await {
                Ok(code) => ExitCode::from(code),
                Err(error) => {
                    eprintln!("rustdesk-cli: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        _ => {
            eprintln!("{USAGE}");
            ExitCode::from(2)
        }
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn main() -> ExitCode {
    eprintln!("rustdesk-cli requires Linux, macOS or Windows.");
    ExitCode::FAILURE
}
