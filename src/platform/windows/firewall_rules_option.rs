//! The Windows firewall argument shared by the installer and its launcher.

pub(crate) const FIREWALL_RULES_VALUE: &str = "FIREWALLRULES";

pub(crate) fn firewall_rules_override<'a>(
    args: impl Iterator<Item = &'a str>,
    silent: bool,
) -> Result<Option<bool>, &'static str> {
    let mut choice = None;
    for arg in args {
        let (key, value) = arg.split_once('=').unwrap_or((arg, ""));
        let option = key.trim_start_matches(['-', '/']).to_ascii_lowercase();
        let exact_name = option.eq_ignore_ascii_case(FIREWALL_RULES_VALUE);
        let option_syntax = arg.contains('=') || arg.starts_with(['-', '/']) || silent;
        if !exact_name && !(option.starts_with("firewal") && option_syntax) {
            continue;
        }
        if !key.eq_ignore_ascii_case(FIREWALL_RULES_VALUE) || !arg.contains('=') {
            return Err("Use FIREWALLRULES=0 or FIREWALLRULES=1 after --silent-install.");
        }
        if !silent {
            return Err("FIREWALLRULES can only be used with --silent-install.");
        }
        let enabled = match value {
            "0" => false,
            "1" => true,
            _ => return Err("FIREWALLRULES must be 0 or 1."),
        };
        if choice.is_some_and(|previous| previous != enabled) {
            return Err("FIREWALLRULES has conflicting values.");
        }
        choice = Some(enabled);
    }
    Ok(choice)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn firewall_option_accepts_only_silent_install_syntax() {
        let parse = |args: &[&str], silent| firewall_rules_override(args.iter().copied(), silent);
        assert_eq!(parse(&["--silent-install"], true), Ok(None));
        assert_eq!(parse(&["firewallrules=0"], true), Ok(Some(false)));
        assert_eq!(parse(&["FIREWALLRULES=1"], true), Ok(Some(true)));
        for arg in [
            "FIREWALLRULES=maybe",
            "FIREWALLRULES=",
            "/FIREWALLRULES=0",
            "FIREWALLRULE=0",
            "FIREWALRULES=0",
            "-FirewallRules",
            "FIREWALLRULES",
        ] {
            assert!(parse(&[arg], true).is_err(), "{arg}");
        }
        assert!(parse(&["FIREWALLRULES=0"], false).is_err());
        assert!(parse(&["FIREWALLRULES=0", "FIREWALLRULES=1"], true).is_err());
        assert_eq!(parse(&["printer=0", "debug"], true), Ok(None));
        assert_eq!(parse(&["--connect", "firewall-lab"], false), Ok(None));
    }
}
