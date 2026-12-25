//! A value as one plain word in a script, whatever characters it has.
//!
//! This file uses nothing but std, so its tests also run on their own
//! (scripts/test_standalone.py), on Windows with the PowerShell of the system.

/// `value` in single quotes for PowerShell. Every kind of single quote in it is
/// doubled.
pub fn ps_quote(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('\'');
    for c in value.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}') {
            quoted.push(c);
        }
        quoted.push(c);
    }
    quoted.push('\'');
    quoted
}

/// `value` in single quotes for /bin/sh
pub fn sh_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_keeps_a_value_in_one_argument() {
        assert_eq!(ps_quote("a'b"), "'a''b'");
        assert_eq!(
            ps_quote("Chef\u{2019}s \u{201a}K\u{fc}che\u{2018}"),
            "'Chef\u{2019}\u{2019}s \u{201a}\u{201a}K\u{fc}che\u{2018}\u{2018}'"
        );
        assert_eq!(ps_quote("\u{201b}"), "'\u{201b}\u{201b}'");
        assert_eq!(ps_quote(r"\\server\home$"), r"'\\server\home$'");
        assert_eq!(sh_quote("a'b; rm -rf /"), "'a'\\''b; rm -rf /'");
    }

    #[cfg(windows)]
    #[test]
    fn ps_quote_survives_powershell() {
        let values = [
            "it's",
            "Chef\u{2019}s printer",
            "\u{2018}K\u{fc}che\u{2019} \u{201a}2\u{201b}",
            "'\u{2019}\u{2018}'",
            "\u{201c}Office\u{201d} \u{201e}3\u{201c}",
            r"\\server\home$\O'Neill",
            "$env:TEMP `n $(1 + 1) %TEMP% & ; | #",
        ];
        // The characters as numbers: the console's code page lacks some
        let script = values
            .iter()
            .map(|value| {
                format!(
                    "({} | % {{ $_.ToCharArray() }} | % {{ [int]$_ }}) -join ' '",
                    ps_quote(value)
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let out = std::process::Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .unwrap();
        let read: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_owned)
            .collect();
        let sent: Vec<String> = values
            .iter()
            .map(|value| {
                value
                    .encode_utf16()
                    .map(|unit| unit.to_string())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        assert_eq!(read, sent, "{}", String::from_utf8_lossy(&out.stderr));
    }

    #[cfg(unix)]
    #[test]
    fn sh_quote_survives_the_shell() {
        let tricky = "it's $HOME `id` \"x\" \\n";
        let out = std::process::Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("printf %s {}", sh_quote(tricky)))
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), tricky);
    }
}
