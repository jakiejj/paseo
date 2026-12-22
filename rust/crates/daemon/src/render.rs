//! Human output for the CLI. `--json` skips all of this and prints the result.

use serde_json::Value;

/// How to show a call result without `--json`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Agents,
    Agent,
    Prompt,
    Terminals,
    Terminal,
    Attention,
    Hosts,
    Tokens,
    /// `daemon.status`.
    Status,
    Methods,
    Skills,
    Projects,
    Workspaces,
    Workspace,
    /// `workspace cache-rules`: the effective rules, with their layer.
    CacheRules,
    /// `agent logs`: one line per timeline item.
    Timeline,
    /// `agent.options.list`.
    Options,
    /// `agent.permissions`.
    Permissions,
    /// `agent.sessions.list`.
    Sessions,
    /// The result's `text` field.
    Text,
    /// Pretty JSON.
    Json,
}

fn s(v: &Value) -> String {
    match v {
        Value::Null => "-".into(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Left-aligned columns separated by two spaces; the last is not padded.
fn table(header: &[&str], rows: &[Vec<String>]) -> String {
    let mut width: Vec<usize> = header.iter().map(|h| h.chars().count()).collect();
    for r in rows {
        for (i, c) in r.iter().enumerate() {
            if let Some(w) = width.get_mut(i) {
                *w = (*w).max(c.chars().count());
            }
        }
    }
    let line = |cells: Vec<String>| {
        let n = cells.len();
        let mut out = String::new();
        for (i, c) in cells.into_iter().enumerate() {
            if i + 1 == n {
                out.push_str(&c);
            } else {
                let pad = width[i].saturating_sub(c.chars().count());
                out.push_str(&c);
                out.push_str(&" ".repeat(pad + 2));
            }
        }
        out.trim_end().to_string()
    };
    let mut lines = vec![line(header.iter().map(|h| h.to_string()).collect())];
    lines.extend(rows.iter().map(|r| line(r.clone())));
    lines.join("\n")
}

fn rows(v: &Value, f: impl Fn(&Value) -> Vec<String>) -> Vec<Vec<String>> {
    v.as_array().into_iter().flatten().map(f).collect()
}

/// A table of the given fields of each item, headed by the field names in capitals.
fn fields(v: &Value, keys: &[&str]) -> String {
    let header: Vec<String> = keys.iter().map(|k| k.to_uppercase()).collect();
    let header: Vec<&str> = header.iter().map(String::as_str).collect();
    table(
        &header,
        &rows(v, |x| keys.iter().map(|k| s(&x[*k])).collect()),
    )
}

/// `f` of each item of an array, comma separated.
fn ids(v: &Value, f: impl Fn(&Value) -> String) -> String {
    v.as_array()
        .into_iter()
        .flatten()
        .map(f)
        .collect::<Vec<_>>()
        .join(", ")
}

/// `3725` → `1h 2m 5s`.
fn uptime(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    match (h, m) {
        (0, 0) => format!("{s}s"),
        (0, _) => format!("{m}m {s}s"),
        _ => format!("{h}h {m}m {s}s"),
    }
}

const AGENT_FIELDS: [&str; 4] = ["id", "status", "provider", "title"];

pub fn render(view: View, v: &Value) -> String {
    match view {
        View::Agents => fields(v, &AGENT_FIELDS),
        View::Agent => fields(&Value::Array(vec![v.clone()]), &AGENT_FIELDS),
        View::Prompt => {
            if v["queued"] == Value::Bool(true) {
                format!("queued (position {})", s(&v["position"]))
            } else {
                "sent".into()
            }
        }
        View::Terminals => table(
            &["ID", "STATE", "SIZE", "TITLE"],
            &rows(v, |t| {
                let state = if t["running"] == Value::Bool(true) {
                    "running".to_string()
                } else {
                    format!("exited {}", s(&t["exit_code"]))
                };
                vec![
                    s(&t["id"]),
                    state,
                    format!("{}x{}", s(&t["cols"]), s(&t["rows"])),
                    s(&t["title"]),
                ]
            }),
        ),
        View::Terminal => render(View::Terminals, &Value::Array(vec![v.clone()])),
        View::Attention => fields(v, &["id", "kind", "target", "title"]),
        View::Projects => fields(v, &["id", "name", "path"]),
        View::Workspaces => table(
            &["ID", "PROJECT", "KIND", "BOOKMARK", "TITLE", "PATH"],
            &rows(v, |w| {
                let kind = if w["archived"] == Value::Bool(true) {
                    format!("{} (archived)", s(&w["kind"]))
                } else {
                    s(&w["kind"])
                };
                vec![
                    s(&w["id"]),
                    if w["project_id"] == "" {
                        "No project".into()
                    } else {
                        s(&w["project_id"])
                    },
                    kind,
                    s(&w["bookmark"]),
                    s(&w["title"]),
                    s(&w["path"]),
                ]
            }),
        ),
        View::Workspace => render(View::Workspaces, &Value::Array(vec![v.clone()])),
        View::Hosts => table(
            &["ID", "NAME", "REACHABLE", "HOPS", "ADDRESS"],
            &rows(v, |h| {
                vec![
                    s(&h["id"]),
                    s(&h["name"]),
                    if h["reachable"] == Value::Bool(true) {
                        "yes".into()
                    } else {
                        "no".into()
                    },
                    s(&h["hops"]),
                    s(&h["address"]),
                ]
            }),
        ),
        View::Tokens => table(
            &["ID", "NAME", "KIND", "STATE"],
            &rows(v, |t| {
                let state = if t["revoked_at"].is_null() {
                    "active"
                } else {
                    "revoked"
                };
                vec![s(&t["id"]), s(&t["name"]), s(&t["kind"]), state.into()]
            }),
        ),
        View::Status => {
            let count = |k: &str| s(&v[k]);
            let mut out = format!(
                "{} ({})\nversion   {}\npid       {}\nuptime    {}\nhome      {}\nlisten    {}\nlog       {}\n\
                 agents {}, terminals {}, workspaces {}",
                s(&v["host_name"]),
                s(&v["host_id"]),
                s(&v["version_label"]),
                s(&v["pid"]),
                v["uptime_secs"]
                    .as_u64()
                    .map(uptime)
                    .unwrap_or_else(|| "-".into()),
                s(&v["home"]),
                s(&v["listen"]),
                s(&v["log_file"]),
                count("agents"),
                count("terminals"),
                count("workspaces"),
            );
            let short = |b: &Value| {
                let sha: String = s(&b["sha256"]).chars().take(12).collect();
                match b["label"].as_str() {
                    Some(l) => format!("{l} ({sha})"),
                    None => sha,
                }
            };
            if v["build"].is_object() {
                out.push_str(&format!("\nbuild     {}", short(&v["build"])));
            }
            if v["previous_build"].is_object() {
                out.push_str(&format!("\nprevious  {}", short(&v["previous_build"])));
            }
            let u = &v["last_upgrade"];
            if u.is_object() {
                out.push_str(&format!(
                    "\nupgrade   {} {} -> {}{}",
                    s(&u["outcome"]),
                    short(&u["from"]),
                    short(&u["to"]),
                    u["reason"]
                        .as_str()
                        .map(|r| format!(": {r}"))
                        .unwrap_or_default(),
                ));
            }
            for h in v["pty_holders"].as_array().into_iter().flatten() {
                out.push_str(&format!(
                    "\npty-holder {} (pid {}, {} terminals) {}",
                    s(&h["version"]),
                    s(&h["pid"]),
                    s(&h["terminals"]),
                    s(&h["socket"]),
                ));
            }
            let providers = rows(&v["providers"], |p| {
                let found = if p["on_path"] == Value::Bool(true) {
                    "yes"
                } else {
                    "no"
                };
                vec![s(&p["id"]), s(&p["name"]), found.into()]
            });
            if !providers.is_empty() {
                out.push_str("\n\n");
                out.push_str(&table(&["PROVIDER", "NAME", "ON PATH"], &providers));
            }
            out
        }
        View::CacheRules => table(
            &["NAME", "FROM", "ENABLED", "WHEN", "PATH", "KEYS", "BUSY"],
            &rows(&v["rules"], |r| {
                vec![
                    s(&r["name"]),
                    s(&r["source"]),
                    if r["enabled"] == Value::Bool(true) {
                        "yes"
                    } else {
                        "no"
                    }
                    .into(),
                    ids(&r["when"], |w| s(w)),
                    s(&r["path"]),
                    ids(&r["keys"], |k| s(k)),
                    s(&r["busy"]),
                ]
            }),
        ),
        View::Methods => fields(v, &["name", "kind", "perm", "doc"]),
        View::Skills => fields(&v["skills"], &["name", "state", "selected", "description"]),
        View::Timeline => v
            .as_array()
            .into_iter()
            .flatten()
            .map(timeline_line)
            .collect::<Vec<_>>()
            .join("\n"),
        View::Options => table(
            &["ID", "CATEGORY", "CURRENT", "CHOICES"],
            &rows(&v["options"], |o| {
                vec![
                    s(&o["id"]),
                    s(&o["category"]),
                    s(&o["current"]),
                    ids(&o["choices"], |c| s(&c["id"])),
                ]
            }),
        ),
        View::Permissions => table(
            &["AGENT", "REQUEST", "TITLE", "OPTIONS"],
            &rows(v, |p| {
                vec![
                    s(&p["agent_id"]),
                    s(&p["request_id"]),
                    s(&p["title"]),
                    ids(&p["options"], |o| {
                        format!("{} ({})", s(&o["id"]), s(&o["kind"]))
                    }),
                ]
            }),
        ),
        View::Sessions => table(
            &["PROVIDER", "SESSION", "LAST ACTIVITY", "TITLE"],
            &rows(v, |x| {
                let title = match &x["title"] {
                    Value::Null => s(&x["first_prompt"]),
                    t => s(t),
                };
                vec![
                    s(&x["provider"]),
                    s(&x["session_id"]),
                    s(&x["last_activity_at"]),
                    title,
                ]
            }),
        ),
        View::Text => v["text"].as_str().unwrap_or_default().to_string(),
        View::Json => serde_json::to_string_pretty(v).unwrap_or_else(|_| v.to_string()),
    }
}

/// One readable line per timeline item for `paseo agent logs`.
fn timeline_line(item: &Value) -> String {
    let kind = item["kind"].as_str().unwrap_or("?");
    let d = &item["data"];
    let text = match kind {
        "user_message" | "assistant_message" | "thought" => {
            d["text"].as_str().unwrap_or_default().to_string()
        }
        "tool_call" => {
            let status = d["status"].as_str().unwrap_or_default();
            // Turn cleanup can close a row without a final status from the provider.
            let label = match (item["done"].as_bool(), status) {
                (Some(true), "pending" | "in_progress") => "outcome unknown",
                _ => status,
            };
            format!("{} [{label}]", d["title"].as_str().unwrap_or_default())
        }
        _ => d.to_string(),
    };
    format!("{kind}: {text}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn timeline_labels_tool_calls_closed_without_an_outcome() {
        for (done, status, label) in [
            (false, "pending", "pending"),
            (false, "in_progress", "in_progress"),
            (true, "pending", "outcome unknown"),
            (true, "in_progress", "outcome unknown"),
            (true, "completed", "completed"),
            (true, "failed", "failed"),
        ] {
            let items = json!([{
                "kind": "tool_call",
                "done": done,
                "data": {"title": "Read README.md", "status": status}
            }]);
            assert_eq!(
                render(View::Timeline, &items),
                format!("tool_call: Read README.md [{label}]")
            );
        }
    }

    #[test]
    fn tables() {
        let agents = json!([
            {"id": "agt_1", "status": "idle", "provider": "claude", "title": "Fix it"},
            {"id": "agt_22", "status": "running", "provider": "codex", "title": "Docs"},
        ]);
        assert_eq!(
            render(View::Agents, &agents),
            "ID      STATUS   PROVIDER  TITLE\n\
             agt_1   idle     claude    Fix it\n\
             agt_22  running  codex     Docs"
        );
        let terms = json!([{"id": "trm_1", "running": false, "exit_code": 0, "cols": 80, "rows": 24, "title": "sh"}]);
        assert!(render(View::Terminals, &terms).contains("trm_1  exited 0  80x24  sh"));
        assert_eq!(
            render(View::Prompt, &json!({"queued": true, "position": 2})),
            "queued (position 2)"
        );
        assert_eq!(
            render(View::Attention, &json!([])),
            "ID  KIND  TARGET  TITLE"
        );
        let toks = json!([{"id": "tok_1", "name": "cli", "kind": "client", "created_at": 1, "revoked_at": 5}]);
        assert!(render(View::Tokens, &toks).ends_with("tok_1  cli   client  revoked"));
        let status = json!({
            "host_id": "hst_1", "host_name": "box", "version": "0.1.0", "pid": 42,
            "uptime_secs": 3725, "home": "/h", "listen": "127.0.0.1:7767",
            "log_file": "/h/daemon.log", "agents": 2, "terminals": null, "workspaces": 1,
            "providers": [{"id": "claude", "name": "Claude Code", "on_path": true}],
        });
        let out = render(View::Status, &status);
        assert!(out.contains("uptime    1h 2m 5s"), "{out}");
        assert!(out.contains("agents 2, terminals -, workspaces 1"), "{out}");
        assert!(out.ends_with("claude    Claude Code  yes"), "{out}");
        let opts = json!({"options": [{"id": "effort", "name": "Effort", "category": "thought_level",
            "current": "high", "choices": [{"id": "low", "name": "Low"}, {"id": "high", "name": "High"}]}]});
        assert!(
            render(View::Options, &opts).ends_with("effort  thought_level  high     low, high"),
            "{}",
            render(View::Options, &opts)
        );
        let perms = json!([{"agent_id": "agt_1", "request_id": "r1", "title": "Run ls",
            "options": [{"id": "ok", "name": "Allow", "kind": "allow_once"}], "item_id": "i", "created_at": 1}]);
        assert!(
            render(View::Permissions, &perms).ends_with("agt_1  r1       Run ls  ok (allow_once)")
        );
        let sess = json!([{"provider": "claude", "session_id": "s1", "cwd": "/r",
            "first_prompt": "hello", "last_activity_at": 7}]);
        assert!(render(View::Sessions, &sess).ends_with("claude    s1       7              hello"));
    }
}
