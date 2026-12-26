pub fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('\\', "\\\\").replace('"', "\\\""))
}

pub fn quote_remote(name: &str, remote: &str) -> String {
    format!("{}@{}", quote(name), quote(remote))
}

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
