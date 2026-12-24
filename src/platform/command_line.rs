//! A command line for a Windows program from its arguments. Windows hands a
//! program one string, and the program splits it again: an argument with a
//! space or a quote has to be written so it stays one argument
//! (`CommandLineToArgvW`).
//!
//! Std only, so the rules test without the rest of the app.

/// `program` and `args` as one command line.
pub fn command_line(program: &str, args: &[&str]) -> String {
    let mut line = format!("\"{program}\"");
    for arg in args {
        line.push(' ');
        push_quoted(&mut line, arg);
    }
    line
}

fn push_quoted(line: &mut String, arg: &str) {
    if !arg.is_empty() && !arg.contains([' ', '\t', '\n', '\u{b}', '"']) {
        line.push_str(arg);
        return;
    }
    line.push('"');
    let mut backslashes = 0;
    for c in arg.chars() {
        match c {
            '\\' => backslashes += 1,
            '"' => {
                // The backslashes before a quote count double, and the quote
                // takes one of its own
                line.extend(std::iter::repeat('\\').take(backslashes + 1));
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
        line.push(c);
    }
    line.extend(std::iter::repeat('\\').take(backslashes));
    line.push('"');
}

#[cfg(test)]
mod tests {
    use super::command_line;

    #[test]
    fn every_argument_stays_one() {
        let line = |args: &[&str]| command_line(r"C:\Program Files\a.exe", args);
        assert_eq!(line(&["--connect", "123"]), r#""C:\Program Files\a.exe" --connect 123"#);
        assert_eq!(line(&["a b", ""]), r#""C:\Program Files\a.exe" "a b" """#);
        assert_eq!(line(&[r#"1" --x"#]), r#""C:\Program Files\a.exe" "1\" --x""#);
        assert_eq!(line(&[r#"a\" b\"#]), r#""C:\Program Files\a.exe" "a\\\" b\\""#);
    }
}
