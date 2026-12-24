//! The line a user pastes into the host's terminal to sign an instance in. A port of
//! `internal/sign-in-command.ts`.

/// `command` as a line for the host's default shell. Leading `NAME=value` entries set the
/// environment. `None` when that shell cannot express it or nothing is left to run.
pub fn format_command(command: &[String], windows: bool) -> Option<String> {
    let mut env = vec![];
    for entry in command {
        let Some(assignment) = assignment(entry) else {
            break;
        };
        env.push(assignment);
    }
    let argv: Vec<&str> = command[env.len()..].iter().map(String::as_str).collect();
    // Assignments alone would not sign in, only change the terminal they are typed into.
    if argv.is_empty() {
        return None;
    }
    if windows {
        format_cmd(&env, &argv)
    } else {
        Some(format_posix(&env, &argv))
    }
}

/// `/^([A-Za-z_][A-Za-z0-9_]*)=(.*)$/s`
fn assignment(entry: &str) -> Option<(&str, &str)> {
    let (name, value) = entry.split_once('=')?;
    let head = name.as_bytes().first()?;
    let word = |b: &u8| b.is_ascii_alphanumeric() || *b == b'_';
    (!head.is_ascii_digit() && name.as_bytes().iter().all(word)).then_some((name, value))
}

fn plain(value: &str, punctuation: &str) -> bool {
    !value.is_empty()
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || punctuation.contains(c))
}

fn quote_posix(value: &str) -> String {
    if plain(value, "_./:=@%+-") {
        value.to_owned()
    } else {
        format!("'{}'", value.replace('\'', r"'\''"))
    }
}

fn format_posix(env: &[(&str, &str)], argv: &[&str]) -> String {
    env.iter()
        .map(|(name, value)| format!("{name}={}", quote_posix(value)))
        .chain(argv.iter().map(|value| quote_posix(value)))
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote_cmd(value: &str) -> String {
    if plain(value, "_.\\/:=@+-") {
        return value.to_owned();
    }
    // A backslash before the closing quote would escape it for the program that parses the line.
    let trailing = value.len() - value.trim_end_matches('\\').len();
    format!("\"{value}{}\"", "\\".repeat(trailing))
}

fn format_cmd(env: &[(&str, &str)], argv: &[&str]) -> Option<String> {
    // cmd.exe cannot quote the first four inside a typed line. The quotes around a child shell's
    // command leave the rest to the shell it is typed into.
    let unquotable = if env.is_empty() {
        "\"%\r\n"
    } else {
        "\"%\r\n&|<>^"
    };
    let bad = |value: &str| value.contains(|c| unquotable.contains(c));
    if argv.iter().any(|value| bad(value)) || env.iter().any(|(_, value)| bad(value)) {
        return None;
    }
    let command = argv
        .iter()
        .map(|value| quote_cmd(value))
        .collect::<Vec<_>>()
        .join(" ");
    if env.is_empty() {
        return Some(command);
    }
    // What `set` changes outlives the command in the terminal it is typed into, unlike a child's.
    let sets: String = env
        .iter()
        .map(|(name, value)| format!("set \"{name}={value}\" && "))
        .collect();
    Some(format!("cmd /s /c \"{sets}{command}\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(command: &[&str], windows: bool) -> Option<String> {
        let command: Vec<String> = command.iter().map(|s| s.to_string()).collect();
        format_command(&command, windows)
    }

    // provider-instances.test.ts, "the sign-in command is a line that runs as written in the
    // host's shell" and "offers no sign-in command that would only change the user's terminal".
    #[test]
    fn quotes_for_each_shell() {
        let command = ["DIR=/a b/it's", "claude", "auth", "login"];
        assert_eq!(
            line(&command, false).as_deref(),
            Some(r"DIR='/a b/it'\''s' claude auth login")
        );
        assert_eq!(
            line(&["DIR=C:\\a b", "claude"], true).as_deref(),
            Some("cmd /s /c \"set \"DIR=C:\\a b\" && claude\"")
        );
        assert_eq!(
            line(&["C:\\a b\\"], true).as_deref(),
            Some("\"C:\\a b\\\\\"")
        );
        assert_eq!(line(&["DIR=a&b", "claude"], true), None);
        assert_eq!(line(&["DIR=/x"], false), None);
        assert_eq!(line(&[], false), None);
    }
}
