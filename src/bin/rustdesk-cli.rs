use std::process::ExitCode;

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let args = match args.as_slice() {
        [flag, name, rest @ ..] if flag == "--profile" => {
            if let Err(error) = librustdesk::init_cli_profile(name) {
                eprintln!("rustdesk-cli: {error}");
                return ExitCode::from(2);
            }
            rest
        }
        args => args,
    };
    if matches!(args, [help] if matches!(help.as_str(), "--help" | "-h")) {
        println!("{}", librustdesk::cli_usage());
        return ExitCode::SUCCESS;
    }
    if matches!(args, [version] if matches!(version.as_str(), "--version" | "-V")) {
        println!("rustdesk-cli {}", librustdesk::VERSION);
        return ExitCode::SUCCESS;
    }
    match librustdesk::run_cli_admin(args).unwrap_or_else(|| run(args)) {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("rustdesk-cli: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(any(windows, target_os = "linux", target_os = "macos"))]
#[hbb_common::tokio::main(flavor = "current_thread", crate = "hbb_common::tokio")]
async fn run(args: &[String]) -> hbb_common::ResultType<u8> {
    librustdesk::run_cli(args).await
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn main() -> ExitCode {
    eprintln!("rustdesk-cli requires Linux, macOS or Windows.");
    ExitCode::FAILURE
}
