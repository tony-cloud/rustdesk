mod files;
mod forward;
#[allow(dead_code)]
#[path = "../../src/kcp_stream.rs"]
mod kcp_stream;
#[cfg(all(feature = "kvm", target_os = "linux"))]
mod kvm;
mod session;
mod settings;
mod terminal;
mod transport;

use hbb_common::{anyhow::ensure, config::APP_NAME, env_logger, sodiumoxide, ResultType};
use settings::Settings;
use std::{env, sync::Arc};
use tokio::signal::unix::{signal, SignalKind};

// The headless host uses the desktop driver's default turbo profile.
fn get_kcp_cc_enabled() -> bool {
    false
}

const HELP: &str = "tcdesk-host runs an encrypted Linux host as the current user.

  tcdesk-host init --server HOST:PORT --key BASE64 [--relay HOST:PORT] [--relay-only]
                   [--file-root DIR] [--terminal] [--forward IP:PORT]...
                   [--forward-udp IP:PORT]...
  tcdesk-host id
  tcdesk-host password
  tcdesk-host run

Enable at least one service. Use a private, absolute directory for file transfer.
Enabling --terminal as root grants a root shell to authenticated viewers.
Use --forward for TCP and --forward-udp for UDP. Both require loopback IPs.
New hosts allow direct UDP connections, which reveal the host IP to peers.
Use --relay-only to disable them. The relay defaults to the server's next port.
Configuration is stored in tcdesk-host/host.toml under
XDG_CONFIG_HOME, which defaults to /etc for root and ~/.config for other users.
The server key is the public key from hbbs. Enter a unique, random password
of 16 to 128 bytes at the hidden prompt or pipe one line to init or password.
Restart the running host after changing its password or configuration.";

#[tokio::main(flavor = "current_thread")]
async fn main() -> ResultType<()> {
    let mut args = env::args().skip(1);
    let command = args.next().unwrap_or_default();
    match command.as_str() {
        "" | "-h" | "--help" => {
            println!("{HELP}");
            #[cfg(all(feature = "kvm", target_os = "linux"))]
            println!(
                "\nAdd --kvm to init for view-only access to the hardware KVM target in\n\
                 /etc/tcdesk/hardware-kvm.toml. Add --kvm-input to also allow keyboard and mouse control."
            );
            return Ok(());
        }
        "-V" | "--version" => {
            println!("tcdesk-host {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        _ => {}
    }
    ensure!(cfg!(target_os = "linux"), "tcdesk-host requires Linux");
    // The shell and every helper it launches must stay under the service account.
    unsafe {
        ensure!(
            libc::getuid() == libc::geteuid() && libc::getgid() == libc::getegid(),
            "tcdesk-host cannot run setuid or setgid"
        );
        #[cfg(target_os = "linux")]
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        libc::umask(0o077);
    }
    *APP_NAME.write().unwrap() = "tcdesk-host".into();
    ensure!(
        sodiumoxide::init().is_ok(),
        "Could not initialize cryptography"
    );
    let Some(settings) = Settings::command(&command, args)? else {
        return Ok(());
    };
    env_logger::Builder::new()
        .filter_level(hbb_common::log::LevelFilter::Info)
        .init();
    let mut terminate = signal(SignalKind::terminate())?;
    let result = tokio::select! {
        _ = terminate.recv() => Ok(()),
        result = tokio::signal::ctrl_c() => result.map_err(Into::into),
        result = transport::run(Arc::new(settings)) => result,
    };
    #[cfg(all(feature = "kvm", target_os = "linux"))]
    kvm::shutdown();
    result
}
