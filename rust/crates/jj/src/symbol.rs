//! A bookmark name as jj reads it. Git accepts names such as `fix/#123`, `feat/c++` and
//! `user@host`, which jj takes for an expression, or for another name, unless they are quoted.

/// `name` as one jj symbol, for a revset or a command that takes a bookmark name.
pub fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
}

/// The bookmark `name` on `remote`, as one jj symbol.
pub fn quote_remote(name: &str, remote: &str) -> String {
    format!("{}@{}", quote(name), quote(remote))
}

/// The pattern that matches the bookmark `name` alone, for commands that take patterns.
pub fn exact(name: &str) -> String {
    format!("exact:{}", quote(name))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_name_becomes_one_symbol() {
        assert_eq!(quote("feat/c++"), "\"feat/c++\"");
        assert_eq!(quote(r#"a"b\c"#), r#""a\"b\\c""#);
        assert_eq!(
            quote_remote("user@host", "origin"),
            "\"user@host\"@\"origin\""
        );
        assert_eq!(exact("a|b"), "exact:\"a|b\"");
    }
}
