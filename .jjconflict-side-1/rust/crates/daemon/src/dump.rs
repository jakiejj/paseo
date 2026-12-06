//! `paseo debug dump`: the SQLite state as JSON, read straight from the file
//! (D3: the replacement for `cat`-ing Paseo's JSON files).

use std::path::Path;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde_json::{Map, Value, json};

/// Stands in for every secret value.
pub const REDACTED: &str = "<redacted>";

/// Every table (or only `tables`) of `<home>/paseo.db` as `{table: [row]}`,
/// each row `{column: value}`. Text holding a JSON object or array is inlined.
/// Secrets are replaced by [`REDACTED`]: columns and JSON fields with a secret
/// name, and the value of `kv` / `meta` rows whose key has one.
pub fn dump(home: &Path, tables: &[String]) -> anyhow::Result<Value> {
    let path = home.join("paseo.db");
    anyhow::ensure!(path.exists(), "no database at {}", path.display());
    let conn = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_secs(5))?;
    let names: Vec<String> = conn
        .prepare("SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name")?
        .query_map([], |r| r.get(0))?
        .collect::<Result<_, _>>()?;
    if let Some(t) = tables.iter().find(|t| !names.contains(t)) {
        anyhow::bail!("no table `{t}`; tables: {}", names.join(", "));
    }
    let mut out = Map::new();
    for name in names {
        if !tables.is_empty() && !tables.contains(&name) {
            continue;
        }
        let mut stmt = conn.prepare(&format!("SELECT * FROM \"{name}\""))?;
        let cols: Vec<String> = stmt.column_names().into_iter().map(String::from).collect();
        let mut rows = stmt.query([])?;
        let mut list = Vec::new();
        while let Some(r) = rows.next()? {
            let mut row = Map::new();
            for (i, c) in cols.iter().enumerate() {
                row.insert(c.clone(), cell(r.get_ref(i)?));
            }
            redact_row(&mut row);
            list.push(Value::Object(row));
        }
        out.insert(name, Value::Array(list));
    }
    Ok(Value::Object(out))
}

fn cell(v: ValueRef<'_>) -> Value {
    match v {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(i) => json!(i),
        ValueRef::Real(f) => json!(f),
        ValueRef::Text(t) => {
            let s = String::from_utf8_lossy(t);
            match serde_json::from_str::<Value>(&s) {
                Ok(v @ (Value::Object(_) | Value::Array(_))) => v,
                _ => Value::String(s.into_owned()),
            }
        }
        ValueRef::Blob(b) => json!(format!("<{} bytes>", b.len())),
    }
}

/// A name that holds a secret: token hashes, link secrets, API keys, passwords.
fn secret_name(name: &str) -> bool {
    let n = name.rsplit('.').next().unwrap_or(name).to_ascii_lowercase();
    n == "hash"
        || n == "token"
        || n.ends_with("_hash")
        || n.ends_with("_token")
        || n.ends_with("_key")
        || n.contains("secret")
        || n.contains("password")
}

fn redact_row(row: &mut Map<String, Value>) {
    // `kv` and `meta`: the key column names the secret, `v` holds it.
    if row
        .get("k")
        .and_then(Value::as_str)
        .is_some_and(secret_name)
        && let Some(v) = row.get_mut("v")
    {
        *v = json!(REDACTED);
    }
    for (k, v) in row.iter_mut() {
        if secret_name(k) {
            *v = json!(REDACTED);
        } else {
            redact_json(v);
        }
    }
}

fn redact_json(v: &mut Value) {
    match v {
        Value::Object(m) => redact_row(m),
        Value::Array(a) => a.iter_mut().for_each(redact_json),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_names_and_nested_fields_are_redacted() {
        for n in [
            "hash",
            "token_hash",
            "cluster.link_secret",
            "extras.groq_key",
            "api_key",
            "token",
        ] {
            assert!(secret_name(n), "{n}");
        }
        for n in ["name", "key", "k", "input_tokens", "skills.selection", "id"] {
            assert!(!secret_name(n), "{n}");
        }
        let mut row = json!({"k": "x", "entry": {"tokens": [{"hash": "h", "name": "phone"}]}})
            .as_object()
            .cloned()
            .unwrap_or_default();
        redact_row(&mut row);
        assert_eq!(row["entry"]["tokens"][0]["hash"], REDACTED);
        assert_eq!(row["entry"]["tokens"][0]["name"], "phone");
    }
}
