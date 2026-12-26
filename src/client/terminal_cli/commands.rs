use super::{credentials::Mode, files, forward, media::Media, secure_lan, session, tty};
use crate::common::{is_direct_ip_access, is_valid_untrusted_peer_id};
use hbb_common::{bail, ResultType};
use std::io::{self, IsTerminal};

pub fn cli_usage() -> String {
    format!(
        "Usage: tcdesk-cli terminal <ID|lan:IP:PORT|127.0.0.1[:port]>\n\
         tcdesk-cli files <ID> list [REMOTE] | get REMOTE LOCAL | put LOCAL REMOTE\n\
         tcdesk-cli files <ID> mkdir REMOTE | rename REMOTE NEW_NAME | remove REMOTE\n\
         tcdesk-cli forward <ID> [--transport auto|tcp|udp] LOCAL_PORT[/tcp|/udp] REMOTE_HOST REMOTE_PORT [more triples...]\n\
         tcdesk-cli kvm <ID> [--input] > VIDEO\n\
         tcdesk-cli forget <ID> device|account <REFERENCE>\n\
         tcdesk-cli forget lan:<IP>:<PORT>\n\
         tcdesk-cli camera <ID> > VIDEO\n\
         {}\n{}\n\
         tcdesk-cli --version\n\n\
         Put --profile NAME before a command to use separate CLI settings.\n\
         NAME is 1 to 32 ASCII letters or digits. Names are case-insensitive.\n\
         Example: tcdesk-cli --profile lab kvm 123456789 > video.bin\n\
         Put --remember or --saved before terminal, files, forward, camera or kvm (after --profile NAME).\n\
         --remember requests a token after login. --saved uses a token without asking for a password.\n\
         Save the forget reference printed on stderr by --remember. Use it with the same profile.\n\
         Both require a plain ID. --saved stops if approval or two-factor authentication is required.\n\
         For encrypted LAN access use the host's secure port, e.g. lan:192.168.1.8:21128 or 'lan:[fd00::8]:21128'.\n\
         Check the host fingerprint on first use. The forget command removes the saved key for that endpoint.\n\
         Signed-in accounts can connect automatically to authorized managed hosts by ID.\n\
         If prompted, enter the host password or press Enter for host approval.\n\
         Type exit to disconnect a shell. Forwarding listens on 127.0.0.1.\n\
         Local ports default to TCP. --transport selects the connection to the host.\n\
         Video output is IVF (VP8/VP9) or Annex B (H.264/H.265).\n\
         KVM is view-only unless --input is given. Send one command per line on stdin.\n\
         key down|up HID, move X Y, relative DX DY, button down|up left|right|middle X Y,\n\
         wheel N, release, quit",
        crate::cli_account::CLI_ACCOUNT_USAGE,
        crate::cli_admin::CLI_ADMIN_USAGE
    )
}

pub(super) enum Command {
    Terminal,
    Files(files::Command),
    Forward(forward::Rules),
    Media(Media),
}

fn parse(args: &[String]) -> ResultType<(&str, Command, Mode)> {
    let (mode, args) = match args {
        [flag, args @ ..] if flag == "--remember" => (Mode::Remember, args),
        [flag, args @ ..] if flag == "--saved" => (Mode::Saved, args),
        _ => (Mode::Interactive, args),
    };
    let [name, id, rest @ ..] = args else {
        bail!("Expected a command and a RustDesk ID");
    };
    if mode == Mode::Interactive && secure_lan::is_lan_target(id) {
        secure_lan::parse(id)?;
    } else if id.starts_with('-')
        || id.contains(['@', ':'])
        || !is_valid_untrusted_peer_id(id)
        || is_direct_ip_access(id)
        || (mode != Mode::Interactive
            && (files::validate_name(id, cfg!(windows)).is_err()
                || id.to_ascii_lowercase().starts_with("base64_")))
    {
        bail!("Use a plain RustDesk ID for a verified encrypted connection");
    }
    let command = match name.as_str() {
        "terminal" if mode != Mode::Interactive && rest.is_empty() => Command::Terminal,
        "files" => Command::Files(files::Command::parse(rest)?),
        "forward" => Command::Forward(forward::parse(rest)?),
        "camera" if rest.is_empty() => Command::Media(Media::Camera),
        "kvm" if rest.is_empty() || rest == ["--input"] => Command::Media(Media::Kvm {
            input: !rest.is_empty(),
        }),
        _ => bail!("Unknown command or invalid arguments"),
    };
    Ok((id, command, mode))
}

pub async fn run_cli(args: &[String]) -> ResultType<u8> {
    if let [name, id, destination, reference] = args {
        if name == "forget" {
            crate::cli_admin::init_cli_config();
            return crate::remembered::controller::forget::cli(id, destination, reference).await;
        }
    }
    if matches!(args.first(), Some(name) if name == "account") {
        crate::cli_admin::init_cli_config();
        return session::interruptible(async {
            crate::cli_account::run_cli_account(args)
                .await
                .unwrap_or(Ok(2))
        })
        .await;
    }
    if let [name, id] = args {
        if name == "forget" && secure_lan::is_lan_target(id) {
            let endpoint = secure_lan::parse(id)?;
            crate::cli_admin::init_cli_config();
            hbb_common::tokio::task::spawn_blocking(move || crate::client::lan_pins::forget(endpoint))
                .await??;
            eprintln!("Forgot the host key for {endpoint}");
            return Ok(0);
        }
        if matches!(name.as_str(), "terminal" | "--terminal")
            && !id.starts_with('-')
            && is_valid_untrusted_peer_id(id)
        {
            return super::run_terminal_cli(id).await;
        }
    }
    let (id, command, mode) = match parse(args) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("tcdesk-cli: {error}\n{}", cli_usage());
            return Ok(2);
        }
    };
    if matches!(command, Command::Terminal) {
        tty::size()?;
    }
    if matches!(command, Command::Media(_)) && io::stdout().is_terminal() {
        bail!("Redirect binary video output to a file or pipe");
    }
    crate::cli_admin::init_cli_config();
    session::run(id, command, mode).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cli_usage_uses_tcdesk_cli_name() {
        let usage = cli_usage();
        assert!(usage.starts_with("Usage: tcdesk-cli terminal "));
        assert!(usage.contains("tcdesk-cli account login|logout|status"));
        assert!(usage.contains("tcdesk-cli --policy status"));
        assert!(!usage.contains("rustdesk-cli"));
    }

    #[test]
    fn service_arguments_allow_interactive_lan_and_require_explicit_kvm_control() {
        let args = |line: &str| {
            line.split_whitespace()
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        for invalid in [
            "files 127.0.0.1 list",
            "files lan:192.168.1.8 list",
            "--saved terminal lan:192.168.1.8:21128",
            "--remember files lan:192.168.1.8:21128 list",
            "forward host:123 22 localhost 22",
            "camera 123@server",
            "kvm 123 --password test",
            "camera 123 --input",
            "--saved terminal 127.0.0.1",
            "--remember files 123@host list",
            "--remember --saved kvm 123",
            "--saved --remember camera 123",
            "--saved account login",
            "--saved kvm .",
            "--remember terminal ..",
            "--saved files BaSe64_YTpi list",
        ] {
            assert!(parse(&args(invalid)).is_err(), "{invalid}");
        }
        for target in ["lan:192.168.1.8:21128", "lan:[fd00::8]:21128"] {
            let command = args(&format!("files {target} list"));
            let (id, _, mode) = parse(&command).unwrap();
            assert_eq!(id, target);
            assert!(mode == Mode::Interactive);
        }
        assert!(matches!(
            parse(&args("--saved terminal 123")),
            Ok(("123", Command::Terminal, Mode::Saved))
        ));
        assert!(matches!(
            parse(&args("--remember files 123 list")),
            Ok(("123", Command::Files(_), Mode::Remember))
        ));
        for (line, expected) in [("kvm 123", false), ("kvm 123 --input", true)] {
            assert!(
                matches!(parse(&args(line)), Ok((_, Command::Media(Media::Kvm { input }), Mode::Interactive)) if input == expected)
            );
        }
    }
}
