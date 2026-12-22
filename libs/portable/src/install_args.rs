#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallAction {
    Other,
    Interactive,
    Silent { printer: Option<bool>, debug: bool },
    Update { silent: bool },
}

pub const IMPLICIT_SETUP: &str = "TCDESK_IMPLICIT_SETUP";

impl InstallAction {
    pub fn denied_by_policy(self, disabled: bool, implicit: bool) -> bool {
        disabled && self != Self::Other && !(self == Self::Interactive && implicit)
    }
}

pub fn parse(args: &[String]) -> Result<InstallAction, &'static str> {
    use InstallAction::*;
    let invalid = "Use --install, --install --silent, or --silent-install [printer=0|1] [debug]";
    // The Windows installer reads this option from the original command line.
    let firewall_option = |arg: &String| {
        arg.split_once('=').is_some_and(|(name, value)| {
            name.eq_ignore_ascii_case("FIREWALLRULES")
                && matches!(value, "0" | "1" | "N" | "n" | "Y" | "y")
        })
    };
    match args {
        [arg, options @ ..] if arg == "--install" && options.iter().all(firewall_option) => {
            Ok(Interactive)
        }
        [arg] if arg == "--update" => Ok(Update { silent: false }),
        [first, second] if first == "--update" && second == "--silent" => {
            Ok(Update { silent: true })
        }
        [first, second, options @ ..]
            if ((first == "--install" && second == "--silent")
                || (first == "--silent" && second == "--install"))
                && options.iter().all(firewall_option) =>
        {
            Ok(Silent {
                printer: None,
                debug: false,
            })
        }
        [first, options @ ..] if first == "--silent-install" => {
            let mut printer = None;
            let mut debug = false;
            for option in options {
                match option.as_str() {
                    "printer=1" if printer.is_none() => printer = Some(true),
                    "printer=0" if printer.is_none() => printer = Some(false),
                    "debug" if !debug => debug = true,
                    _ if firewall_option(option) => {}
                    _ => return Err(invalid),
                }
            }
            Ok(Silent { printer, debug })
        }
        _ if args
            .iter()
            .any(|arg| matches!(arg.as_str(), "--install" | "--silent" | "--silent-install")) =>
        {
            Err(invalid)
        }
        _ => Ok(Other),
    }
}

#[cfg(test)]
mod tests {
    use super::{parse, InstallAction::*};

    fn args(line: &str) -> Vec<String> {
        line.split_whitespace().map(str::to_owned).collect()
    }

    #[test]
    fn policy_denies_explicit_setup_but_keeps_portable_startup() {
        for line in [
            "--install",
            "--install --silent",
            "--silent-install",
            "--update --silent",
        ] {
            let action = parse(&args(line)).unwrap();
            assert!(action.denied_by_policy(true, false), "{line}");
            assert!(!action.denied_by_policy(false, false), "{line}");
        }
        assert!(!Interactive.denied_by_policy(true, true));
        assert!(!Other.denied_by_policy(true, false));
    }

    #[test]
    fn install_flags_preserve_interactive_and_legacy_modes() {
        assert_eq!(parse(&[]), Ok(Other));
        assert_eq!(parse(&args("--install")), Ok(Interactive));
        assert_eq!(parse(&args("--install FirewallRules=N")), Ok(Interactive));
        for line in [
            "--install --silent",
            "--silent --install",
            "--silent-install",
            "--silent-install firewallrules=0",
            "--install --silent FIREWALLRULES=n",
        ] {
            assert_eq!(
                parse(&args(line)),
                Ok(Silent {
                    printer: None,
                    debug: false
                })
            );
        }
        for (option, enabled) in [("printer=0", false), ("printer=1", true)] {
            assert_eq!(
                parse(&args(&format!("--silent-install debug {option}"))),
                Ok(Silent {
                    printer: Some(enabled),
                    debug: true
                })
            );
        }
        assert_eq!(parse(&args("--update")), Ok(Update { silent: false }));
        assert_eq!(
            parse(&args("--update --silent")),
            Ok(Update { silent: true })
        );
    }

    #[test]
    fn invalid_install_requests_never_start_another_action() {
        for line in [
            "--silent",
            "--install --unknown",
            "--install --silent --uninstall",
            "--elevate --silent-install",
            "--silent-install printer=0 printer=1",
            "--silent-install FIREWALLRULES=bad",
            "--connect 123 --install --silent",
            "--silent --silent --install",
            "--update --silent --install",
        ] {
            assert!(parse(&args(line)).is_err(), "{line}");
        }
    }
}
