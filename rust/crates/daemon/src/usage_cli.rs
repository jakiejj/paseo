//! `paseo usage features`: local feature and RPC use counts. Design: `docs/feature-usage.md`.

use std::collections::BTreeMap;

use paseo_core::usage::day_key;
use serde_json::{Value, json};

use super::{Api, Output};

/// Per key: count and the latest use (epoch ms, if the daemon reported one).
type Totals = BTreeMap<String, (u64, Option<i64>)>;

pub async fn features(
    api: &Api,
    since: Option<String>,
    unused: bool,
    all_hosts: bool,
) -> anyhow::Result<Output> {
    if all_hosts && api.host.is_some() {
        anyhow::bail!("--all-hosts and --host cannot be combined");
    }
    let since_days = since.as_deref().map(parse_days).transpose()?;
    let params = json!({ "since_days": since_days });
    let mut totals = Totals::new();
    let mut registry = std::collections::BTreeSet::new();
    if all_hosts {
        for host in reachable_hosts(api).await? {
            let report = api
                .client
                .call("usage.features.report", params.clone(), Some(host))
                .await?;
            merge(&mut totals, &mut registry, &report);
        }
    } else {
        let report = api.call("usage.features.report", params).await?;
        merge(&mut totals, &mut registry, &report);
    }
    if unused {
        let methods = api.call("rpc.list", Value::Null).await?;
        let mut names = method_names(&methods);
        names.extend(registry.iter().map(|id| format!("ui:{id}")));
        let zero = unused_methods(&names, &totals);
        let text = zero.iter().map(|m| format!("{m}\n")).collect::<String>();
        Ok(Output::Text(text, json!({ "unused": zero })))
    } else {
        let rows = sorted_rows(&totals);
        let mut text = format!("{:<60} {:>8}  {}\n", "key", "count", "lastUsed");
        for (key, count, last) in &rows {
            let last = last.map(day_key).unwrap_or_else(|| "-".into());
            text.push_str(&format!("{key:<60} {count:>8}  {last}\n"));
        }
        let json_rows: Vec<Value> = rows
            .iter()
            .map(|(key, count, last)| json!({ "key": key, "count": count, "lastUsedAt": last }))
            .collect();
        Ok(Output::Text(text, json!({ "rows": json_rows })))
    }
}

/// `30d` → 30. All-time when the flag is absent; the caller handles that.
pub fn parse_days(s: &str) -> anyhow::Result<u32> {
    let n = s
        .strip_suffix('d')
        .ok_or_else(|| anyhow::anyhow!("--since takes days, like 30d"))?;
    let days: u32 = n
        .parse()
        .map_err(|_| anyhow::anyhow!("--since takes days, like 30d"))?;
    if days == 0 {
        anyhow::bail!("--since must be at least 1d");
    }
    Ok(days)
}

/// Add one host's report rows: counts sum, last use is the latest.
fn merge(totals: &mut Totals, registry: &mut std::collections::BTreeSet<String>, report: &Value) {
    if let Some(ids) = report.get("registry").and_then(Value::as_array) {
        registry.extend(ids.iter().filter_map(Value::as_str).map(str::to_string));
    }
    let Some(rows) = report.get("rows").and_then(Value::as_array) else {
        return;
    };
    for row in rows {
        let Some(key) = row.get("key").and_then(Value::as_str) else {
            continue;
        };
        let count = row.get("count").and_then(Value::as_u64).unwrap_or(0);
        let last = row.get("last_used_at").and_then(Value::as_i64);
        let entry = totals.entry(key.to_string()).or_insert((0, None));
        entry.0 += count;
        entry.1 = entry.1.max(last);
    }
}

fn sorted_rows(totals: &Totals) -> Vec<(String, u64, Option<i64>)> {
    let mut rows: Vec<_> = totals
        .iter()
        .map(|(k, (c, l))| (k.clone(), *c, *l))
        .collect();
    rows.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    rows
}

/// RPC method names from `rpc.list`, without the usage methods (never counted).
fn method_names(methods: &Value) -> Vec<String> {
    methods
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|m| m.get("name").and_then(Value::as_str))
        .filter(|name| !name.starts_with("usage."))
        .map(str::to_string)
        .collect()
}

/// Methods with no `rpc:<kind>:<method>` key counted in the window.
fn unused_methods(names: &[String], totals: &Totals) -> Vec<String> {
    let used: std::collections::BTreeSet<String> = totals
        .iter()
        .filter(|(_, (count, _))| *count > 0)
        .filter_map(|(key, _)| match key.strip_prefix("ui:") {
            Some(id) => Some(format!("ui:{id}")),
            None => key
                .strip_prefix("rpc:")?
                .split_once(':')
                .map(|(_, m)| m.to_string()),
        })
        .collect();
    names
        .iter()
        .filter(|n| !used.contains(n.as_str()))
        .cloned()
        .collect()
}

/// Reachable hosts from `host.list`, this host included.
async fn reachable_hosts(api: &Api) -> anyhow::Result<Vec<String>> {
    let list = api.call("host.list", Value::Null).await?;
    Ok(list
        .as_array()
        .into_iter()
        .flatten()
        .filter(|h| h.get("reachable").and_then(Value::as_bool).unwrap_or(false))
        .filter_map(|h| h.get("id").and_then(Value::as_str).map(str::to_string))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_day_windows() {
        assert_eq!(parse_days("30d").unwrap(), 30);
        assert!(parse_days("30").is_err());
        assert!(parse_days("0d").is_err());
        assert!(parse_days("xd").is_err());
    }

    #[test]
    fn merges_hosts_and_keeps_latest_use() {
        let mut t = Totals::new();
        merge(
            &mut t,
            &mut std::collections::BTreeSet::new(),
            &json!({"rows": [{"key": "rpc:client:a", "count": 2, "last_used_at": 10}]}),
        );
        merge(
            &mut t,
            &mut std::collections::BTreeSet::new(),
            &json!({"rows": [{"key": "rpc:client:a", "count": 3, "last_used_at": 5}]}),
        );
        assert_eq!(t["rpc:client:a"], (5, Some(10)));
    }

    #[test]
    fn unused_lists_methods_with_no_counted_use() {
        let mut t = Totals::new();
        t.insert("rpc:agent:agent.list".into(), (4, Some(1)));
        t.insert("rpc:client:host.ping".into(), (0, Some(1)));
        let names = vec![
            "agent.list".to_string(),
            "host.ping".to_string(),
            "attention.clear".to_string(),
        ];
        assert_eq!(
            unused_methods(&names, &t),
            vec!["host.ping", "attention.clear"]
        );
    }

    #[test]
    fn rows_sort_by_count_then_key() {
        let mut t = Totals::new();
        t.insert("ui:b".into(), (1, None));
        t.insert("ui:a".into(), (1, None));
        t.insert("ui:c".into(), (9, None));
        let keys: Vec<_> = sorted_rows(&t).into_iter().map(|r| r.0).collect();
        assert_eq!(keys, vec!["ui:c", "ui:a", "ui:b"]);
    }

    #[test]
    fn usage_methods_are_not_candidates_for_unused() {
        let methods = json!([{"name": "usage.features.report"}, {"name": "host.ping"}]);
        assert_eq!(method_names(&methods), vec!["host.ping"]);
    }
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    #[test]
    fn zero_use_ui_ids_are_unused() {
        let mut t = Totals::new();
        t.insert("ui:sidebar.sort".into(), (3, None));
        let names = vec![
            "ui:sidebar.sort".to_string(),
            "ui:sidebar.foldAll".to_string(),
        ];
        assert_eq!(unused_methods(&names, &t), vec!["ui:sidebar.foldAll"]);
    }
}
